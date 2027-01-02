//! Runs tool calls at most once per exec id, and remembers their results across restarts.
//!
//! The controller chooses the ids. Before a call starts, a `started` record is appended to the
//! journal (`execs.jsonl` in the data directory) and synced, unless its tool changes nothing: that
//! one may run twice. Its result follows as a `done` record, which is not waited for: when a
//! machine loses it with its power, the call counts as interrupted. So after a crash or restart:
//! - a finished exec is answered from the journal, never run again;
//! - an exec that was running is answered with an error saying it was interrupted. It is not run
//!   again: a half-run command may have changed things, and running it twice could do harm.
//!
//! Results are kept up to a total size ([`KEEP_DONE_BYTES`]); the ids of finished execs are kept
//! much longer ([`KEEP_KNOWN`]). An id whose result was dropped is answered with an error saying it
//! already ran, never run again. Compaction keeps both, as `done` and `known` records.
//!
//! Tools may not touch the worker's data directory, where its key lives (the tools' path guard).
//!
//! A call that names a sandbox runs for that agent only: `shell` in the agent's container, the
//! file tools confined to the agent's folder (`agents/<name>`, derived from the agent's name: a
//! sandbox naming another folder is refused), and never at the same time as the agent's shell
//! (see [`crate::sandbox`]). The worker's own tools (`repo`) run in the worker, since they need
//! its certificate, but a call that names a sandbox may touch only the agent's folder and holds
//! the agent's lock alone: none of the agent's processes runs meanwhile. The lock is let go only
//! once what a shell call left in the container is confirmed gone, even when the call ran out
//! of time. A shell call on the `proxy` network reports what the egress proxy allowed and
//! blocked during it, in its result's `metadata.egress`.
//!
//! A call that runs commands of a checkout gets the tools the checkout declares
//! ([`crate::tools`]). When they are not installed yet it waits for them without the agent's
//! lock, and its own time starts once they are there.

mod hygiene;
mod journal;
mod place;
mod run;

pub(crate) use place::token_mask;

use crate::sandbox::{SandboxSettings, Sandboxes};
use crate::services::Relay;
use andaime_core::ToolOutput;
use andaime_proto::{Sandbox, ServiceAccess};
use andaime_tools::{LiveCalls, OutputSink, PathGuard, Registry, WebSettings};
use journal::{JournalEntry, KEEP, State, sendable};
use place::{LiveCallGuard, live_paths_for_call, without_token};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Why the executor could not start.
#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error(transparent)]
    Pki(#[from] andaime_pki::PkiError),
}

/// An exec id the worker has met before ([`Executor::seen`]).
#[derive(Debug)]
pub enum Seen {
    Running,
    Done(ToolOutput, u64),
}

/// What [`Executor::begin`] found for an exec id.
#[derive(Debug)]
pub enum Start {
    /// New: run it now with this cancellation token.
    New(CancellationToken),
    AlreadyRunning,
    AlreadyDone(ToolOutput, u64),
}

/// One tool call to run.
#[derive(Debug)]
pub struct Call {
    pub exec_id: String,
    pub tool: String,
    pub input: Value,
    /// Relative to the workspace, unless absolute.
    pub cwd: Option<String>,
    pub timeout: Duration,
    /// The agent's sandbox, if it has one.
    pub sandbox: Option<Sandbox>,
    /// For the web tools: the controller's proxy URL for this call, when any.
    pub web_proxy: Option<String>,
    /// The services with a hidden key its command may use, if any.
    pub services: Option<Box<ServiceAccess>>,
}

/// Runs calls and keeps the journal.
pub struct Executor {
    registry: Registry,
    guard: Arc<PathGuard>,
    workspace: PathBuf,
    data_dir: PathBuf,
    journal: PathBuf,
    state: Mutex<State>,
    /// Held while the journal is synced.
    syncing: tokio::sync::Mutex<()>,
    /// Held while a disk hygiene pass runs.
    /// One pass at a time, and when the last one with all there is ended.
    hygiene: tokio::sync::Mutex<Option<std::time::Instant>>,
    #[cfg(test)]
    syncs: std::sync::atomic::AtomicU32,
    tasks: TaskTracker,
    /// The worker's own tools, which run in the worker even when a call names a sandbox.
    own_tools: Vec<String>,
    sandboxes: Arc<Sandboxes>,
    /// The workspace paths running calls use now (the guarded gate cleanup consults it).
    live: LiveCalls,
    /// The way to services with a hidden key; without one, calls get no addresses.
    relay: Option<Arc<Relay>>,
    /// The repo tool, for the background sweep of orphaned git directories and stores.
    repo: Option<Arc<crate::repo::RepoTool>>,
    /// Where free disk is read; tests replace it to drive the headroom thresholds.
    disk_probe: DiskProbe,
}

/// Reads the free space of a path; [`crate::caps::disk`] on a real worker.
pub(crate) type DiskProbe = Arc<dyn Fn(&Path) -> crate::caps::Disk + Send + Sync>;

impl Executor {
    /// An executor whose tools run in `workspace` and may not touch `data_dir`.
    ///
    /// # Errors
    /// The workspace cannot be created, or the journal cannot be read or written.
    pub fn new(data_dir: &Path, workspace: &Path) -> Result<Self, ExecutorError> {
        Self::with_tools(data_dir, workspace, Vec::new())
    }

    /// As [`Executor::new`], with the worker's own tools added to the standard ones.
    ///
    /// # Errors
    /// As [`Executor::new`].
    pub fn with_tools(
        data_dir: &Path,
        workspace: &Path,
        extra: Vec<Arc<dyn andaime_tools::Tool>>,
    ) -> Result<Self, ExecutorError> {
        std::fs::create_dir_all(workspace)
            .map_err(|source| ExecutorError::Io { path: workspace.to_owned(), source })?;
        let workspace = std::fs::canonicalize(workspace)
            .map_err(|source| ExecutorError::Io { path: workspace.to_owned(), source })?;
        andaime_pki::create_private_dir(data_dir)?;
        let mut registry = Registry::with_web(WebSettings::for_worker(data_dir));
        let mut own_tools = Vec::new();
        for tool in extra {
            own_tools.push(tool.spec().name);
            registry.add(tool);
        }
        let sandboxes = Arc::new(Sandboxes::new(SandboxSettings::new("worker"), &workspace, data_dir));
        let ex = Self {
            registry,
            guard: Arc::new(PathGuard::new(vec![data_dir.to_owned()])),
            workspace,
            data_dir: data_dir.to_owned(),
            journal: data_dir.join("execs.jsonl"),
            state: Mutex::new(State::new(KEEP)),
            syncing: tokio::sync::Mutex::default(),
            hygiene: tokio::sync::Mutex::default(),
            #[cfg(test)]
            syncs: std::sync::atomic::AtomicU32::default(),
            tasks: TaskTracker::new(),
            own_tools,
            sandboxes,
            live: LiveCalls::default(),
            relay: None,
            repo: None,
            disk_probe: Arc::new(crate::caps::disk),
        };
        ex.load_journal()?;
        Ok(ex)
    }

    /// Runs sandboxes with `settings` (by default: named after a worker called `worker`).
    #[must_use]
    pub fn with_sandboxes(mut self, settings: SandboxSettings) -> Self {
        self.sandboxes = Arc::new(Sandboxes::new(settings, &self.workspace, &self.data_dir));
        self
    }

    /// Lets calls reach services with a hidden key, and the package mirror, through `relay`. After
    /// [`Executor::with_sandboxes`]: those get it too.
    #[must_use]
    pub fn with_relay(mut self, relay: Arc<Relay>) -> Self {
        self.sandboxes.egress().relay_with(Arc::clone(&relay));
        self.sandboxes.mirror_with(Arc::clone(&relay));
        self.relay = Some(relay);
        self
    }

    /// Gives the executor its repo tool for the background disk sweep (`repo hygiene`).
    #[must_use]
    pub(crate) fn with_repo_tool(mut self, repo: Arc<crate::repo::RepoTool>) -> Self {
        self.repo = Some(repo);
        self
    }

    /// Reads free disk from `probe` instead of the machine, for the headroom tests.
    #[cfg(test)]
    pub(crate) fn with_disk_probe(
        mut self,
        probe: impl Fn(&Path) -> crate::caps::Disk + Send + Sync + 'static,
    ) -> Self {
        self.disk_probe = Arc::new(probe);
        self
    }

    /// The agents' sandboxes.
    #[must_use]
    pub fn sandboxes(&self) -> &Arc<Sandboxes> {
        &self.sandboxes
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn io(&self, source: std::io::Error) -> ExecutorError {
        ExecutorError::Io { path: self.journal.clone(), source }
    }

    /// The tools this worker runs.
    #[must_use]
    pub fn tool_names(&self) -> Vec<String> {
        self.registry.names().into_iter().map(str::to_owned).collect()
    }

    /// The ids running now.
    #[must_use]
    pub fn running_ids(&self) -> Vec<String> {
        self.lock().running.keys().cloned().collect()
    }

    #[must_use]
    pub fn running_count(&self) -> u32 {
        u32::try_from(self.lock().running.len()).unwrap_or(u32::MAX)
    }

    /// What the worker knows of an exec id already, without claiming it.
    #[must_use]
    pub fn seen(&self, exec_id: &str) -> Option<Seen> {
        let st = self.lock();
        if let Some((output, ms)) = st.finished(exec_id) {
            return Some(Seen::Done(output, ms));
        }
        st.running.contains_key(exec_id).then_some(Seen::Running)
    }

    /// Claims an exec id: new (journalled as started), already running, or already finished.
    /// [`Executor::run`] waits until the record is on the disk.
    ///
    /// # Errors
    /// The journal could not record the start; the call must not run then, because a crash
    /// could make it run twice.
    pub fn begin(&self, exec_id: &str) -> Result<Start, ExecutorError> {
        let mut st = self.lock();
        if let Some((output, ms)) = st.finished(exec_id) {
            return Ok(Start::AlreadyDone(output, ms));
        }
        if st.running.contains_key(exec_id) {
            return Ok(Start::AlreadyRunning);
        }
        self.append(&mut st, &JournalEntry::Started { exec_id: exec_id.to_owned() })?;
        let token = CancellationToken::new();
        st.running.insert(exec_id.to_owned(), token.clone());
        Ok(Start::New(token))
    }

    /// Cancels a running exec.
    pub fn cancel(&self, exec_id: &str) {
        if let Some(t) = self.lock().running.get(exec_id) {
            t.cancel();
        }
    }

    /// Cancels everything running, then waits up to `grace` for the calls to stop and record
    /// their results.
    pub async fn stop_all(&self, grace: Duration) {
        for t in self.lock().running.values() {
            t.cancel();
        }
        self.tasks.close();
        if tokio::time::timeout(grace, self.tasks.wait()).await.is_err() {
            tracing::warn!("some tool calls did not stop in time");
        }
        if tokio::time::timeout(grace, self.sandboxes.egress().close()).await.is_err() {
            tracing::warn!("some egress proxy connections did not end in time");
        }
    }

    /// Spawns a claimed call, tracked so that [`stop_all`](Self::stop_all) can wait for it.
    pub fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(task);
    }

    /// Runs a claimed call and records its result. Every failure is an error output.
    pub async fn run(&self, call: Call, cancel: CancellationToken, output: Option<OutputSink>) -> (ToolOutput, u64) {
        self.run_telling(call, cancel, output, &|_| {}).await
    }

    /// As [`Executor::run`]. When the call must first wait for the tools its checkout declares,
    /// `waits` is told within how many seconds it ends at the latest, its own time included.
    pub async fn run_telling(
        &self,
        call: Call,
        cancel: CancellationToken,
        output: Option<OutputSink>,
        waits: &(dyn Fn(u32) + Send + Sync),
    ) -> (ToolOutput, u64) {
        let started = Instant::now();
        let span = tracing::info_span!("exec", id = %call.exec_id, tool = %call.tool);
        let exec_id = call.exec_id.clone();
        let live_guard = LiveCallGuard::new(self.live.clone(), &exec_id, live_paths_for_call(&call));
        let token = call.services.as_deref().map(token_mask);
        let result = sendable(tracing::Instrument::instrument(self.run_inner(call, cancel, output, waits), span).await);
        // Before the journal: a command that prints its variables prints its token.
        let result = match token {
            Some(token) => without_token(result, &token),
            None => result,
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Err(e) = self.record_done(&exec_id, result.clone(), duration_ms) {
            tracing::error!(error = %e, "could not journal an exec result");
        }
        drop(live_guard);
        (result, duration_ms)
    }
}

#[cfg(test)]
mod tests;
