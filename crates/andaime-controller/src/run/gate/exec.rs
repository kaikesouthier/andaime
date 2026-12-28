//! Running the gate's tool calls on the workers: [`GateExec`], its hub implementation, and the
//! gate's own call plumbing.

use super::Gate;
use crate::git::GitError;
use crate::hub::{Hub, HubError, HubEvent, LiveWorker, clears_tasks};
use crate::run::{RunCtx, RunSettings, reads, repo};
use crate::sandbox::{SandboxPlan, sandboxes};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_store::{NewExec, StoreError};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// A sent exec gets this long past its timeout before the gate gives up on it.
const EXEC_GRACE: Duration = Duration::from_secs(120);
/// How often is looked whether a worker that went silent is back.
const AWAY_LOOK: Duration = Duration::from_secs(1);

/// What went wrong running the gate: never the task's fault.
#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("no gate worker is online")]
    NoWorker,
    #[error("{0}")]
    WorkerGone(String),
    #[error("the audit cannot run now: {0}")]
    NoAudit(String),
    #[error("the worker did not answer within {0} s")]
    NoAnswer(u64),
    #[error("the worker failed: {0}")]
    Worker(String),
    #[error(transparent)]
    Hub(#[from] HubError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("the run is paused")]
    Paused,
    #[error("the controller is stopping")]
    Stopped,
}

/// One tool call on a worker.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecCall {
    pub worker: String,
    /// Stable: the same id asks for the same call, which runs at most once.
    pub id: String,
    pub tool: String,
    pub input: Value,
    /// Relative to the worker's workspace.
    pub cwd: Option<String>,
    pub timeout: Duration,
}

/// What the gate knows about a worker: its capabilities, current load and the two guarded repo
/// actions it understands. `Default` (and [`GateExec::worker_info`] returning `None`) is a
/// legacy fake or an older worker: no env-tagged exec ids, no verify step, no audit checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GateWorker {
    pub id: String,
    pub boot_id: String,
    pub os: String,
    pub arch: String,
    pub shell_env_digest: String,
    /// The image its sandboxes are made of.
    pub image: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub slots: u32,
    pub running: u32,
    pub labels: Vec<String>,
    pub checkout_commit: bool,
    pub verify_checkout: bool,
    pub gate_cleanup: bool,
    /// It gives back the room of finished tasks ([`crate::run::tidy`]).
    pub task_cleanup: bool,
    /// It can show a page being built (`look`).
    pub look: bool,
    /// What there is to run, in percent of what its processors can.
    pub pressure: u32,
    /// So much waits for its processors that what runs there runs out of time ([`strained`]), or its
    /// memory is nearly full ([`crowded`]).
    pub strained: bool,
    /// Its disk is nearly full.
    pub short_of_disk: bool,
    /// An update is about to take it out of service: it ends what it has and gets nothing new.
    pub leaves: bool,
}

/// What a worker with `cpus` processors has to run, in percent of what it can. 0: nobody knows.
fn pressure(load_avg: f32, cpus: u32) -> u32 {
    let percent = f64::from(load_avg.max(0.0)) * 100.0 / f64::from(cpus.max(1));
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "it is no less than 0 and cut off")]
    if cpus == 0 { 0 } else { percent.ceil().min(1e6) as u32 }
}

/// Whether a worker has more than twice as much to run as it can. A check there takes a multiple of its
/// time, and fails for that alone.
fn strained(load_avg: f32, cpus: u32) -> bool {
    pressure(load_avg, cpus) > 200
}

#[cfg(test)]
mod strain_tests {
    use super::{crowded, pressure, strained};

    #[test]
    fn a_worker_is_strained_from_twice_its_processors() {
        assert!(strained(78.7, 16) && strained(32.1, 16));
        assert!(!strained(32.0, 16) && !strained(17.8, 16) && !strained(0.0, 4));
        assert!(!strained(9.0, 0), "its processors are not known");
        assert_eq!([(24.0, 16), (0.0, 4), (f32::NAN, 4)].map(|(load, cpus)| pressure(load, cpus)), [150, 0, 0]);
        // Seen live: a worker with 27.9 of its 28 GB in use answered nobody any more.
        assert!(crowded(27_879, 28_068) && crowded(21_100, 28_068));
        assert!(!crowded(20_900, 28_068) && !crowded(500, 0), "room enough, or not known");
    }
}

/// Whether of `total` MB hardly any is left: what starts there next may be stopped for want of it.
fn crowded(used: u64, total: u64) -> bool {
    const TOO_MUCH: u64 = 75;
    total > 0 && used.saturating_mul(100) > TOO_MUCH.saturating_mul(total)
}

/// The capacity of one worker for gate admission: slots (else CPUs, else 1) and running calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerCapacity {
    pub capacity: u32,
    pub running: u32,
}

/// The answer of a guarded directory cleanup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanOutcome {
    Cleaned,
    Missing,
    /// The worker does not know the cleanup at all.
    Unsupported,
    /// The worker never removes this path, and says why: asking again gets the same answer.
    Refused(String),
}

/// The workers, as the gate needs them. Over the hub in the controller; faked in tests.
#[async_trait]
pub trait GateExec: Send + Sync {
    /// Workers that can host the gate now: connected, not draining, with the repo tool.
    fn workers(&self) -> Vec<String>;
    /// Workers that finished tasks can be cleared away from: also those that drain.
    fn tidied(&self) -> Vec<String> {
        self.workers()
    }
    /// Whether `worker` only went silent a moment ago: what it runs for the gate goes on, and is
    /// waited for. Nothing new goes there.
    fn away(&self, _worker: &str) -> bool {
        false
    }
    /// Whether `worker` can host the gate, once it is back if it is only [`GateExec::away`].
    async fn hosts_yet(&self, worker: &str) -> bool {
        loop {
            if self.workers().iter().any(|w| w == worker) {
                return true;
            }
            if !self.away(worker) {
                return false;
            }
            tokio::time::sleep(AWAY_LOOK).await;
        }
    }
    /// What was asked for under the id of `call` before, of the same worker in the same folder.
    async fn asked_before(&self, _call: &ExecCall) -> Option<serde_json::Value> {
        None
    }
    /// What the worker reported, if it is connected. Default: not known (legacy fakes).
    fn worker_info(&self, _worker: &str) -> Option<GateWorker> {
        None
    }
    /// Reported capacity and running calls now; `None` means unlimited (legacy fakes).
    fn worker_capacity(&self, worker: &str) -> Option<WorkerCapacity> {
        self.worker_info(worker).map(|w| WorkerCapacity {
            capacity: if w.slots > 0 {
                w.slots
            } else if w.cpus > 0 {
                w.cpus
            } else {
                1
            },
            running: w.running,
        })
    }
    /// Whether something that takes long may start on `worker` now.
    fn stays(&self, worker: &str) -> bool {
        !self.worker_info(worker).is_some_and(|w| w.leaves)
    }
    /// Something that takes many calls runs on `worker` until what this returns is dropped.
    fn keep(&self, _worker: &str) -> Option<Arc<()>> {
        None
    }
    /// Worker connect/drain/disconnect events, when the worker set can change.
    fn changes(&self) -> Option<broadcast::Receiver<HubEvent>> {
        None
    }
    /// Whether the worker understands the guarded gate cleanup action.
    fn supports_cleanup(&self, worker: &str) -> bool {
        self.worker_info(worker).is_some_and(|w| w.gate_cleanup)
    }
    /// Runs one guarded `clean_gate` action on `worker`; `cancel` stops waiting when the
    /// controller shuts down.
    async fn clean_dir(
        &self,
        _worker: &str,
        _dir: &str,
        _min_age_secs: u32,
        _cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        Ok(CleanOutcome::Unsupported)
    }
    /// Abandons every open `requested_by = 'gate'` exec on `worker` whose id starts with `prefix`.
    async fn abandon_prefix(&self, _worker: &str, _prefix: &str, _reason: &str) -> Result<usize, GateError> {
        Ok(0)
    }
    /// Whether calls in the gate checkout `dir` run in a sandbox of its own on `worker`: `pwd`
    /// then answers [`crate::sandbox::WORKDIR`]. By default they run as the worker.
    fn sandboxed(&self, _worker: &str, _dir: &str) -> bool {
        false
    }
    /// Runs one call and waits for its output.
    ///
    /// # Errors
    /// The call could not be made, the worker did not answer in time, or `cancel` fired.
    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError>;
    /// Gives up an exec whose result nobody waits for any more (fail-fast cancellation later).
    async fn cancel_exec(&self, _exec_id: &str) {}
}

/// Whether `worker` can go on with what it has of the gate of `ctx`'s run, once it is back if it only
/// went silent a moment ago.
///
/// # Errors
/// The controller stops.
pub(super) async fn goes_on(ctx: &RunCtx, exec: &Arc<dyn GateExec>, worker: &str) -> Result<bool, GateError> {
    if ctx.settings.exclude_workers.iter().any(|w| w == worker) {
        return Ok(false);
    }
    tokio::select! {
        biased;
        hosts = exec.hosts_yet(worker) => Ok(hosts),
        () = ctx.shutdown.cancelled() => Err(GateError::Stopped),
    }
}

/// [`GateExec`] over the worker hub.
///
/// With sandboxes on, everything the gate runs in a checkout (checks, done-tests, the audit's
/// reads) runs in that checkout's sandbox, on every worker that can do so: there it finds the
/// tools the repository declares, and the code under test finds nothing of the worker's. Older
/// workers run it as before.
pub struct HubExec {
    hub: Arc<Hub>,
    sandbox: Option<SandboxPlan>,
    /// The run whose gate it is, and what holds for its calls.
    run: Option<(i64, Arc<RunSettings>)>,
}

impl HubExec {
    /// The gate's calls, all as the worker.
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub, sandbox: None, run: None }
    }

    /// The gate's calls of `ctx`'s run, in sandboxes if the run has them.
    #[must_use]
    pub fn of_run(ctx: &RunCtx) -> Self {
        Self {
            hub: Arc::clone(&ctx.hub),
            sandbox: ctx.settings.sandbox.clone(),
            run: Some((ctx.run_id, Arc::clone(&ctx.settings))),
        }
    }

    #[cfg(test)]
    pub(super) fn sandboxing(hub: Arc<Hub>, plan: SandboxPlan) -> Self {
        Self { hub, sandbox: Some(plan), run: None }
    }

    /// Whether `w` can host the gate now: connected, not draining, with the repo tool, and, when
    /// it is to run the checks in sandboxes, with sandboxes that work.
    fn hosts(&self, w: &LiveWorker) -> bool {
        let caps = &w.capabilities;
        !w.draining
            && caps.tools.iter().any(|t| t == "repo")
            && (self.sandbox.is_none() || !caps.sandbox.gate || caps.sandbox.ready)
    }

    /// Whether `worker` can still take the gate's work now.
    fn can_host(&self, worker: &str) -> bool {
        self.hub.live_workers().iter().any(|w| w.id == worker && self.hosts(w))
    }

    /// Whether finished tasks can be cleared away from `w` now.
    fn tidies(&self, w: &LiveWorker) -> bool {
        self.hosts(w) || (w.draining && w.capabilities.task_cleanup_draining && !self.hub.cached_quarantined(&w.id))
    }

    /// The sandbox a call of `tool` in `cwd` carries. The repo tool works on the checkout from
    /// outside, so it has none.
    fn sandbox_of(&self, worker: &str, tool: &str, cwd: Option<&str>) -> Result<Option<Sandbox>, GateError> {
        let (Some(plan), Some(dir)) = (&self.sandbox, cwd) else { return Ok(None) };
        let live = self.hub.live_workers();
        let capable = || sandboxes(live.iter().find(|w| w.id == worker).map(|w| &w.capabilities));
        if tool == "repo" || !capable() {
            return Ok(None);
        }
        plan.gate_sandbox(dir).map_err(|e| GateError::Worker(format!("the checkout {dir} gets no sandbox: {e}")))
    }

    /// Gives up an exec of a worker that can no longer host the gate, so its round can move to
    /// another worker at once instead of waiting for the drain or the timeout.
    async fn leave(&self, exec_id: &str, worker: &str) -> Result<ToolOutput, GateError> {
        let why = format!("the gate worker {worker} cannot host the gate now");
        self.hub.abandon_exec(exec_id, &why).await?;
        Err(GateError::WorkerGone(why))
    }
}

/// What an error answer to `clean_gate` settles for good: the worker does not know the action, or
/// it never cleans that path. `None` for a fault that may be gone the next time.
pub(super) fn final_clean_answer(answer: &str) -> Option<CleanOutcome> {
    let lower = answer.to_ascii_lowercase();
    if lower.contains("unknown variant `clean_gate`") || lower.contains("bad repo input") {
        return Some(CleanOutcome::Unsupported);
    }
    let refused = lower.contains("is not a gate checkout path") || lower.contains("must be a relative folder");
    refused.then(|| CleanOutcome::Refused(repo::first_line(answer)))
}

#[async_trait]
impl GateExec for HubExec {
    fn workers(&self) -> Vec<String> {
        self.hub.live_workers().iter().filter(|w| self.hosts(w)).map(|w| w.id.clone()).collect()
    }

    fn tidied(&self) -> Vec<String> {
        self.hub.live_workers().iter().filter(|w| self.tidies(w)).map(|w| w.id.clone()).collect()
    }

    fn keep(&self, worker: &str) -> Option<Arc<()>> {
        Some(self.hub.keep(worker))
    }

    fn away(&self, worker: &str) -> bool {
        self.hub.away(worker)
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let w = self.hub.live_workers().into_iter().find(|w| w.id == worker)?;
        Some(GateWorker {
            leaves: self.hub.leaves(worker),
            id: w.id,
            boot_id: w.capabilities.boot_id,
            os: w.capabilities.os,
            arch: w.capabilities.arch,
            shell_env_digest: w.capabilities.shell_env_digest,
            image: w.capabilities.sandbox.image,
            cpus: w.capabilities.cpus,
            memory_mb: w.capabilities.memory_mb,
            slots: w.capabilities.slots,
            running: w.load.running,
            labels: w.capabilities.labels,
            checkout_commit: w.capabilities.checkout_commit,
            verify_checkout: w.capabilities.verify_checkout,
            gate_cleanup: w.capabilities.gate_cleanup,
            task_cleanup: w.capabilities.task_cleanup,
            look: self.sandbox.is_some()
                && w.capabilities.sandbox.ready
                && w.capabilities.tools.iter().any(|t| t == "look"),
            pressure: pressure(w.load.load_avg_1m, w.capabilities.cpus),
            strained: strained(w.load.load_avg_1m, w.capabilities.cpus)
                || crowded(w.load.memory_used_mb, w.capabilities.memory_mb),
            short_of_disk: w.load.short_of_disk(),
        })
    }

    fn changes(&self) -> Option<broadcast::Receiver<HubEvent>> {
        Some(self.hub.subscribe())
    }

    fn supports_cleanup(&self, worker: &str) -> bool {
        self.hub.live_workers().iter().any(|w| w.id == worker && w.capabilities.gate_cleanup)
    }

    async fn clean_dir(
        &self,
        worker: &str,
        dir: &str,
        min_age_secs: u32,
        cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        match self.worker_info(worker) {
            Some(info) if info.gate_cleanup => {}
            Some(_) => return Ok(CleanOutcome::Unsupported),
            None => {
                return Err(GateError::WorkerGone(format!("the gate worker {worker} cannot host the gate now")));
            }
        }
        let call = ExecCall {
            worker: worker.to_owned(),
            id: format!("gate.clean.{}", repo::new_ulid()),
            tool: "repo".into(),
            input: repo::clean_gate_input(dir, min_age_secs),
            cwd: None,
            // A busy disk takes minutes for a folder full of packages.
            timeout: Duration::from_secs(300),
        };
        let out = self.exec(call, cancel).await?;
        if out.is_error {
            return final_clean_answer(&out.content)
                .ok_or_else(|| GateError::Worker(format!("repo clean_gate: {}", repo::first_line(&out.content))));
        }
        let answer = repo::repo_answer("clean_gate", &out).map_err(GateError::Worker)?;
        let existed = answer.get("existed").and_then(Value::as_bool).unwrap_or(false);
        let cleaned = answer.get("cleaned").and_then(Value::as_bool).unwrap_or(false);
        if cleaned {
            Ok(CleanOutcome::Cleaned)
        } else if !existed {
            Ok(CleanOutcome::Missing)
        } else {
            Err(GateError::Worker(format!("repo clean_gate answered {answer}")))
        }
    }

    fn sandboxed(&self, worker: &str, dir: &str) -> bool {
        matches!(self.sandbox_of(worker, "shell", Some(dir)), Ok(Some(_)))
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, reason: &str) -> Result<usize, GateError> {
        let rows = self.hub.open_gate_execs(worker, prefix).await?;
        let mut count = 0;
        for row in rows {
            self.hub.abandon_exec(&row.id, reason).await?;
            count += 1;
        }
        Ok(count)
    }

    async fn asked_before(&self, call: &ExecCall) -> Option<serde_json::Value> {
        self.hub.asked_before(&call.id, (&call.worker, &call.tool, call.cwd.as_deref())).await
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        // A stopping controller asks for nothing more (and creates no open exec row).
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(why) = self.run.as_ref().and_then(|(_, own)| reads::held_back(own, &call.tool, &call.input)) {
            return Ok(ToolOutput::error(why));
        }
        // Subscribed before the call goes out, so a drain or a disconnect in between is heard.
        let mut hubs = self.hub.subscribe();
        let worker = call.worker.clone();
        let expected = (call.tool.clone(), call.input.clone(), call.cwd.clone());
        let tidying = clears_tasks(&call.tool, &call.input);
        let can_host = |worker: &str| {
            if tidying { self.tidied().iter().any(|w| w == worker) } else { self.can_host(worker) }
        };
        // What it can do, a sandbox for one, is known again once it is back.
        if self.away(&worker) {
            tokio::select! {
                () = cancel.cancelled() => return Err(GateError::Stopped),
                _ = self.hosts_yet(&worker) => {}
            }
        }
        let sandbox = self.sandbox_of(&worker, &call.tool, call.cwd.as_deref())?;
        let new = NewExec {
            id: Some(call.id),
            worker_id: worker.clone(),
            tool: call.tool,
            input: call.input,
            cwd: call.cwd,
            timeout_secs: u32::try_from(call.timeout.as_secs()).unwrap_or(u32::MAX),
            requested_by: "gate".into(),
        };
        let row = self.hub.exec_of(self.run.as_ref().map(|(id, _)| *id), new, sandbox).await?;
        // Defence in depth for an edited or corrupt store row: the id must name this exact call
        // on this worker, never another worker's or another payload's result.
        if row.worker_id != worker || row.tool != expected.0 || row.input != expected.1 || row.cwd != expected.2 {
            return Err(GateError::Worker(format!(
                "the exec id {} is already bound to another worker or payload",
                row.id
            )));
        }
        let missing = || ToolOutput::error("Error: the exec finished without an output.");
        if !row.is_open() {
            let out = row.output.unwrap_or_else(missing);
            if out.is_error && !can_host(&worker) {
                return Err(GateError::WorkerGone(format!("the gate worker {worker} cannot host the gate now")));
            }
            return Ok(out);
        }
        if !can_host(&worker) {
            return self.leave(&row.id, &worker).await;
        }
        let wait = call.timeout.saturating_add(EXEC_GRACE);
        let waiting = self.hub.wait_exec(&row.id, wait);
        tokio::pin!(waiting);
        let mut events_open = true;
        let mut away = false;
        loop {
            tokio::select! {
                biased;
                // Left open: after the restart the same id is asked for again.
                () = cancel.cancelled() => return Err(GateError::Stopped),
                done = &mut waiting => {
                    if let Some(done) = done? {
                        let out = done.output.unwrap_or_else(missing);
                        // A failed call whose worker can no longer host the gate is the worker
                        // going away, not the task or the command: classify it as WorkerGone. A
                        // successful result stands even if the worker drains just after.
                        if out.is_error && !can_host(&worker) {
                            return Err(GateError::WorkerGone(format!(
                                "the gate worker {worker} cannot host the gate now"
                            )));
                        }
                        return Ok(out);
                    }
                    break;
                }
                ev = hubs.recv(), if events_open => {
                    let watch = match ev {
                        Ok(HubEvent::Workers) | Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Ok(_) => false,
                        Err(broadcast::error::RecvError::Closed) => {
                            events_open = false;
                            true
                        }
                    };
                    if watch && !can_host(&worker) {
                        away = self.away(&worker);
                        if !away {
                            return self.leave(&row.id, &worker).await;
                        }
                    }
                }
                // Nothing is said when it does not come back.
                () = tokio::time::sleep(AWAY_LOOK), if away => {
                    away = !can_host(&worker);
                    if away && !self.away(&worker) {
                        return self.leave(&row.id, &worker).await;
                    }
                }
            }
        }
        // The round is given up, so the call must not run on in (or later reach) the gate
        // checkout while the next round uses it.
        let why = format!("the merge gate gave up on it after {} s", wait.as_secs());
        self.hub.abandon_exec(&row.id, &why).await?;
        Err(GateError::NoAnswer(wait.as_secs()))
    }

    async fn cancel_exec(&self, exec_id: &str) {
        match self.hub.cancel_exec(exec_id).await {
            Ok(_) => {}
            Err(e) => tracing::warn!(exec = %exec_id, error = %e, "could not cancel a gate exec"),
        }
    }
}

impl Gate {
    /// Runs a call; stops when the controller does.
    pub(super) async fn run(&self, call: ExecCall) -> Result<ToolOutput, GateError> {
        self.exec.exec(call, &self.ctx.shutdown).await
    }

    /// Runs a repo action and reads its JSON answer. A repo error is the worker's failure.
    pub(super) async fn repo(&self, call: ExecCall) -> Result<Value, GateError> {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or("repo").to_owned();
        let out = self.run(call).await?;
        repo::repo_answer(&action, &out).map_err(GateError::Worker)
    }
}
