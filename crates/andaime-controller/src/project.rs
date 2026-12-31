//! The controller-level project registry: every project's configuration, runtime, status and
//! stop path. Any number of projects run at once, up to `controller.max_running_projects`, and
//! each starts, pauses, stops, finishes and fails by itself. Shared services (store, hub,
//! repositories, limiter instances, shutdown token) stay controller-owned.

mod changed;
mod forget;
mod life;
mod load;
mod settings;
mod shown;
pub mod team;

pub use self::settings::ProjectPatch;
pub use self::shown::{ProjectInfo, ProjectStatus, ProjectWork};
use crate::config::{Config, ConfigError, Env, ProjectConfig};
use crate::git::{GitError, Repos};
use crate::hub::Hub;
use crate::panel::ApiError;
use crate::run::model_hub::ModelHub;
use crate::run::models::ProviderModels;
use crate::run::start::RunError;
use crate::run::supervisor::Supervisor;
use crate::run::{RunCtx, RunEvent};
use andaime_store::{Level, NewEvent, ProjectState, Store, StoreError, now_ms};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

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

    /// A timestamp for a new audit/event row.
    #[must_use]
    pub fn now_ms() -> i64 {
        now_ms()
    }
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
