//! The controller-level project registry: every project's configuration, runtime, status and
//! stop path. Any number of projects run at once, up to `controller.max_running_projects`, and
//! each starts, pauses, stops, finishes and fails by itself. Shared services (store, hub,
//! repositories, limiter instances, shutdown token) stay controller-owned.
//!
//! What ran when the controller stopped runs again when it starts: the inline project whenever the
//! configuration asks for a run, every other one the owner started and did not stop or archive
//! ([`Store::set_project_wanted`]). One that cannot start says why, and the others go on.

mod forget;
pub mod team;

use self::team::{Reach, held_to};
use crate::config::{
    Config, ConfigError, Env, MAX_PROJECT_AGENTS, MIN_PROJECT_AGENTS, ProjectConfig, ProjectSection, ProjectSource,
    is_project_id, new_project, project_agents, project_config_toml,
};
use crate::git::{GitError, Repos, valid_project};
use crate::hub::Hub;
use crate::panel::ApiError;
use crate::run::model_hub::ModelHub;
use crate::run::models::ProviderModels;
use crate::run::prove::{self, Standing};
use crate::run::start::{Parts, RunError};
use crate::run::supervisor::{Supervisor, calls_at_once};
use crate::run::{ModelRole, Models, RunCtx, RunEvent};
use andaime_store::{AgentState, CardKind, Level, NewEvent, NewProject, ProjectState, Store, StoreError, now_ms};
use futures::try_join;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The lifecycle status a project shows in the switcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Created,
    Starting,
    Running,
    Paused,
    Stopping,
    Done,
    Archived,
    Error,
}

impl ProjectStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Done => "done",
            Self::Archived => "archived",
            Self::Error => "error",
        }
    }
}

/// A running project runtime: its run context, providers, supervisor and its own stop path.
pub struct ProjectRuntime {
    pub ctx: RunCtx,
    /// Shared gate landing lock (serializes pause writes with landings).
    pub gate_control: Arc<crate::run::gate::GateControl>,
    pub models: Option<Arc<ProviderModels>>,
    pub supervisor: Option<Supervisor>,
    /// Cancelling this stops this runtime's wind-down without stopping the controller.
    pub stop: CancellationToken,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl ProjectRuntime {
    /// Builds a runtime around an existing context and optional task handle (used by tests and
    /// by [`ProjectRegistry::start`]).
    #[must_use]
    pub fn new(
        ctx: RunCtx,
        gate_control: Arc<crate::run::gate::GateControl>,
        models: Option<Arc<ProviderModels>>,
        supervisor: Option<Supervisor>,
        stop: CancellationToken,
        task: Option<JoinHandle<()>>,
    ) -> Self {
        Self { ctx, gate_control, models, supervisor, stop, task: AsyncMutex::new(task) }
    }

    async fn join(&self) {
        if let Some(handle) = self.task.lock().await.take() {
            let _ = handle.await;
        }
    }
}

/// A project's public description, without the caller-specific role/permissions fields.
#[derive(Clone, Debug, Serialize)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub state: ProjectState,
    pub status: ProjectStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<u32>,
    pub paused: bool,
    pub done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_test: Option<String>,
}

/// What a list of projects says of each beside how it stands: what is being done, how far it got,
/// and whether the owner is needed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProjectWork {
    /// Agents that think, use a tool or wait for a model now, the center's among them.
    pub agents_working: u32,
    pub agents_total: u32,
    /// Outcomes whose proof was green when it last ran on main, or that the owner said yes to.
    pub outcomes_proven: u32,
    /// Outcomes that are there and only wait for the owner's look: each has a card on the desk.
    pub outcomes_looks: u32,
    /// The outcomes that count.
    pub outcomes_total: u32,
    /// What only the owner can answer: open questions on the desk, and outcomes that wait for a
    /// word.
    pub waits_for_owner: u32,
}

/// Changes a `PATCH /api/projects/{project}` may make.
#[derive(Clone, Debug, Default)]
pub struct ProjectPatch {
    /// The display name (the id/slug never changes).
    pub name: Option<String>,
    pub description: Option<String>,
    pub goal: Option<String>,
    /// The goal that follows from a new brief. A run goes on with the one it has: the outcomes, not
    /// the goal, say what is built.
    pub goal_of_brief: Option<String>,
    /// `Some(None)` clears the done test; `Some(Some(v))` sets it.
    pub done_test: Option<Option<String>>,
}

/// Why a project lifecycle or configuration operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("no such project")]
    NotFound,
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Archived(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Run(#[from] RunError),
    #[error("project `{0}` is defined both in andaime.toml [project] and in projects/{0}/project.toml")]
    Collision(String),
}

impl From<crate::brief::BriefError> for ProjectError {
    fn from(e: crate::brief::BriefError) -> Self {
        use crate::brief::BriefError;
        match e {
            BriefError::Bad(m) => Self::BadRequest(m),
            BriefError::Conflict(m) => Self::Conflict(m),
            BriefError::Git(e) => Self::Git(e),
            BriefError::Store(e) => Self::Store(e),
        }
    }
}

impl From<ProjectError> for ApiError {
    fn from(e: ProjectError) -> Self {
        match e {
            ProjectError::NotFound => Self::NotFound("no such project"),
            ProjectError::BadRequest(m) => Self::BadRequest(m),
            ProjectError::Conflict(m) | ProjectError::Archived(m) | ProjectError::Collision(m) => Self::Conflict(m),
            ProjectError::Store(e) => e.into(),
            ProjectError::Git(e) => Self::BadRequest(e.to_string()),
            ProjectError::Config(e) => Self::BadRequest(e.to_string()),
            ProjectError::Run(e) => Self::BadRequest(e.to_string()),
        }
    }
}

#[derive(Clone)]
struct ProjectEntry {
    id: String,
    name: String,
    description: String,
    config: Option<Arc<ProjectConfig>>,
    error: Option<String>,
    state: ProjectState,
    /// Transient `starting`/`stopping` while a lifecycle operation is in progress.
    phase: Option<ProjectStatus>,
    /// Why its last start failed, until the next one.
    failed: Option<String>,
    /// The owner started it and did not stop it.
    wanted: bool,
    runtime: Option<Arc<ProjectRuntime>>,
    /// Its lifecycle operations (start/stop/archive/run new/config edits) go one after another,
    /// without blocking readers and without waiting for another project's.
    turn: Arc<AsyncMutex<()>>,
}

impl ProjectEntry {
    fn new(id: &str, name: &str, config: ProjectConfig) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            description: config.project.description.clone(),
            config: Some(Arc::new(config)),
            error: None,
            state: ProjectState::Active,
            phase: None,
            failed: None,
            wanted: false,
            runtime: None,
            turn: Arc::default(),
        }
    }

    /// A project whose file cannot be used.
    fn broken(id: &str, description: String, error: String) -> Self {
        Self {
            id: id.to_owned(),
            name: id.to_owned(),
            description,
            config: None,
            error: Some(error),
            state: ProjectState::Active,
            phase: None,
            failed: None,
            wanted: false,
            runtime: None,
            turn: Arc::default(),
        }
    }
}

struct RegistryState {
    entries: BTreeMap<String, ProjectEntry>,
    legacy: Option<String>,
    default: Option<String>,
}

#[derive(Clone)]
struct Shared {
    config: Arc<Config>,
    env: Arc<Env>,
    store: Store,
    hub: Arc<Hub>,
    repos: Arc<Repos>,
    /// The providers' accounts: one for every project's run.
    models: Arc<ModelHub>,
    data_dir: PathBuf,
    shutdown: CancellationToken,
}

/// The controller's projects, their configs and their runtimes.
pub struct ProjectRegistry {
    shared: Shared,
    state: RwLock<RegistryState>,
    /// Held while a new project is written, so two of one id cannot both be.
    creating: AsyncMutex<()>,
    /// Held while a start takes its place under `controller.max_running_projects`.
    places: AsyncMutex<()>,
    /// A project was deleted: there is something to clear.
    deleted: Notify,
    changes: watch::Sender<u64>,
    events: broadcast::Sender<(String, RunEvent)>,
}

impl std::fmt::Debug for ProjectRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("ProjectRegistry")
            .field("projects", &state.entries.keys().collect::<Vec<_>>())
            .field("default", &state.default)
            .finish_non_exhaustive()
    }
}

impl ProjectRegistry {
    /// Builds the registry from the global config and the per-project files under
    /// `<data_dir>/projects/<id>/project.toml`. A bad per-project file becomes an `error`
    /// project instead of a startup failure; an id defined both inline and in a file is a
    /// startup error.
    ///
    /// # Errors
    /// A file project collides with the legacy inline project, the configured default project
    /// does not exist, or the project folder cannot be read.
    pub fn new(
        config: Arc<Config>,
        env: Arc<Env>,
        store: Store,
        hub: Arc<Hub>,
        repos: Arc<Repos>,
        models: Arc<ModelHub>,
        shutdown: CancellationToken,
    ) -> Result<Self, ProjectError> {
        let data_dir = config.controller.data_dir.clone();
        let legacy_id = config.project.name.clone();
        let inline = !config.names_no_project;
        let mut entries = BTreeMap::new();
        if inline {
            entries
                .insert(legacy_id.clone(), ProjectEntry::new(&legacy_id, &legacy_id, config.legacy_project_config()));
        }
        let mut load_error: Option<ProjectError> = None;
        let projects_dir = data_dir.join("projects");
        match std::fs::read_dir(&projects_dir) {
            Ok(read) => {
                let mut dirs: Vec<PathBuf> =
                    read.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect();
                dirs.sort();
                for dir in dirs {
                    let Some(folder) = dir.file_name().and_then(|n| n.to_str()).map(str::to_owned) else { continue };
                    let path = dir.join("project.toml");
                    if !path.is_file() {
                        continue;
                    }
                    let text = match std::fs::read_to_string(&path) {
                        Ok(t) => t,
                        Err(source) => {
                            let error = ConfigError::Read { path: path.clone(), source }.to_string();
                            entries.insert(folder.clone(), ProjectEntry::broken(&folder, String::new(), error));
                            continue;
                        }
                    };
                    let raw: ProjectConfig = match toml::from_str(&text) {
                        Ok(p) => p,
                        Err(e) => {
                            let error = ConfigError::Parse { path: path.clone(), message: e.to_string() }.to_string();
                            entries.insert(folder.clone(), ProjectEntry::broken(&folder, String::new(), error));
                            continue;
                        }
                    };
                    let declared = raw.project.name.clone();
                    if inline && declared == legacy_id {
                        load_error = Some(ProjectError::Collision(legacy_id.clone()));
                        break;
                    }
                    if declared != folder {
                        let error = format!(
                            "{path}: project.name `{declared}` must match its folder name `{folder}`",
                            path = path.display()
                        );
                        entries.insert(folder.clone(), ProjectEntry::broken(&folder, String::new(), error));
                        continue;
                    }
                    match config.parse_project_config_text(&path, &text) {
                        Ok(parsed) => {
                            entries.insert(folder.clone(), ProjectEntry::new(&folder, &folder, parsed));
                        }
                        Err(e) => {
                            let description = raw.project.description.clone();
                            entries.insert(folder.clone(), ProjectEntry::broken(&folder, description, e.to_string()));
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ProjectError::Config(ConfigError::Read { path: projects_dir, source }));
            }
        }
        if let Some(err) = load_error {
            return Err(err);
        }
        let default = if let Some(id) = &config.controller.default_project {
            if !entries.contains_key(id) {
                return Err(ProjectError::BadRequest(format!(
                    "controller.default_project `{id}` is not a configured project"
                )));
            }
            Some(id.clone())
        } else {
            inline.then(|| legacy_id.clone())
        };
        let (changes, _) = watch::channel(0);
        let (events, _) = broadcast::channel(1024);
        Ok(Self {
            shared: Shared { config, env, store, hub, repos, models, data_dir, shutdown },
            state: RwLock::new(RegistryState { entries, legacy: inline.then_some(legacy_id), default }),
            creating: AsyncMutex::new(()),
            places: AsyncMutex::new(()),
            deleted: Notify::new(),
            changes,
            events,
        })
    }

    /// Ensures a row exists in the store for every configured project, updating its display
    /// name/description/config while keeping its lifecycle state (archive/pause) and creation
    /// time, and takes up its name, that state and whether the owner wants it running. Invalid file projects are
    /// registered under their folder id too so the switcher can show them.
    ///
    /// # Errors
    /// A store write failed.
    pub async fn sync_store(&self) -> Result<(), StoreError> {
        self.keep_unnamed().await?;
        let entries: Vec<ProjectEntry> = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.entries.values().cloned().collect()
        };
        for entry in entries {
            let config_json = entry
                .config
                .as_ref()
                .and_then(|c| serde_json::to_string(c.as_ref()).ok())
                .unwrap_or_else(|| "{}".to_owned());
            let existing = self.shared.store.project(&entry.id).await?;
            let display = if let Some(row) = existing {
                if entry.id == entry.name || entry.name.is_empty() {
                    if row.name.is_empty() { entry.id.clone() } else { row.name }
                } else {
                    entry.name.clone()
                }
            } else if entry.name.is_empty() {
                entry.id.clone()
            } else {
                entry.name.clone()
            };
            let row = self
                .shared
                .store
                .upsert_project(NewProject {
                    id: &entry.id,
                    name: &display,
                    description: &entry.description,
                    config: &config_json,
                })
                .await?;
            // Its file has no name, and until here it was called by its folder.
            self.edit(&entry.id, |e| (e.name, e.state, e.wanted) = (row.name, row.state, row.wanted));
        }
        Ok(())
    }

    /// The settings used to stand for a project of their own even when they name none. One that has had
    /// a run stays.
    async fn keep_unnamed(&self) -> Result<(), StoreError> {
        let Shared { config, store, .. } = &self.shared;
        let id = &config.project.name;
        if !config.names_no_project || self.contains(id) || store.project(id).await?.is_none() {
            return Ok(());
        }
        if store.open_run(id).await?.is_some() {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            state.entries.insert(id.clone(), ProjectEntry::new(id, id, config.legacy_project_config()));
            state.legacy = Some(id.clone());
        }
        Ok(())
    }

    /// Changes one project's entry, if it is there.
    fn edit(&self, id: &str, change: impl FnOnce(&mut ProjectEntry)) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = state.entries.get_mut(id) {
            change(entry);
        }
    }

    /// One project's entry as it is now.
    fn entry(&self, id: &str) -> Result<ProjectEntry, ProjectError> {
        self.state.read().unwrap_or_else(PoisonError::into_inner).entries.get(id).cloned().ok_or(ProjectError::NotFound)
    }

    /// Waits for the project's turn: until no other lifecycle operation of it is under way.
    async fn turn(&self, id: &str) -> Result<OwnedMutexGuard<()>, ProjectError> {
        Ok(self.entry(id)?.turn.lock_owned().await)
    }

    /// The legacy inline project's id, when there is one.
    #[must_use]
    pub fn legacy_project(&self) -> Option<String> {
        self.state.read().unwrap_or_else(PoisonError::into_inner).legacy.clone()
    }

    /// The project legacy routes and project-less frames resolve to: the one the settings name, or
    /// else the first that is not archived.
    #[must_use]
    pub fn default_project(&self) -> Option<String> {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let first = || state.entries.values().find(|e| e.state != ProjectState::Archived).map(|e| e.id.clone());
        state.default.clone().or_else(first)
    }

    /// Every configured project id, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.state.read().unwrap_or_else(PoisonError::into_inner).entries.keys().cloned().collect()
    }

    /// Whether `id` is a configured project.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.state.read().unwrap_or_else(PoisonError::into_inner).entries.contains_key(id)
    }

    /// Whether the project is archived (cannot start or be written to).
    #[must_use]
    pub fn is_archived(&self, id: &str) -> bool {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .get(id)
            .is_some_and(|e| e.state == ProjectState::Archived)
    }

    /// The project's configuration, if it loaded and validated.
    #[must_use]
    pub fn project_config(&self, id: &str) -> Option<Arc<ProjectConfig>> {
        self.state.read().unwrap_or_else(PoisonError::into_inner).entries.get(id).and_then(|e| e.config.clone())
    }

    /// The project's configuration error message, if any.
    #[must_use]
    pub fn error(&self, id: &str) -> Option<String> {
        self.state.read().unwrap_or_else(PoisonError::into_inner).entries.get(id).and_then(|e| e.error.clone())
    }

    /// The project's effective global config (provider/roles merged with its overrides).
    #[must_use]
    pub fn effective_config(&self, id: &str) -> Option<Config> {
        let cfg = self.project_config(id)?;
        Some(self.shared.config.effective_config(&cfg))
    }

    /// The active runtime of `id`, if any.
    #[must_use]
    pub fn runtime(&self, id: &str) -> Option<Arc<ProjectRuntime>> {
        self.state.read().unwrap_or_else(PoisonError::into_inner).entries.get(id).and_then(|e| e.runtime.clone())
    }

    /// The project's run context, if its runtime is active.
    #[must_use]
    pub fn run_ctx(&self, id: &str) -> Option<RunCtx> {
        self.runtime(id).map(|rt| rt.ctx.clone())
    }

    /// The project's gate landing control, if its runtime is active.
    #[must_use]
    pub fn gate_control(&self, id: &str) -> Option<Arc<crate::run::gate::GateControl>> {
        self.runtime(id).map(|rt| Arc::clone(&rt.gate_control))
    }

    /// The providers' accounts, which every project's run shares.
    #[must_use]
    pub fn model_hub(&self) -> &Arc<ModelHub> {
        &self.shared.models
    }

    /// The project's provider models, if its runtime is active.
    #[must_use]
    pub fn models(&self, id: &str) -> Option<Arc<ProviderModels>> {
        self.runtime(id).and_then(|rt| rt.models.clone())
    }

    /// The project's supervisor, if its runtime is active.
    #[must_use]
    pub fn supervisor(&self, id: &str) -> Option<Supervisor> {
        self.runtime(id).and_then(|rt| rt.supervisor.clone())
    }

    /// The data dir projects live under.
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.shared.data_dir.clone()
    }

    /// Changes with each project lifecycle/config change.
    #[must_use]
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Run events of every project, tagged with the project id.
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<(String, RunEvent)> {
        self.events.subscribe()
    }

    /// Tells live sockets that projects changed.
    pub fn bump_changes(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Updates the in-memory lifecycle state (pause/resume) without touching the store row,
    /// which the caller has already written.
    pub fn set_state(&self, id: &str, state: ProjectState) {
        self.edit(id, |e| e.state = state);
        self.bump_changes();
    }

    /// Base info for one project, including its derived status/run.
    ///
    /// # Errors
    /// The store failed.
    pub async fn info(&self, id: &str) -> Result<Option<ProjectInfo>, StoreError> {
        let entry = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.entries.get(id).cloned()
        };
        let Some(entry) = entry else { return Ok(None) };
        let mut info = ProjectInfo {
            id: entry.id.clone(),
            name: entry.name.clone(),
            description: entry.description.clone(),
            state: entry.state,
            status: ProjectStatus::Created,
            run: None,
            paused: false,
            done: false,
            error: entry.error.clone().or_else(|| entry.failed.clone()),
            goal: entry.config.as_ref().map(|c| c.project.goal.clone()),
            done_test: entry.config.as_ref().and_then(|c| c.project.done_test.clone()),
        };
        if entry.error.is_some() {
            info.status = ProjectStatus::Error;
            return Ok(Some(info));
        }
        if entry.state == ProjectState::Archived {
            info.status = ProjectStatus::Archived;
        } else if let Some(phase) = entry.phase {
            info.status = phase;
        } else if entry.failed.is_some() {
            info.status = ProjectStatus::Error;
        } else if entry.runtime.is_none() && entry.state == ProjectState::Paused {
            info.status = ProjectStatus::Paused;
        }
        if let Some(rt) = &entry.runtime
            && let Some(run) = rt.ctx.store.run_by_id(rt.ctx.run_id).await?
        {
            info.run = Some(rt.ctx.store.run_number(&run).await?);
            info.paused = run.paused;
            info.done = run.is_done();
            if entry.phase.is_none() && entry.state != ProjectState::Archived {
                info.status = if run.is_done() {
                    ProjectStatus::Done
                } else if run.paused {
                    ProjectStatus::Paused
                } else {
                    ProjectStatus::Running
                };
            }
        }
        Ok(Some(info))
    }

    /// What is done and waits in one project now. One that does not run has agents, and none at work.
    ///
    /// # Errors
    /// The store failed.
    pub async fn work(&self, id: &str) -> Result<ProjectWork, StoreError> {
        let store = &self.shared.store;
        let mut work = ProjectWork::default();
        let run = async {
            let Some(run) = store.open_run(id).await? else { return Ok(None) };
            try_join!(store.agent_counts(run.id), store.open_cards(run.id)).map(Some)
        };
        let (run, outcomes) = try_join!(run, prove::list_of(store, id))?;
        if let Some((agents, cards)) = run {
            let runs = self.runtime(id).is_some();
            for count in agents {
                work.agents_total = work.agents_total.saturating_add(count.n);
                if runs && matches!(count.state.as_str(), "thinking" | "tool" | "queued") {
                    work.agents_working = work.agents_working.saturating_add(count.n);
                }
            }
            let asked = cards.into_iter().filter(|c| c.kind == CardKind::Decision).count();
            work.waits_for_owner = u32::try_from(asked).unwrap_or(u32::MAX);
        }
        for (row, last) in outcomes {
            let state = prove::standing(&row, last.as_ref());
            work.outcomes_total = work.outcomes_total.saturating_add(1);
            work.outcomes_proven = work.outcomes_proven.saturating_add(u32::from(state == Standing::Works));
            work.outcomes_looks = work.outcomes_looks.saturating_add(u32::from(row.data.look.is_open()));
            work.waits_for_owner = work.waits_for_owner.saturating_add(u32::from(prove::asks(&row, state)));
        }
        Ok(work)
    }

    /// Every configured project's base info, sorted by id.
    ///
    /// # Errors
    /// The store failed.
    pub async fn list_infos(&self) -> Result<Vec<ProjectInfo>, StoreError> {
        let ids = self.ids();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(info) = self.info(&id).await? {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Installs a runtime for a project (tests and the boot path). Also starts forwarding its
    /// events onto the registry-wide stream.
    pub fn install_runtime(&self, id: &str, runtime: ProjectRuntime) {
        let runtime = Arc::new(runtime);
        self.spawn_forwarder(id.to_owned(), runtime.ctx.events.subscribe(), runtime.ctx.shutdown.clone());
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(id) {
                entry.runtime = Some(runtime);
                entry.phase = None;
            }
        }
        self.bump_changes();
    }

    fn spawn_forwarder(&self, id: String, mut rx: broadcast::Receiver<RunEvent>, stop: CancellationToken) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let tx = self.events.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    event = rx.recv() => match event {
                        Ok(ev) => {
                            let _ = tx.send((id.clone(), ev));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
        });
    }

    /// Starts a project's runtime beside those of the others, and again after each restart of the
    /// controller until it is stopped or archived. Refuses a done current run (`run/new` opens the
    /// next one).
    ///
    /// # Errors
    /// The project is missing, archived, misconfigured or already running, as many projects run as
    /// may, or it could not start.
    pub async fn start(&self, id: &str) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        self.start_locked(id, false).await?;
        self.want(id, true).await
    }

    /// Starts what ran when the controller stopped (see the module's docs), one after another: a
    /// done current run is kept as a stopped (`done`) runtime. One that cannot start is recorded and
    /// shown as such, and stops neither the others nor the controller.
    pub async fn start_wanted(&self) {
        let ids: Vec<String> = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            let inline = |e: &ProjectEntry| {
                state.legacy.as_ref() == Some(&e.id)
                    && e.config.as_ref().is_some_and(|c| self.shared.config.wants_run_for(c))
            };
            let wanted = |e: &&ProjectEntry| e.state != ProjectState::Archived && (e.wanted || inline(e));
            let mut wanted: Vec<&ProjectEntry> = state.entries.values().filter(wanted).collect();
            // The inline one first: the plain names are its own unless another has them.
            wanted.sort_by_key(|e| !inline(e));
            wanted.into_iter().map(|e| e.id.clone()).collect()
        };
        for id in ids {
            let started = async {
                let _turn = self.turn(&id).await?;
                self.start_locked(&id, true).await
            };
            if let Err(e) = started.await {
                let why = e.to_string();
                tracing::error!(project = %id, error = %why, "a project could not start with the controller");
                self.edit(&id, |entry| entry.failed = Some(why.clone()));
                self.bump_changes();
                let title = format!("{id} could not start with the controller");
                record_project_event(&self.shared.store, &id, "run", title, why, "overview").await;
            }
        }
    }

    /// Stores whether the project runs again after a restart of the controller.
    async fn want(&self, id: &str, wanted: bool) -> Result<(), ProjectError> {
        self.shared.store.set_project_wanted(id, wanted).await?;
        self.edit(id, |e| e.wanted = wanted);
        Ok(())
    }

    /// Takes a place among the projects that run at once: marks `id` as starting, unless as many
    /// others run as may. One whose run is done does nothing, so it takes none.
    async fn take_place(&self, id: &str) -> Result<(), ProjectError> {
        let _places = self.places.lock().await;
        let others: Vec<ProjectEntry> = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.entries.values().filter(|e| e.id != id).cloned().collect()
        };
        let mut running = Vec::new();
        for other in others {
            let at_work = match &other.runtime {
                Some(rt) => !is_done(rt).await?,
                None => other.phase == Some(ProjectStatus::Starting),
            };
            if at_work {
                running.push(other.id);
            }
        }
        let most = self.shared.config.controller.max_running_projects;
        if running.len() >= usize::try_from(most).unwrap_or(usize::MAX) {
            return Err(ProjectError::Conflict(format!(
                "{most} project(s) run already ({}), and this controller runs no more at once. Archive one, or raise \
                 controller.max_running_projects",
                running.join(", ")
            )));
        }
        self.edit(id, |e| (e.phase, e.failed) = (Some(ProjectStatus::Starting), None));
        Ok(())
    }

    async fn start_locked(&self, id: &str, allow_done: bool) -> Result<(), ProjectError> {
        let entry = self.entry(id)?;
        if let Some(err) = &entry.error {
            return Err(ProjectError::BadRequest(format!("project `{id}` has a configuration error: {err}")));
        }
        if entry.state == ProjectState::Archived {
            return Err(ProjectError::Archived("this project is archived".into()));
        }
        let Some(project_config) = entry.config.clone() else {
            return Err(ProjectError::BadRequest(format!("project `{id}` has no configuration")));
        };
        if !self.shared.config.wants_run_for(&project_config) {
            return Err(ProjectError::BadRequest(format!(
                "project `{id}` has no goal or roles; set project.goal and [roles] before starting"
            )));
        }
        if let Some(rt) = &entry.runtime {
            if allow_done {
                return Ok(());
            }
            if is_done(rt).await? {
                return Err(ProjectError::Conflict(format!(
                    "the current run of `{id}` is done; start a new run with run/new"
                )));
            }
            return Err(ProjectError::Conflict(format!("project `{id}` is already running")));
        }
        if self.shared.shutdown.is_cancelled() {
            return Err(ProjectError::Conflict("the controller is stopping".into()));
        }
        if !allow_done {
            let current = self.shared.store.current_run(id).await?;
            if current.is_done() {
                return Err(ProjectError::Conflict(format!(
                    "the current run of `{id}` is done; start a new run with run/new"
                )));
            }
        }
        self.take_place(id).await?;
        self.bump_changes();
        // In a new repository the owner's brief is the first commit.
        if let Err(error) = crate::brief::lay(&self.shared.store, &self.shared.repos, None, id).await {
            self.edit(id, |entry| (entry.phase, entry.failed) = (None, Some(error.to_string())));
            self.bump_changes();
            return Err(error.into());
        }
        let effective = self.shared.config.effective_config(&project_config);
        let stop = self.shared.shutdown.child_token();
        let parts = Parts {
            config: &effective,
            env: &self.shared.env,
            store: self.shared.store.clone(),
            hub: Arc::clone(&self.shared.hub),
            repos: Arc::clone(&self.shared.repos),
            models: &self.shared.models,
        };
        let started = crate::run::start::start(parts, stop.clone()).await;
        let started = match started {
            Ok(run) => run,
            Err(e) => {
                self.edit(id, |entry| (entry.phase, entry.failed) = (None, Some(e.to_string())));
                self.bump_changes();
                return Err(ProjectError::Run(e));
            }
        };
        let runtime = Arc::new(ProjectRuntime::new(
            started.ctx.clone(),
            Arc::clone(&started.gate_control),
            Some(started.models.clone()),
            Some(started.supervisor.clone()),
            stop,
            Some(started.task),
        ));
        self.spawn_forwarder(id.to_owned(), runtime.ctx.events.subscribe(), runtime.ctx.shutdown.clone());
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(id) {
                entry.runtime = Some(runtime);
                entry.phase = None;
            }
        }
        self.bump_changes();
        Ok(())
    }

    async fn stop_runtime_locked(&self, id: &str) -> Result<(), ProjectError> {
        let rt = {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            let entry = state.entries.get_mut(id).ok_or(ProjectError::NotFound)?;
            if entry.runtime.is_some() {
                entry.phase = Some(ProjectStatus::Stopping);
            }
            entry.runtime.clone()
        };
        if let Some(rt) = rt {
            self.bump_changes();
            rt.stop.cancel();
            rt.join().await;
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(id) {
                if entry.runtime.as_ref().is_some_and(|r| Arc::ptr_eq(r, &rt)) {
                    entry.runtime = None;
                }
                entry.phase = None;
            }
        } else {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(id) {
                entry.phase = None;
            }
        }
        self.bump_changes();
        Ok(())
    }

    /// Stops a project's runtime, for good until it is started again; the others go on. The current
    /// run stays its current run (a done run then needs `run/new` to start another).
    ///
    /// # Errors
    /// The project is missing.
    pub async fn stop(&self, id: &str) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        self.want(id, false).await?;
        self.edit(id, |e| e.failed = None);
        self.stop_runtime_locked(id).await
    }

    /// Archives a project: stops its runtime, takes its agents off their work and marks it archived.
    /// Reads stay available; start and writes are refused until it is unarchived.
    ///
    /// # Errors
    /// The project is missing or the store failed.
    pub async fn archive(&self, id: &str) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        self.stop_runtime_locked(id).await?;
        self.want(id, false).await?;
        self.shared.store.update_project_state(id, ProjectState::Archived).await?;
        self.edit(id, |e| (e.state, e.phase, e.failed) = (ProjectState::Archived, None, None));
        self.bump_changes();
        self.rest_agents(id).await
    }

    /// Removes the containers of the agents of a project that was archived, which would run on for
    /// nobody, and has none of them stand as at work. Their tasks and checkouts stay for the case that
    /// it goes on.
    async fn rest_agents(&self, id: &str) -> Result<(), ProjectError> {
        let store = &self.shared.store;
        let Some(run) = store.open_run(id).await? else { return Ok(()) };
        for agent in store.agents(run.id).await? {
            if let Some(worker) = &agent.worker_id {
                self.shared.hub.remove_sandbox(worker, &agent.id).await;
            }
            if matches!(agent.state, AgentState::Queued | AgentState::Thinking | AgentState::Tool) {
                store.set_agent_activity(&agent.id, AgentState::Idle, "").await?;
            }
        }
        Ok(())
    }

    /// Restores an archived project to active (it does not start a run).
    ///
    /// # Errors
    /// The project is missing or the store failed.
    pub async fn unarchive(&self, id: &str) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        self.shared.store.update_project_state(id, ProjectState::Active).await?;
        self.edit(id, |e| (e.state, e.phase) = (ProjectState::Active, None));
        self.bump_changes();
        Ok(())
    }

    /// Explicitly opens the project's next run: the current run must be done (or absent), and
    /// after ending it a new run row is created and started.
    ///
    /// # Errors
    /// The project is missing/archived/misconfigured, the current run is still working, or
    /// starting failed.
    pub async fn run_new(&self, id: &str) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        let entry = self.entry(id)?;
        if let Some(err) = &entry.error {
            return Err(ProjectError::BadRequest(format!("project `{id}` has a configuration error: {err}")));
        }
        if entry.state == ProjectState::Archived {
            return Err(ProjectError::Archived("this project is archived".into()));
        }
        if let Some(rt) = &entry.runtime {
            if !is_done(rt).await? {
                return Err(ProjectError::Conflict(
                    "the current run is not done; archive or stop it before starting a new run".into(),
                ));
            }
            self.stop_runtime_locked(id).await?;
        }
        // The explicit action ends any open current run and opens a fresh one, then starts it.
        self.shared.store.new_run(id).await?;
        self.start_locked(id, true).await?;
        self.want(id, true).await
    }

    /// How many agents a new project gets when the owner names no number ([`project_agents`]).
    fn agents_for_a_new_project(&self) -> u32 {
        // A machine that is kept free of agents is kept free of this project's too.
        let excluded = &self.shared.config.project.exclude_workers;
        let mut live = self.shared.hub.live_workers();
        live.retain(|w| !w.draining && !excluded.contains(&w.id));
        let calls = live.iter().map(|w| calls_at_once(&w.capabilities)).fold(0, u32::saturating_add);
        let model = self.model_hub().view(&self.shared.config.roles).capacity(ModelRole::Worker);
        project_agents(calls, model.agent_ceiling())
    }

    /// Creates a new project from API fields: validates, writes
    /// `<data_dir>/projects/<id>/project.toml` with the settings that suit a new project
    /// ([`new_project`]), `agents` agents, what they can reach (`reach`; without it: everything) and may not
    /// change (`owned`),
    /// inits its repository, keeps the owner's brief and registers it. Does not start a run.
    ///
    /// # Errors
    /// The id is invalid or taken, the config is invalid, or the repository/store write failed.
    pub async fn create_project(
        &self,
        id: &str,
        display_name: Option<&str>,
        description: &str,
        (goal, brief): (&str, crate::brief::Brief),
        done_test: Option<&str>,
        (agents, reach, owned): (Option<u32>, Option<&Reach>, Vec<String>),
    ) -> Result<(), ProjectError> {
        let id = id.trim();
        if agents.is_some_and(|n| !(MIN_PROJECT_AGENTS..=MAX_PROJECT_AGENTS).contains(&n)) {
            let range = format!("{MIN_PROJECT_AGENTS} to {MAX_PROJECT_AGENTS}");
            return Err(ProjectError::BadRequest(format!("a project has {range} agents")));
        }
        if !is_project_id(id) || !valid_project(id) {
            return Err(ProjectError::BadRequest("project id must be 1 to 32 lowercase letters, digits and -".into()));
        }
        let _creating = self.creating.lock().await;
        if self.contains(id) || self.shared.store.project(id).await?.is_some() {
            return Err(ProjectError::Conflict(format!("project `{id}` already exists")));
        }
        let dir = self.shared.data_dir.join("projects").join(id);
        let path = dir.join("project.toml");
        let (mut project, mut clusters) = new_project(agents.unwrap_or_else(|| self.agents_for_a_new_project()));
        if let Some(reach) = reach {
            held_to(reach, &mut project, &mut clusters);
        }
        project.gate.owned = owned;
        let mut cfg = ProjectConfig {
            project: ProjectSection {
                name: id.to_owned(),
                description: description.trim().to_owned(),
                goal: goal.trim().to_owned(),
                done_test: done_test.map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned),
                exclude_workers: self.shared.config.project.exclude_workers.clone(),
                ..project
            },
            clusters,
            roles: None,
            base_dir: dir.clone(),
            source: ProjectSource::File(path.clone()),
        };
        self.shared.config.validate_project_config(&mut cfg)?;
        let text = project_config_toml(&cfg)?;
        std::fs::create_dir_all(&dir)
            .map_err(|source| ProjectError::Config(ConfigError::Read { path: dir.clone(), source }))?;
        std::fs::write(&path, text)
            .map_err(|source| ProjectError::Config(ConfigError::Read { path: path.clone(), source }))?;
        self.shared.repos.init(id).await?;
        crate::brief::keep(&self.shared.store, id, brief).await?;
        let config_json =
            serde_json::to_string(&cfg).map_err(|_| ProjectError::Store(StoreError::Encode("project config")))?;
        let display = display_name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(id);
        self.shared
            .store
            .upsert_project(NewProject {
                id,
                name: display,
                description: cfg.project.description.as_str(),
                config: &config_json,
            })
            .await?;
        self.state
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .insert(id.to_owned(), ProjectEntry::new(id, display, cfg));
        self.bump_changes();
        Ok(())
    }

    /// Applies display/config edits to a project. A live runtime blocks config-affecting edits
    /// (goal/done_test) so the running run's settings snapshot stays immutable.
    ///
    /// # Errors
    /// The project is missing, has a config error, is running a runtime and changes config, or
    /// validation/store write failed.
    pub async fn update_project(&self, id: &str, patch: ProjectPatch) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        let entry = self.entry(id)?;
        if let Some(err) = &entry.error {
            return Err(ProjectError::BadRequest(format!("project `{id}` has a configuration error: {err}")));
        }
        let Some(config) = entry.config.clone() else {
            return Err(ProjectError::BadRequest(format!("project `{id}` has no configuration")));
        };
        let mut cfg = config.as_ref().clone();
        let display = patch.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned);
        let config_changed = patch.description.is_some() || patch.goal.is_some() || patch.done_test.is_some();
        if config_changed && entry.runtime.is_some() {
            return Err(ProjectError::Conflict("stop the project's run before editing its configuration".into()));
        }
        if let Some(desc) = &patch.description {
            cfg.project.description = desc.trim().to_owned();
        }
        if let Some(goal) = patch.goal.as_ref().or(patch.goal_of_brief.as_ref()) {
            cfg.project.goal = goal.trim().to_owned();
        }
        if let Some(done) = &patch.done_test {
            cfg.project.done_test = done.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned);
        }
        self.keep_config(id, display.unwrap_or_else(|| entry.name.clone()), cfg).await
    }

    /// Writes the settings `cfg` of a project down, under the name `display`. A run goes on with those it
    /// began with.
    async fn keep_config(&self, id: &str, display: String, mut cfg: ProjectConfig) -> Result<(), ProjectError> {
        self.shared.config.validate_project_config(&mut cfg)?;
        if let Some(path) = cfg.source_path() {
            let text = project_config_toml(&cfg)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|source| ProjectError::Config(ConfigError::Read { path: parent.to_path_buf(), source }))?;
            }
            std::fs::write(path, text)
                .map_err(|source| ProjectError::Config(ConfigError::Read { path: path.to_path_buf(), source }))?;
        }
        let config_json =
            serde_json::to_string(&cfg).map_err(|_| ProjectError::Store(StoreError::Encode("project config")))?;
        self.shared
            .store
            .upsert_project(NewProject {
                id,
                name: &display,
                description: cfg.project.description.as_str(),
                config: &config_json,
            })
            .await?;
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(id) {
                entry.name = display;
                entry.description = cfg.project.description.clone();
                entry.config = Some(Arc::new(cfg));
            }
        }
        self.bump_changes();
        Ok(())
    }

    /// Stops every runtime and waits for their wind-downs (controller shutdown).
    pub async fn shutdown_all(&self) {
        let runtimes: Vec<(String, Arc<ProjectRuntime>)> = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.entries.iter().filter_map(|(id, e)| e.runtime.clone().map(|r| (id.clone(), r))).collect()
        };
        for (_, rt) in &runtimes {
            rt.stop.cancel();
        }
        for (_, rt) in &runtimes {
            rt.join().await;
        }
    }

    /// A timestamp for a new audit/event row.
    #[must_use]
    pub fn now_ms() -> i64 {
        now_ms()
    }
}

/// Whether the runtime's run is done: it stays there to be shown, and does nothing.
async fn is_done(runtime: &ProjectRuntime) -> Result<bool, StoreError> {
    Ok(runtime.ctx.store.run_by_id(runtime.ctx.run_id).await?.is_some_and(|run| run.is_done()))
}

/// Adds an event about a project, from outside its run.
pub async fn record_project_event(
    store: &Store,
    project: &str,
    kind: &'static str,
    title: String,
    detail: String,
    link: &'static str,
) {
    let store = match store.open_run(project).await {
        Ok(run) => store.for_run(run.map(|run| run.id)),
        Err(e) => {
            tracing::warn!(error = %e, project, "could not read a project's run");
            store.clone()
        }
    };
    if let Err(e) =
        store.add_event(NewEvent { level: Level::Info, kind, subject: project.to_owned(), title, detail, link }).await
    {
        tracing::warn!(error = %e, project, "could not record a project event");
    }
}
