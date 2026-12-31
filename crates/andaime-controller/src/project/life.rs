//! A project's life: it starts, stops, is archived, comes back and opens its next run, each by itself
//! and beside the others.
//!
//! What ran when the controller stopped runs again when it starts: the inline project whenever the
//! configuration asks for a run, every other one the owner started and did not stop or archive
//! ([`andaime_store::Store::set_project_wanted`]). One that cannot start says why, and the others go on.

use super::{ProjectEntry, ProjectError, ProjectRegistry, ProjectRuntime, ProjectStatus, record_project_event};
use crate::run::RunEvent;
use crate::run::start::Parts;
use andaime_store::{AgentState, ProjectState, StoreError};
use std::sync::{Arc, PoisonError};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

impl ProjectRegistry {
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

    /// Takes the open cards of the project's current run off the desk, saying why, and keeps them
    /// in history. Returns how many were closed.
    async fn close_current_cards(&self, id: &str, why: &str) -> Result<usize, StoreError> {
        let Some(run) = self.shared.store.open_run(id).await? else { return Ok(0) };
        self.shared.store.close_cards(run.id, why).await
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

    pub(super) async fn start_locked(&self, id: &str, allow_done: bool) -> Result<(), ProjectError> {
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

    pub(super) async fn stop_runtime_locked(&self, id: &str) -> Result<(), ProjectError> {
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
        self.close_current_cards(id, crate::run::desk::PROJECT_STOPPED).await?;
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
        self.close_current_cards(id, crate::run::desk::PROJECT_ARCHIVED).await?;
        self.want(id, false).await?;
        self.shared.store.update_project_state(id, ProjectState::Archived).await?;
        self.edit(id, |e| (e.state, e.phase, e.failed) = (ProjectState::Archived, None, None));
        self.bump_changes();
        self.rest_agents(id).await
    }

    /// Takes the cards of runs that are not active off the owner's desk: finished or paused runs
    /// (keeping only the owner's look at an outcome), runs a newer one replaced, archived or
    /// paused projects, and projects with no runtime. Returns how many cards were closed.
    ///
    /// # Errors
    /// The store failed.
    pub async fn tidy_desk_cards(&self) -> Result<usize, StoreError> {
        let store = &self.shared.store;
        let mut closed = crate::run::desk::close_stale_cards(store).await?;
        for project in store.list_projects().await? {
            if self.runtime(&project.id).is_some() {
                continue;
            }
            let starting = self.entry(&project.id).is_ok_and(|e| e.phase == Some(ProjectStatus::Starting));
            if starting {
                continue;
            }
            let Some(run) = store.open_run(&project.id).await? else { continue };
            // Done runs keep only the owner's look at an outcome (already handled above).
            if run.is_done() {
                continue;
            }
            closed += store.close_cards(run.id, crate::run::desk::PROJECT_STOPPED).await?;
        }
        Ok(closed)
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
        self.close_current_cards(id, crate::run::desk::RUN_REPLACED).await?;
        self.shared.store.new_run(id).await?;
        self.start_locked(id, true).await?;
        self.want(id, true).await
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
}

/// Whether the runtime's run is done: it stays there to be shown, and does nothing.
pub(super) async fn is_done(runtime: &ProjectRuntime) -> Result<bool, StoreError> {
    Ok(runtime.ctx.store.run_by_id(runtime.ctx.run_id).await?.is_some_and(|run| run.is_done()))
}
