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

use crate::sandbox::{GATE_IDLE, Held, SandboxSettings, SandboxShell, Sandboxes, WORK_DIR};
use crate::services::Relay;
use crate::tools::{self, Need, Unready};
use andaime_core::{MAX_PICTURE_BYTES, MAX_PICTURES, Mask, ToolOutput};
use andaime_proto::{EGRESS_METADATA, EgressUse, Network, Sandbox, ServiceAccess, is_service_env};
use andaime_tools::{LiveCalls, OutputLimits, OutputSink, PathGuard, Registry, ShellHost, ToolCtx, WebSettings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Finished results remembered for repeated ids, by count...
const KEEP_DONE: usize = 50_000;
/// ...and by the total size of their output. Well under [`COMPACT_AT_BYTES`], so a compacted
/// journal is far below the next compaction.
const KEEP_DONE_BYTES: usize = 16 << 20;
/// The newest results keep their pictures, up to this size; older ones keep only their text.
const KEEP_PICTURE_BYTES: usize = 8 << 20;
/// Ids of finished execs remembered after their result was dropped.
const KEEP_KNOWN: usize = 200_000;
/// The journal is rewritten with only what is remembered once it grows past this, or past twice
/// its size after the last rewrite, whichever is more: a rewrite is never followed by another
/// right away.
const COMPACT_AT_BYTES: u64 = 32 << 20;
/// How long a tool gets to stop its processes after its time ran out.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often a call waits for tools: once, and again when its checkout asked for others by the
/// time they were there.
const TOOL_WAITS: u32 = 4;

/// Why the executor could not start.
#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error(transparent)]
    Pki(#[from] andaime_pki::PkiError),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum JournalEntry {
    Started {
        exec_id: String,
    },
    Done {
        exec_id: String,
        output: ToolOutput,
        duration_ms: u64,
    },
    /// Finished, its result no longer kept (written by compaction).
    Known {
        exec_id: String,
    },
}

/// What a dropped result is answered with.
const FORGOTTEN: &str = "This call already ran on this worker; its result is no longer kept. It was not run again.";

/// What is added to a result whose pictures were taken off it.
const SHED: &str = "\n[the pictures of this result are no longer kept]";

fn picture_bytes(output: &ToolOutput) -> usize {
    output.images.iter().map(|p| p.data_base64.len()).sum()
}

/// `output` with no more and no larger pictures than one message to the controller has room for.
/// The tools keep far below that; this holds whatever a tool does.
fn sendable(mut output: ToolOutput) -> ToolOutput {
    let most = MAX_PICTURE_BYTES.div_ceil(3) * 4;
    let made = output.images.len();
    output.images.retain(|p| p.data_base64.len() <= most);
    output.images.truncate(MAX_PICTURES);
    let left_out = made - output.images.len();
    if left_out > 0 {
        output.content.push_str(&format!(
            "\n[{left_out} pictures left out: a result has at most {MAX_PICTURES}, each of at most {} KB]",
            MAX_PICTURE_BYTES >> 10
        ));
    }
    output
}

/// Takes the token of a call out of what the call prints.
pub(crate) fn token_mask(access: &ServiceAccess) -> Mask {
    Mask::new([access.secret()])
}

fn without_token(mut output: ToolOutput, token: &Mask) -> ToolOutput {
    output.content = token.text(&output.content);
    let metadata = output.metadata.to_string();
    if token.finds(metadata.as_bytes()) {
        output.metadata = serde_json::from_str(&token.text(&metadata)).unwrap_or_default();
    }
    output
}

/// What a call is told whose services cannot be reached: without it, a test that was skipped for
/// want of the variable looks like the test's own fault.
fn no_addresses(access: &ServiceAccess, why: &str) -> String {
    let names: Vec<String> = access.vars.iter().map(|v| format!("${}", v.env)).collect();
    format!("[the worker could not set {} for this call: {why}]", names.join(", "))
}

/// The limits of what is remembered.
#[derive(Clone, Copy, Debug)]
struct Keep {
    results: usize,
    bytes: usize,
    /// Bytes of the results' pictures, on top of `bytes`.
    pictures: usize,
    known: usize,
}

const KEEP: Keep = Keep { results: KEEP_DONE, bytes: KEEP_DONE_BYTES, pictures: KEEP_PICTURE_BYTES, known: KEEP_KNOWN };

struct State {
    keep: Keep,
    running: HashMap<String, CancellationToken>,
    /// Results, and their ids oldest first.
    done: HashMap<String, (ToolOutput, u64)>,
    order: VecDeque<String>,
    done_bytes: usize,
    /// The results that still have their pictures, oldest first, and the pictures' bytes.
    pictured: VecDeque<String>,
    picture_bytes: usize,
    /// Ids of finished execs whose result was dropped, oldest first.
    known: HashSet<String>,
    known_order: VecDeque<String>,
    /// The journal's size, to know when to compact it.
    journal_bytes: u64,
    /// The size at which it is compacted next.
    compact_at: u64,
    /// The records written to it since the start, and how many of those are surely on the disk.
    written: u64,
    synced: u64,
}

impl State {
    fn new(keep: Keep) -> Self {
        Self {
            keep,
            running: HashMap::new(),
            done: HashMap::new(),
            order: VecDeque::new(),
            done_bytes: 0,
            pictured: VecDeque::new(),
            picture_bytes: 0,
            known: HashSet::new(),
            known_order: VecDeque::new(),
            journal_bytes: 0,
            compact_at: COMPACT_AT_BYTES,
            written: 0,
            synced: 0,
        }
    }

    fn remember(&mut self, id: String, output: ToolOutput, duration_ms: u64) {
        self.done_bytes = self.done_bytes.saturating_add(output.content.len());
        let pictures = picture_bytes(&output);
        match self.done.insert(id.clone(), (output, duration_ms)) {
            None => self.order.push_back(id.clone()),
            Some((old, _)) => self.dropped(&id, &old),
        }
        if pictures > 0 {
            self.picture_bytes = self.picture_bytes.saturating_add(pictures);
            self.pictured.push_back(id);
            self.shed_pictures();
        }
        while self.order.len() > self.keep.results || (self.done_bytes > self.keep.bytes && self.order.len() > 1) {
            let Some(old) = self.order.pop_front() else { break };
            if let Some((out, _)) = self.done.remove(&old) {
                self.dropped(&old, &out);
            }
            self.forget(old);
        }
    }

    /// Takes a result that is no longer kept out of the counts.
    fn dropped(&mut self, id: &str, output: &ToolOutput) {
        self.done_bytes = self.done_bytes.saturating_sub(output.content.len());
        let pictures = picture_bytes(output);
        if pictures > 0 {
            self.picture_bytes = self.picture_bytes.saturating_sub(pictures);
            self.pictured.retain(|p| p != id);
        }
    }

    /// Takes the pictures off the oldest results until the rest fits: a few megabytes of them
    /// must not push out the text of thousands of results. The newest result keeps its own.
    fn shed_pictures(&mut self) {
        while self.picture_bytes > self.keep.pictures && self.pictured.len() > 1 {
            let Some(oldest) = self.pictured.pop_front() else { break };
            let Some((output, _)) = self.done.get_mut(&oldest) else { continue };
            self.picture_bytes = self.picture_bytes.saturating_sub(picture_bytes(output));
            output.images.clear();
            output.content.push_str(SHED);
            self.done_bytes = self.done_bytes.saturating_add(SHED.len());
        }
    }

    /// Keeps only the fact that `id` finished: its result is gone.
    fn forget(&mut self, id: String) {
        if self.known.insert(id.clone()) {
            self.known_order.push_back(id);
        }
        while self.known_order.len() > self.keep.known {
            let Some(old) = self.known_order.pop_front() else { break };
            self.known.remove(&old);
        }
    }

    /// The answer for an id that already finished, if it did.
    fn finished(&self, id: &str) -> Option<(ToolOutput, u64)> {
        match self.done.get(id) {
            Some((output, ms)) => Some((output.clone(), *ms)),
            None if self.known.contains(id) => Some((ToolOutput::error(FORGOTTEN), 0)),
            None => None,
        }
    }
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
}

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
            #[cfg(test)]
            syncs: std::sync::atomic::AtomicU32::default(),
            tasks: TaskTracker::new(),
            own_tools,
            sandboxes,
            live: LiveCalls::default(),
            relay: None,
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

    fn load_journal(&self) -> Result<(), ExecutorError> {
        let file = match std::fs::File::open(&self.journal) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(self.io(e)),
        };
        let mut started = Vec::new();
        // Every id the file says finished, whatever is kept in memory: an id evicted from memory
        // is not interrupted.
        let mut finished_ids = HashSet::new();
        let mut st = self.lock();
        let mut file = std::io::BufReader::new(file);
        // Bytes, not text: a crash can end the file in the middle of a letter.
        let mut line = Vec::new();
        let mut torn = false;
        while file.read_until(b'\n', &mut line).map_err(|e| self.io(e))? > 0 {
            torn = !line.ends_with(b"\n");
            let entry = serde_json::from_slice::<JournalEntry>(&line);
            let blank = line.trim_ascii().is_empty();
            line.clear();
            // A torn last line (a crash mid-append) is skipped.
            match entry {
                _ if blank => {}
                Ok(JournalEntry::Started { exec_id }) => started.push(exec_id),
                Ok(JournalEntry::Done { exec_id, output, duration_ms }) => {
                    finished_ids.insert(exec_id.clone());
                    st.remember(exec_id, output, duration_ms);
                }
                Ok(JournalEntry::Known { exec_id }) => {
                    finished_ids.insert(exec_id.clone());
                    st.forget(exec_id);
                }
                Err(_) => tracing::warn!("skipped an unreadable journal line"),
            }
        }
        let mut seen = HashSet::new();
        let interrupted: Vec<String> =
            started.into_iter().filter(|id| !finished_ids.contains(id) && seen.insert(id.clone())).collect();
        drop(finished_ids);
        let finished = st.known.len() + st.done.len();
        if torn {
            // The next record would continue the torn line and be as unreadable as it.
            self.write_line(&mut st, "")?;
        }
        drop(st);
        for exec_id in interrupted {
            let output = ToolOutput::error(
                "The worker stopped before this call finished. It was not run again, because a half-run call \
                 may already have changed files; check its effects before retrying.",
            );
            self.record_done(&exec_id, output, 0)?;
        }
        if finished > 0 {
            tracing::info!(results = finished, "loaded finished execs from the journal");
        }
        let mut st = self.lock();
        st.journal_bytes = std::fs::metadata(&self.journal).map_or(0, |m| m.len());
        if st.journal_bytes > st.compact_at {
            self.compact(&mut st)?;
        }
        Ok(())
    }

    /// Rewrites the journal with only what is remembered: `known` and `done` records, and a
    /// `started` record for every call running now. The caller holds the state lock, which
    /// every journal write takes, so no record is lost.
    fn compact(&self, st: &mut State) -> Result<(), ExecutorError> {
        let mut text = String::new();
        let mut line = |entry: &JournalEntry| {
            if let Ok(l) = serde_json::to_string(entry) {
                text.push_str(&l);
                text.push('\n');
            }
        };
        for id in &st.known_order {
            line(&JournalEntry::Known { exec_id: id.clone() });
        }
        for id in &st.order {
            if let Some((output, duration_ms)) = st.done.get(id) {
                line(&JournalEntry::Done { exec_id: id.clone(), output: output.clone(), duration_ms: *duration_ms });
            }
        }
        for id in st.running.keys() {
            line(&JournalEntry::Started { exec_id: id.clone() });
        }
        andaime_pki::write_private(&self.journal, text.as_bytes())?;
        st.journal_bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
        st.compact_at = COMPACT_AT_BYTES.max(st.journal_bytes.saturating_mul(2));
        // The new file was synced before it took the old one's place.
        st.synced = st.written;
        tracing::info!(bytes = st.journal_bytes, "compacted the exec journal");
        Ok(())
    }

    /// Appends one record, for [`Executor::on_disk`] to sync. The caller holds the state lock.
    fn append(&self, st: &mut State, entry: &JournalEntry) -> Result<(), ExecutorError> {
        let line = serde_json::to_string(entry).map_err(|e| self.io(std::io::Error::other(e)))?;
        self.write_line(st, &line)
    }

    fn write_line(&self, st: &mut State, line: &str) -> Result<(), ExecutorError> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.journal).map_err(|e| self.io(e))?;
        writeln!(file, "{line}").map_err(|e| self.io(e))?;
        st.journal_bytes = st.journal_bytes.saturating_add(u64::try_from(line.len() + 1).unwrap_or(u64::MAX));
        st.written += 1;
        Ok(())
    }

    /// Waits until every record written so far is on the disk. On a busy disk a sync takes seconds:
    /// it holds neither the state nor a thread of the runtime, and calls that wait at the same time
    /// share one.
    async fn on_disk(&self) -> std::io::Result<()> {
        let mine = self.lock().written;
        let _turn = self.syncing.lock().await;
        let upto = {
            let st = self.lock();
            if st.synced >= mine {
                return Ok(());
            }
            st.written
        };
        #[cfg(test)]
        self.syncs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let journal = self.journal.clone();
        // A compaction may replace the file meanwhile: the new one is synced and has these records.
        tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().append(true).open(journal)?.sync_data())
            .await
            .map_err(std::io::Error::other)??;
        let mut st = self.lock();
        st.synced = st.synced.max(upto);
        Ok(())
    }

    fn record_done(&self, exec_id: &str, output: ToolOutput, duration_ms: u64) -> Result<(), ExecutorError> {
        let mut st = self.lock();
        let entry = JournalEntry::Done { exec_id: exec_id.to_owned(), output, duration_ms };
        let result = self.append(&mut st, &entry);
        if let JournalEntry::Done { exec_id, output, duration_ms } = entry {
            st.running.remove(&exec_id);
            st.remember(exec_id, output, duration_ms);
        }
        result?;
        if st.journal_bytes > st.compact_at {
            self.compact(&mut st)?;
        }
        Ok(())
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

    async fn run_inner(
        &self,
        call: Call,
        cancel: CancellationToken,
        output: Option<OutputSink>,
        waits: &(dyn Fn(u32) + Send + Sync),
    ) -> ToolOutput {
        if cancel.is_cancelled() {
            return ToolOutput::error("Cancelled before it started.");
        }
        // Without its start on the disk, a call could run twice after a crash. One that changes
        // nothing may.
        if !self.registry.get(&call.tool).is_some_and(|tool| tool.read_only())
            && let Err(e) = self.on_disk().await
        {
            tracing::error!(error = %e, "could not sync the exec journal");
            return ToolOutput::error(format!(
                "The worker could not note that this call starts, so it did not run: {e}"
            ));
        }
        let Call { tool, input, cwd, timeout, sandbox, web_proxy, services, .. } = call;
        let place = match sandbox {
            None => Place {
                guard: Arc::clone(&self.guard),
                default_cwd: self.workspace.clone(),
                container: None,
                agent: None,
                exclusive: false,
                proxied: false,
            },
            Some(sandbox) => match self.sandboxed(sandbox, &tool) {
                Ok(place) => place,
                Err(message) => return ToolOutput::error(format!("Error: {message}")),
            },
        };
        // A sandboxed agent's call: a checkout a crashed call or failed move-back left held goes
        // back before the agent's folder is mounted or its working directory looked for. The scan
        // runs off the runtime thread; concurrent calls serialize inside the claims lock and a
        // second restore of the same workspace returns at once.
        if place.agent.is_some() {
            let workspace = self.workspace.clone();
            let restored = tokio::task::spawn_blocking(move || crate::repo::restore_held(&workspace)).await;
            match restored {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "could not restore checkouts held since an earlier call");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not restore checkouts held since an earlier call");
                }
            }
        }
        let timed_out = || {
            ToolOutput::error(format!("Error: the call did not finish within {} s and was stopped.", timeout.as_secs()))
        };
        let mut waited = 0;
        let (deadline, held, cwd, checkout) = loop {
            let deadline = Instant::now() + timeout;
            let (held, cwd) = match self.enter(&place, cwd.as_deref(), deadline, &cancel).await {
                Ok(Some(entered)) => entered,
                Ok(None) => return timed_out(),
                Err(message) => return ToolOutput::error(message),
            };
            let declared = match &place.container {
                Some((sandbox, root)) if tools::wants_tools(&tool) => {
                    self.sandboxes.declared(sandbox, root, &place.guard, &cwd).await
                }
                _ => Ok(None),
            };
            let need = match declared {
                Ok(None) => break (deadline, held, cwd, None),
                Ok(Some(tools::Start::Now(checkout))) => break (deadline, held, cwd, Some(checkout)),
                Ok(Some(tools::Start::After(need))) => need,
                Err(why) => return tools::not_run(&why),
            };
            // Others of the agent's calls may go on meanwhile.
            drop(held);
            if waited == TOOL_WAITS {
                return tools::not_run(&Unready::Unavailable("what is declared keeps changing".to_owned()));
            }
            waited += 1;
            waits(Need::up_to_secs().saturating_add(u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX)));
            tokio::select! {
                biased;
                () = cancel.cancelled() => return ToolOutput::error("Cancelled while waiting for its tools."),
                met = need.meet() => if let Err(why) = met {
                    return tools::not_run(&why);
                },
            }
        };
        // A sandbox on the egress `proxy` network already leaves through the worker's proxy;
        // the controller's web proxy would bypass that profile, so it is not used there.
        let web_proxy = if place.proxied { None } else { web_proxy };
        let (services, unreachable) = match &services {
            None => (Vec::new(), None),
            Some(access) => match self.addresses(access, place.container.as_ref().map(|(s, _)| &s.network)).await {
                Ok(services) => (services, None),
                Err(why) => (Vec::new(), Some(no_addresses(access, &why))),
            },
        };
        let env = if place.container.is_some() { Vec::new() } else { services.clone() };
        let shell_host = place.container.map(|(sandbox, root)| -> Arc<dyn ShellHost> {
            let (sandboxes, checkout) = (Arc::clone(&self.sandboxes), checkout.clone());
            Arc::new(SandboxShell { sandboxes, sandbox, root, checkout, services })
        });
        let ctx = ToolCtx {
            cwd,
            guard: place.guard,
            cancel: cancel.clone(),
            output,
            limits: OutputLimits::default(),
            shell_host,
            web_proxy,
            live: self.live.clone(),
            exec_id: Some(call.exec_id.clone()),
            env,
        };
        let proxied = place.agent.as_deref().filter(|_| place.proxied);
        let out = {
            let run = async {
                let egress = self.sandboxes.egress();
                if let Some(agent) = proxied {
                    egress.begin_call(agent);
                }
                let out = self.registry.run(&tool, input, &ctx).await;
                // The agent's lock is held: the requests counted are this call's.
                match proxied.and_then(|agent| egress.end_call(agent)) {
                    Some(usage) => with_egress(out, &usage),
                    None => out,
                }
            };
            tokio::pin!(run);
            tokio::select! {
                out = &mut run => out,
                () = tokio::time::sleep_until(deadline) => {
                    cancel.cancel();
                    // Let the tool stop what it started (a shell kills its process group).
                    if tokio::time::timeout(STOP_GRACE, &mut run).await.is_err() {
                        tracing::warn!("the tool did not stop after its time ran out");
                    }
                    timed_out()
                }
            }
            // A call that did not stop is dropped here, with whatever it had not finished.
        };
        let out = match &checkout {
            Some(checkout) => tools::with_tools(out, checkout),
            None => out,
        };
        let out = match place.agent.as_deref().and_then(|agent| self.sandboxes.take_stopped(agent)) {
            Some(why) => tools::cut_short(out, why),
            None => out,
        };
        let out = match unreachable {
            Some(note) => ToolOutput { content: format!("{}\n{note}", out.content), ..out },
            None => out,
        };
        if tool == "repo" && place.agent.is_none() {
            // It may have removed gate checkouts: their containers go with them.
            self.sandboxes.sweep_gate_containers(GATE_IDLE).await;
        }
        let Some((agent, held)) = place.agent.as_deref().zip(held) else { return out };
        // Whatever a shell call left in the agent's container (all of it, if the call was
        // dropped part way) is confirmed gone before the lock goes to anyone else.
        let mut out = out;
        if let Err(e) = self.sandboxes.settle_dirty(agent).await {
            out.content = format!("{}\n[{e}]", out.content);
            out.is_error = true;
        }
        drop(held);
        out
    }

    /// The variables with the addresses of a call's services, as its command reaches them from
    /// `network`: that of its sandbox, or `None` for a command on this machine itself.
    async fn addresses(
        &self,
        access: &ServiceAccess,
        network: Option<&Network>,
    ) -> Result<Vec<(String, String)>, String> {
        let relay = self.relay.as_ref().ok_or("this worker has no relay")?;
        let base = match network {
            None => relay.on_loopback().await,
            Some(Network::Default) => relay.on_bridge(&self.sandboxes.docker).await,
            Some(Network::Proxy) => Ok(Relay::through_the_proxy()),
            Some(Network::Disabled | Network::Unknown(_)) => return Err("its sandbox has no network".to_owned()),
        };
        let base = base.map_err(|e| {
            tracing::warn!(error = %e, "a call runs without the addresses of its services");
            e.to_string()
        })?;
        let vars = access.vars.iter().filter(|v| is_service_env(&v.env));
        Ok(vars.map(|v| (v.env.clone(), access.address(&base, &v.service))).collect())
    }

    /// Takes the lock of the call's agent, if it has one, and finds its working directory;
    /// `Ok(None)` when `deadline` comes first.
    ///
    /// A sandboxed agent's shell call runs alone, and so does a call of the worker's own tools in
    /// its folder; its file tools run together. The lock is held outside the call, so it outlives
    /// a call stopped part way. It is taken before the working directory is looked for: a
    /// concurrent repo call holds the agent's lock while its checkout is moved into
    /// `.andaime-held`, and a file tool waiting for the lock must see the checkout back, not
    /// report it missing.
    ///
    /// # Errors
    /// What to answer instead of running the call.
    async fn enter(
        &self,
        place: &Place,
        cwd: Option<&str>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Option<(Option<Held>, PathBuf)>, String> {
        let held = match &place.agent {
            None => None,
            Some(agent) => {
                match tokio::time::timeout_at(deadline, self.sandboxes.hold(agent, place.exclusive, cancel)).await {
                    Err(_) => {
                        cancel.cancel();
                        return Ok(None);
                    }
                    Ok(Ok(Some(held))) => Some(held),
                    Ok(Ok(None)) => return Err("Cancelled while waiting for the agent's running call.".to_owned()),
                    Ok(Err(e)) => return Err(format!("Error: {e}")),
                }
            }
        };
        let cwd = match cwd {
            None => place.default_cwd.clone(),
            Some(dir) => place
                .guard
                .resolve(&self.workspace, dir)
                .map_err(|e| format!("Error: the working directory is not allowed: {e}"))?,
        };
        if !cwd.is_dir() {
            return Err(format!("Error: the working directory {} does not exist.", cwd.display()));
        }
        Ok(Some((held, cwd)))
    }

    /// Where a sandboxed call runs: confined to the agent's folder, `shell` and the web tools'
    /// programs in its container.
    /// The worker's own tools (`repo`) run in the worker, from the workspace, but may touch only
    /// the agent's folder, and while none of the agent's processes runs.
    fn sandboxed(&self, sandbox: Sandbox, tool: &str) -> Result<Place, String> {
        sandbox.validate().map_err(|e| format!("the sandbox is not valid: {e}"))?;
        let root = self.sandboxes.folder_of(&sandbox).map_err(|e| e.to_string())?;
        let agent = sandbox.name.clone();
        let guard = Arc::new(self.guard.confined(&root, Some(WORK_DIR)));
        if self.own_tools.iter().any(|t| t == tool) {
            return Ok(Place {
                guard,
                default_cwd: self.workspace.clone(),
                container: None,
                agent: Some(agent),
                exclusive: true,
                proxied: false,
            });
        }
        // A call that runs commands is alone, and so is one of the web tools: their programs run in
        // the container or host outside the confined folder.
        let alone = tools::wants_tools(tool) || matches!(tool, "web_fetch" | "browse");
        let proxied = alone && sandbox.network == Network::Proxy;
        Ok(Place {
            guard,
            default_cwd: root.clone(),
            container: Some((sandbox, root)),
            agent: Some(agent),
            exclusive: alone,
            proxied,
        })
    }
}

/// Registers a call's workspace paths in the live-call registry until it ends.
struct LiveCallGuard {
    live: LiveCalls,
    exec_id: String,
}

impl LiveCallGuard {
    fn new(live: LiveCalls, exec_id: &str, paths: Vec<String>) -> Self {
        live.begin(exec_id, paths);
        Self { live, exec_id: exec_id.to_owned() }
    }
}

impl Drop for LiveCallGuard {
    fn drop(&mut self) {
        self.live.end(&self.exec_id);
    }
}

/// The workspace paths a call uses while it runs: its working directory, and a repo call's
/// `dir`. A guarded `clean_gate` call registers nothing: the directory it removes must not look
/// busy because of the cleanup call itself.
fn live_paths_for_call(call: &Call) -> Vec<String> {
    if call.tool == "repo" && call.input.get("action").and_then(Value::as_str) == Some("clean_gate") {
        return Vec::new();
    }
    let mut paths = Vec::new();
    if let Some(cwd) = &call.cwd {
        paths.push(cwd.clone());
    }
    if call.tool == "repo"
        && let Some(dir) = call.input.get("dir").and_then(Value::as_str)
    {
        paths.push(dir.to_owned());
    }
    paths
}

/// `out` with `usage` in its metadata, under [`EGRESS_METADATA`].
fn with_egress(out: ToolOutput, usage: &EgressUse) -> ToolOutput {
    match serde_json::to_value(usage) {
        Ok(usage) => tools::with_metadata(out, [(EGRESS_METADATA, usage)]),
        Err(_) => out,
    }
}

/// Where one call runs.
struct Place {
    guard: Arc<PathGuard>,
    default_cwd: PathBuf,
    /// The container its commands run in, and the agent's folder on the worker.
    container: Option<(Sandbox, PathBuf)>,
    /// The sandboxed agent whose lock the call holds.
    agent: Option<String>,
    /// Whether it holds the lock alone.
    exclusive: bool,
    /// Whether the call's requests to the egress proxy are counted in its result.
    proxied: bool,
}

#[cfg(test)]
mod tests {
    fn out(text: &str) -> ToolOutput {
        ToolOutput::ok(text)
    }

    #[test]
    fn a_dropped_result_still_answers_that_the_call_ran() {
        let mut st = State::new(Keep { results: 2, bytes: 1 << 20, pictures: 0, known: 10 });
        for i in 1..=4 {
            st.remember(format!("x_{i}"), out(&format!("r{i}")), 1);
        }
        assert_eq!(st.done.len(), 2, "two results kept");
        assert_eq!(st.finished("x_4").unwrap().0.content, "r4");
        let (old, _) = st.finished("x_1").unwrap();
        assert!(old.is_error && old.content.contains("already ran"), "never run again: {}", old.content);
        assert!(st.finished("x_9").is_none());
    }

    #[test]
    fn results_are_capped_by_size_and_ids_by_count() {
        let mut st = State::new(Keep { results: 100, bytes: 10, pictures: 0, known: 2 });
        for id in ["a", "b", "c", "d", "e", "f"] {
            st.remember(id.into(), out("123456"), 1);
        }
        assert_eq!((st.done.len(), st.done_bytes), (1, 6), "over 10 bytes: older results go");
        assert_eq!(st.known.len(), 2, "the ids of dropped results are bounded too");
        assert!(st.finished("e").is_some_and(|(o, _)| o.is_error), "dropped, still known to have run");
        assert!(st.finished("f").is_some_and(|(o, _)| !o.is_error));
        assert!(st.finished("a").is_none(), "the oldest id is finally forgotten");
    }

    fn pictured(text: &str, sizes: &[usize]) -> ToolOutput {
        out(text).with_images(sizes.iter().map(|&n| Picture::new("p", "image/jpeg", "A".repeat(n))).collect())
    }

    #[test]
    fn old_results_lose_their_pictures_before_their_text() {
        let mut st = State::new(Keep { results: 3, bytes: 1 << 20, pictures: 100, known: 10 });
        st.remember("a".into(), pictured("a", &[30, 30]), 1);
        st.remember("b".into(), out("b"), 1);
        st.remember("c".into(), pictured("c", &[60]), 1);
        let images = |st: &State, id: &str| st.finished(id).unwrap().0.images.len();
        assert_eq!((images(&st, "a"), images(&st, "c")), (0, 1), "120 bytes: the oldest go");
        assert_eq!(st.finished("a").unwrap().0.content, format!("a{SHED}"));
        assert_eq!((st.picture_bytes, st.done_bytes), (60, 3 + SHED.len()));
        st.remember("c".into(), pictured("again", &[70]), 1);
        assert_eq!((st.picture_bytes, st.pictured.len()), (70, 1), "a repeated id counts once");
        st.remember("d".into(), pictured("d", &[500]), 1);
        assert_eq!((images(&st, "c"), images(&st, "d")), (0, 1), "the newest keeps its own whatever their size");
        for id in ["e", "f", "g"] {
            st.remember(id.into(), out(id), 1);
        }
        assert_eq!((st.picture_bytes, st.pictured.len(), st.done_bytes), (0, 0, 3));
    }

    #[test]
    fn a_result_never_holds_more_pictures_than_a_message_has_room_for() {
        let most = MAX_PICTURE_BYTES.div_ceil(3) * 4;
        let fine = sendable(pictured("ok", &[most, 1]));
        assert_eq!((fine.content.as_str(), fine.images.len()), ("ok", 2));
        let cut = sendable(pictured("ok", &[most + 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]));
        assert_eq!(cut.images.len(), MAX_PICTURES);
        assert!(cut.content.contains("[2 pictures left out"), "{}", cut.content);
        assert!(MAX_PICTURES * most < andaime_proto::MAX_MESSAGE_BYTES * 3 / 4, "with room for the text");
    }

    #[test]
    fn a_compacted_journal_is_not_compacted_again_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        {
            let mut st = ex.lock();
            for i in 0..3 {
                st.remember(format!("x_{i}"), out(&"y".repeat(1000)), 1);
            }
            ex.compact(&mut st).unwrap();
            assert_eq!(st.compact_at, COMPACT_AT_BYTES, "a small journal keeps the floor");
            st.journal_bytes = COMPACT_AT_BYTES; // as if the kept results were that big
            st.compact_at = COMPACT_AT_BYTES.max(st.journal_bytes.saturating_mul(2));
            assert_eq!(st.compact_at, 2 * COMPACT_AT_BYTES, "the next one waits for twice the size");
        }
        let Start::New(_) = ex.begin("z").unwrap() else { panic!() };
        ex.record_done("z", out("ok"), 1).unwrap();
        assert!(ex.lock().journal_bytes > COMPACT_AT_BYTES, "no rewrite below the raised mark");
        assert!(matches!(ex.seen("z"), Some(Seen::Done(..))));
        assert!(ex.seen("nope").is_none());
    }

    #[test]
    fn compaction_keeps_results_known_ids_and_running_calls() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let Start::New(_) = ex.begin("running").unwrap() else { panic!() };
        for i in 0..3 {
            let Start::New(_) = ex.begin(&format!("x_{i}")).unwrap() else { panic!() };
            ex.record_done(&format!("x_{i}"), out("ok"), 1).unwrap();
        }
        {
            let mut st = ex.lock();
            st.keep = Keep { results: 1, bytes: 1 << 20, pictures: 0, known: 100 };
            st.remember("x_2".into(), out("ok"), 1);
            ex.compact(&mut st).unwrap();
        }
        drop(ex);
        let ex = executor(dir.path());
        assert!(matches!(ex.begin("x_0").unwrap(), Start::AlreadyDone(o, _) if o.is_error), "known, not rerun");
        assert!(matches!(ex.begin("x_2").unwrap(), Start::AlreadyDone(o, _) if !o.is_error));
        let Start::AlreadyDone(o, _) = ex.begin("running").unwrap() else { panic!("running must not rerun") };
        assert!(o.content.contains("stopped before"));
    }

    use super::*;
    use andaime_core::Picture;
    use serde_json::json;

    fn executor(dir: &Path) -> Executor {
        Executor::new(&dir.join("data"), &dir.join("ws")).unwrap()
    }

    fn call(exec_id: &str, tool: &str, input: Value) -> Call {
        Call {
            exec_id: exec_id.into(),
            tool: tool.into(),
            input,
            cwd: None,
            timeout: Duration::from_secs(30),
            sandbox: None,
            web_proxy: None,
            services: None,
        }
    }

    async fn run_new(ex: &Executor, c: Call) -> ToolOutput {
        let Ok(Start::New(cancel)) = ex.begin(&c.exec_id) else { panic!("{} is not new", c.exec_id) };
        ex.run(c, cancel, None).await.0
    }

    #[tokio::test]
    async fn a_call_runs_once_per_id_and_is_remembered_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        std::fs::write(dir.path().join("ws/hello.txt"), "hi there\n").unwrap();
        let Ok(Start::New(cancel)) = ex.begin("x_1") else { panic!("new id") };
        assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyRunning)));
        assert_eq!(ex.running_ids(), ["x_1"]);
        let (out, _) = ex.run(call("x_1", "read", json!({"path": "hello.txt"})), cancel, None).await;
        assert!(!out.is_error && out.content.contains("hi there"), "{}", out.content);
        assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(ref again, _)) if *again == out));
        assert_eq!(ex.running_count(), 0);
        drop(ex);
        let ex = executor(dir.path());
        assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(..))), "the journal survives a restart");
    }

    #[tokio::test]
    async fn a_call_interrupted_by_a_crash_is_never_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let Ok(Start::New(_)) = ex.begin("x_crash") else { panic!("new id") };
        drop(ex); // the worker dies mid-call
        let ex = executor(dir.path());
        let Ok(Start::AlreadyDone(out, _)) = ex.begin("x_crash") else { panic!("must not run again") };
        assert!(out.is_error && out.content.contains("not run again"), "{}", out.content);
    }

    #[tokio::test]
    async fn a_call_cancelled_before_it_starts_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let Ok(Start::New(cancel)) = ex.begin("x_c") else { panic!("new id") };
        cancel.cancel();
        let (out, _) = ex.run(call("x_c", "write", json!({"path": "made.txt", "content": "x"})), cancel, None).await;
        assert!(out.is_error && out.content.contains("Cancelled"), "{}", out.content);
        assert!(!dir.path().join("ws/made.txt").exists());
    }

    #[tokio::test]
    async fn a_torn_journal_line_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        run_new(&ex, call("x_1", "list", json!({}))).await;
        drop(ex);
        let journal = dir.path().join("data/execs.jsonl");
        let mut text = std::fs::read_to_string(&journal).unwrap();
        text.push_str("{\"event\":\"done\",\"exec_id\":\"x_2\",\"outp");
        std::fs::write(&journal, text).unwrap();
        let ex = executor(dir.path());
        assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(..))));
        assert!(matches!(ex.begin("x_2"), Ok(Start::New(_))));
        drop(ex);
        let ex = executor(dir.path());
        assert!(matches!(ex.begin("x_2"), Ok(Start::AlreadyDone(..))), "the record after a torn line counts");
        drop(ex);
        let mut bytes = std::fs::read(&journal).unwrap();
        bytes.extend_from_slice(b"{\"event\":\"done\",\"exec_id\":\"\xc3");
        std::fs::write(&journal, bytes).unwrap();
        let ex = executor(dir.path());
        assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(..))), "torn in the middle of a letter");
    }

    #[tokio::test]
    async fn only_calls_that_change_something_wait_for_the_disk_and_they_share_a_sync() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let syncs = || ex.syncs.load(std::sync::atomic::Ordering::Relaxed);
        for (id, tool) in [("r_1", "list"), ("r_2", "glob"), ("r_3", "read")] {
            run_new(&ex, call(id, tool, json!({"path": ".", "pattern": "*"}))).await;
        }
        assert_eq!(syncs(), 0, "reading twice does no harm");
        run_new(&ex, call("w_1", "write", json!({"path": "a.txt", "content": "a"}))).await;
        assert_eq!(syncs(), 1);
        {
            let st = ex.lock();
            assert_eq!((st.written, st.synced), (8, 7), "its start is on the disk, its result follows later");
        }

        let turn = ex.syncing.lock().await;
        let write = |id: &str| run_new(&ex, call(id, "write", json!({"path": format!("{id}.txt"), "content": "b"})));
        let (a, b, c, ()) = tokio::join!(write("w_2"), write("w_3"), write("w_4"), async {
            tokio::task::yield_now().await;
            assert_eq!(ex.running_count(), 3, "a slow disk holds up no other call's start");
            assert!(!dir.path().join("ws/w_2.txt").exists(), "nor does one run before its record is safe");
            drop(turn);
        });
        assert!(!a.is_error && !b.is_error && !c.is_error);
        assert_eq!(syncs(), 2, "one sync for all three");
    }

    #[tokio::test]
    async fn a_call_whose_start_cannot_be_kept_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let Ok(Start::New(cancel)) = ex.begin("x_1") else { panic!("new id") };
        std::fs::remove_file(dir.path().join("data/execs.jsonl")).unwrap();
        let write = call("x_1", "write", json!({"path": "made.txt", "content": "a"}));
        let (out, _) = ex.run(write, cancel, None).await;
        assert!(out.is_error && out.content.contains("did not run"), "{}", out.content);
        assert!(!dir.path().join("ws/made.txt").exists());
    }

    #[tokio::test]
    async fn the_data_directory_is_off_limits() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let key = dir.path().join("data/worker.key");
        std::fs::write(&key, "secret").unwrap();
        let out = run_new(&ex, call("x_2", "read", json!({"path": key.to_string_lossy()}))).await;
        assert!(out.is_error && !out.content.contains("secret"), "{}", out.content);
        let mut in_data = call("x_3", "list", json!({}));
        in_data.cwd = Some(dir.path().join("data").to_string_lossy().into_owned());
        let out = run_new(&ex, in_data).await;
        assert!(out.is_error && out.content.contains("not allowed"), "{}", out.content);
    }

    #[tokio::test]
    async fn an_unknown_tool_is_an_error_output() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        assert!(ex.tool_names().iter().any(|t| t == "shell"));
        let out = run_new(&ex, call("x_4", "task", json!({}))).await;
        assert!(out.is_error, "{}", out.content);
    }

    /// A workspace with two agents' folders, a file in each, and the worker's key.
    fn agents(dir: &Path) -> Executor {
        let ex = executor(dir);
        for (agent, text) in [("a", "mine"), ("b", "theirs")] {
            std::fs::create_dir_all(dir.join(format!("ws/agents/{agent}/T-1"))).unwrap();
            std::fs::write(dir.join(format!("ws/agents/{agent}/T-1/notes.txt")), text).unwrap();
        }
        std::fs::write(dir.join("ws/top.txt"), "workspace").unwrap();
        std::fs::write(dir.join("data/worker.key"), "secret").unwrap();
        ex
    }

    fn sandbox(name: &str) -> Sandbox {
        Sandbox {
            name: name.into(),
            dir: format!("agents/{name}"),
            image: crate::sandbox::DEFAULT_IMAGE.into(),
            cpus: 1.0,
            memory_mb: 1024,
            pids: 256,
            network: andaime_proto::Network::Disabled,
            egress: None,
        }
    }

    fn sandboxed(exec_id: &str, tool: &str, input: Value, cwd: Option<&str>) -> Call {
        Call { cwd: cwd.map(str::to_owned), sandbox: Some(sandbox("a")), ..call(exec_id, tool, input) }
    }

    #[tokio::test]
    async fn sandboxed_file_tools_stay_in_the_agents_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ex = agents(dir.path());
        let ok = |out: &ToolOutput, want: &str| assert!(!out.is_error && out.content.contains(want), "{}", out.content);
        let out = run_new(&ex, sandboxed("s1", "read", json!({"path": "T-1/notes.txt"}), None)).await;
        ok(&out, "mine");
        let out = run_new(&ex, sandboxed("s2", "read", json!({"path": "notes.txt"}), Some("agents/a/T-1"))).await;
        ok(&out, "mine");
        // `/work` names the agent's folder, as it does in the container.
        let out = run_new(&ex, sandboxed("s3", "read", json!({"path": "/work/T-1/notes.txt"}), None)).await;
        ok(&out, "mine");
        let out = run_new(&ex, sandboxed("s4", "list", json!({}), Some("/work/T-1"))).await;
        ok(&out, "notes.txt");
        let out = run_new(&ex, sandboxed("s5", "write", json!({"path": "new.txt", "content": "x"}), None)).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(dir.path().join("ws/agents/a/new.txt").exists());

        let key = dir.path().join("data/worker.key");
        let theirs = dir.path().join("ws/agents/b/T-1/notes.txt");
        for (n, path) in [
            "../b/T-1/notes.txt".to_owned(),
            "../../top.txt".to_owned(),
            "/work/../b/T-1/notes.txt".to_owned(),
            theirs.to_string_lossy().into_owned(),
            key.to_string_lossy().into_owned(),
        ]
        .into_iter()
        .enumerate()
        {
            let out = run_new(&ex, sandboxed(&format!("out{n}"), "read", json!({"path": path}), None)).await;
            assert!(out.is_error, "{path}: {}", out.content);
            assert!(
                !out.content.contains("theirs")
                    && !out.content.contains("secret")
                    && !out.content.contains("workspace")
            );
        }
        let out = run_new(&ex, sandboxed("g1", "grep", json!({"pattern": "theirs", "path": ".."}), None)).await;
        assert!(out.is_error && out.content.contains("only folder"), "{}", out.content);
        // The working directory must be in the agent's folder too.
        for (n, cwd) in ["agents/b", ".", "agents"].into_iter().enumerate() {
            let out = run_new(&ex, sandboxed(&format!("cwd{n}"), "list", json!({}), Some(cwd))).await;
            assert!(out.is_error && out.content.contains("not allowed"), "{cwd}: {}", out.content);
        }
    }

    #[tokio::test]
    async fn a_bad_sandbox_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ex = agents(dir.path());
        let mut c = sandboxed("bad1", "write", json!({"path": "x.txt", "content": "x"}), None);
        if let Some(s) = c.sandbox.as_mut() {
            s.dir = "../outside".into();
        }
        let out = run_new(&ex, c).await;
        assert!(out.is_error && out.content.contains("sandbox.dir"), "{}", out.content);
        let mut c = sandboxed("bad2", "list", json!({}), None);
        if let Some(s) = c.sandbox.as_mut() {
            s.network = andaime_proto::Network::Unknown("proxy:x".into());
        }
        let out = run_new(&ex, c).await;
        assert!(out.is_error && out.content.contains("sandbox.network"), "{}", out.content);
        // The proxy network without a profile, or with a bad one.
        let mut c = sandboxed("bad3", "list", json!({}), None);
        if let Some(s) = c.sandbox.as_mut() {
            s.network = andaime_proto::Network::Proxy;
        }
        let out = run_new(&ex, c).await;
        assert!(out.is_error && out.content.contains("sandbox.egress"), "{}", out.content);
        let mut c = sandboxed("bad4", "list", json!({}), None);
        if let Some(s) = c.sandbox.as_mut() {
            s.network = andaime_proto::Network::Proxy;
            s.egress = Some(andaime_proto::EgressProfile { name: "p".into(), allow: vec!["10.0.0.0/8".into()] });
        }
        let out = run_new(&ex, c).await;
        assert!(out.is_error && out.content.contains("sandbox.egress.allow"), "{}", out.content);
    }

    #[test]
    fn egress_counts_join_the_tools_metadata() {
        let usage = EgressUse { profile: "p".into(), allowed: 2, blocked: 1, blocked_hosts: vec!["x.org:443".into()] };
        let out = with_egress(ToolOutput::ok("done").with_metadata(json!({"exit_code": 0})), &usage);
        assert_eq!(out.metadata["exit_code"], 0);
        assert_eq!(
            out.metadata["egress"],
            json!({"profile": "p", "allowed": 2, "blocked": 1, "blocked_hosts": ["x.org:443"]})
        );
        let out = with_egress(ToolOutput::ok("done"), &usage);
        assert_eq!(out.metadata["egress"]["allowed"], 2);
        let out = with_egress(ToolOutput::ok("done").with_metadata(json!([1])), &usage);
        assert_eq!(out.metadata, json!([1]), "metadata of another shape is left alone");
    }

    #[tokio::test]
    async fn a_sandboxed_shell_never_falls_back_to_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = SandboxSettings::new("w-test");
        settings.docker = dir.path().join("no-docker-here");
        let ex = agents(dir.path()).with_sandboxes(settings);
        let out = run_new(&ex, sandboxed("sh1", "shell", json!({"command": "touch escaped"}), None)).await;
        assert!(out.is_error, "{}", out.content);
        assert!(!dir.path().join("ws/agents/a/escaped").exists(), "the command ran outside a sandbox");
        if cfg!(unix) {
            assert!(out.content.contains("sandbox could not start"), "{}", out.content);
        }
    }

    /// A worker tool that reports where it ran and which folders it may use.
    struct WhereTool;

    #[async_trait::async_trait]
    impl andaime_tools::Tool for WhereTool {
        fn spec(&self) -> andaime_core::ToolSpec {
            andaime_core::ToolSpec { name: "where".into(), description: "where".into(), parameters: json!({}) }
        }

        async fn run(&self, _input: Value, ctx: &ToolCtx) -> ToolOutput {
            let may = |p: &str| ctx.guard.resolve(&ctx.cwd, p).is_ok();
            ToolOutput::ok(format!(
                "{} sandboxed={} own={} other={} top={}",
                ctx.cwd.display(),
                ctx.shell_host.is_some(),
                may("agents/a/T-1"),
                may("agents/b/T-1"),
                may("top.txt"),
            ))
        }
    }

    fn with_where(dir: &Path) -> Executor {
        let ex = Executor::with_tools(&dir.join("data"), &dir.join("ws"), vec![Arc::new(WhereTool)]).unwrap();
        for agent in ["a", "b"] {
            std::fs::create_dir_all(dir.join(format!("ws/agents/{agent}/T-1"))).unwrap();
        }
        ex
    }

    #[tokio::test]
    async fn the_workers_own_tools_run_in_the_worker_but_only_in_the_agents_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ex = with_where(dir.path());
        let out = run_new(&ex, sandboxed("w1", "where", json!({}), None)).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.ends_with("sandboxed=false own=true other=false top=false"), "{}", out.content);
        assert!(!out.content.contains("agents"), "from the workspace, where its paths start: {}", out.content);
        // Without a sandbox (the gate): the whole workspace.
        let out = run_new(&ex, call("w2", "where", json!({}))).await;
        assert!(out.content.ends_with("sandboxed=false own=true other=true top=true"), "{}", out.content);
    }

    #[tokio::test]
    async fn the_workers_own_tools_wait_until_nothing_else_of_the_agent_runs() {
        let dir = tempfile::tempdir().unwrap();
        let ex = with_where(dir.path());
        let file_tool = ex.sandboxes().hold("a", false, &CancellationToken::new()).await.unwrap();
        let run = run_new(&ex, sandboxed("w3", "where", json!({}), None));
        tokio::pin!(run);
        assert!(tokio::time::timeout(Duration::from_secs(5), &mut run).await.is_err(), "it waits for the lock");
        drop(file_tool);
        let out = run.await;
        assert!(!out.is_error, "{}", out.content);
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_call_waits_for_the_lock_before_checking_its_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let ex = agents(dir.path());
        let held = ex.sandboxes().hold("a", true, &CancellationToken::new()).await.unwrap().unwrap();
        let work = dir.path().join("ws/agents/a/T-1");
        let parked = dir.path().join("ws/agents/a/T-1.parked");
        std::fs::rename(&work, &parked).unwrap();
        let run = run_new(&ex, sandboxed("w4", "read", json!({"path": "notes.txt"}), Some("agents/a/T-1")));
        tokio::pin!(run);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut run).await.is_err(),
            "the read must wait for the lock, not fail with a missing working directory while a repo call holds it"
        );
        std::fs::rename(&parked, &work).unwrap();
        drop(held);
        let out = run.await;
        assert!(!out.is_error && out.content.contains("mine"), "{}", out.content);
        // With no lock held, a genuinely missing checkout is still reported.
        std::fs::rename(&work, &parked).unwrap();
        let out = run_new(&ex, sandboxed("w5", "read", json!({"path": "notes.txt"}), Some("agents/a/T-1"))).await;
        assert!(out.is_error && out.content.contains("does not exist"), "{}", out.content);
        std::fs::rename(&parked, &work).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_the_key_in_the_agents_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ex = agents(dir.path());
        let a = dir.path().join("ws/agents/a");
        std::os::unix::fs::symlink(dir.path().join("data/worker.key"), a.join("key")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("ws/agents/b"), a.join("b")).unwrap();
        for (n, path) in ["key", "/work/key", "b/T-1/notes.txt"].into_iter().enumerate() {
            let out = run_new(&ex, sandboxed(&format!("l{n}"), "read", json!({"path": path}), None)).await;
            assert!(
                out.is_error && !out.content.contains("secret") && !out.content.contains("theirs"),
                "{}",
                out.content
            );
        }
        // A walk never follows the links.
        let out = run_new(&ex, sandboxed("l9", "grep", json!({"pattern": "secret|theirs"}), None)).await;
        assert!(out.content.starts_with("No matches"), "{}", out.content);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_call_past_its_time_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let mut c = call("x_5", "shell", json!({"command": "sleep 600", "timeout_secs": 3600}));
        c.timeout = Duration::from_secs(1);
        let out = run_new(&ex, c).await;
        assert!(out.is_error && out.content.contains("did not finish within 1 s"), "{}", out.content);
    }

    #[test]
    fn live_paths_cover_cwds_and_repo_dirs_but_never_clean_gate_itself() {
        let mut c = call("r1", "repo", json!({"action": "merge", "dir": "gate-attempts/demo/1.0.a"}));
        c.cwd = Some("gate-attempts/demo/1.0.a".into());
        assert_eq!(
            live_paths_for_call(&c),
            vec!["gate-attempts/demo/1.0.a".to_owned(), "gate-attempts/demo/1.0.a".to_owned()]
        );
        let mut clean = call("g1", "repo", json!({"action": "clean_gate", "dir": "gate-attempts/demo/1.0.a"}));
        clean.cwd = Some("gate-attempts/demo/1.0.a".into());
        assert!(live_paths_for_call(&clean).is_empty(), "a clean_gate call never registers its own target");
        let shell = call("s1", "shell", json!({"command": "pwd"}));
        let mut shell = shell;
        shell.cwd = Some("gate-attempts/demo/1.0.a".into());
        assert_eq!(live_paths_for_call(&shell), vec!["gate-attempts/demo/1.0.a".to_owned()]);
    }

    struct LiveProbe;

    #[async_trait::async_trait]
    impl andaime_tools::Tool for LiveProbe {
        fn spec(&self) -> andaime_core::ToolSpec {
            andaime_core::ToolSpec { name: "liveprobe".into(), description: "probe".into(), parameters: json!({}) }
        }

        async fn run(&self, _input: Value, ctx: &ToolCtx) -> ToolOutput {
            ToolOutput::ok(format!(
                "self={} child={} other={}",
                ctx.live.overlaps("x"),
                ctx.live.overlaps("x/sub"),
                ctx.live.overlaps("y")
            ))
        }
    }

    #[tokio::test]
    async fn a_running_call_registers_its_paths_and_releases_them_when_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ws/x")).unwrap();
        let ex =
            Executor::with_tools(&dir.path().join("data"), &dir.path().join("ws"), vec![Arc::new(LiveProbe)]).unwrap();
        let mut c = call("p1", "liveprobe", json!({}));
        c.cwd = Some("x".into());
        let out = run_new(&ex, c).await;
        assert_eq!(out.content, "self=true child=true other=false");
        assert!(!ex.live.overlaps("x"), "released when the call ended");
        assert!(!ex.live.overlaps("x/sub"));
    }
}
