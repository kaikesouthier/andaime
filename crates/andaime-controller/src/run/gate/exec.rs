//! Running the gate's tool calls on the workers: [`GateExec`], its hub implementation, and the
//! gate's own call plumbing.

mod hub;

pub use hub::HubExec;

use super::Gate;
use crate::git::GitError;
use crate::hub::{HubError, HubEvent};
use crate::run::{RunCtx, repo};
use andaime_core::ToolOutput;
use andaime_store::StoreError;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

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

impl ExecCall {
    /// `command` in the checkout `dir` of `worker`, for at most `secs`.
    pub(in crate::run) fn shell(worker: &str, id: String, dir: &str, command: &str, secs: u32) -> Self {
        let (input, timeout) = repo::shell_input(command, secs);
        Self { worker: worker.to_owned(), id, tool: "shell".into(), input, cwd: Some(dir.to_owned()), timeout }
    }

    /// What `input` asks `worker` to do with its repositories.
    pub(in crate::run) fn repo(worker: &str, id: String, input: Value) -> Self {
        Self { worker: worker.to_owned(), id, tool: "repo".into(), input, cwd: None, timeout: repo::REPO_TIMEOUT }
    }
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

impl GateWorker {
    /// Whether it can make another checkout beside the one it works in, and prove what that holds.
    pub(in crate::run) fn makes_checkouts(&self) -> bool {
        self.checkout_commit && self.verify_checkout
    }
}

/// What a worker with `cpus` processors has to run, in percent of what it can. 0: nobody knows.
fn pressure(load_avg: f32, cpus: u32) -> u32 {
    let percent = f64::from(load_avg.max(0.0)) * 100.0 / f64::from(cpus.max(1));
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "it is no less than 0 and cut off")]
    if cpus == 0 { 0 } else { percent.ceil().min(1e6) as u32 }
}

/// Whether a worker has more than twice as much to run as it can. A check there takes a multiple of its
/// time, and fails for that alone.
pub(crate) fn strained(load_avg: f32, cpus: u32) -> bool {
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
pub(crate) fn crowded(used: u64, total: u64) -> bool {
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
    /// Workers that can host the gate now: connected, not draining, with room on the disk, with the repo tool
    /// (and gate sandboxes when the run has a sandbox plan).
    fn workers(&self) -> Vec<String>;
    /// Workers that finished tasks can be cleared away from: also those that drain or are quarantined.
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
    /// Runs one call in the checkout's sealed sandbox: without a network, services or anything else of the
    /// machine's. Whoever does not say how refuses: such a call never runs in any other way.
    ///
    /// # Errors
    /// As [`GateExec::exec`], and where the call cannot be sealed.
    async fn exec_sealed(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        Err(GateError::Worker(format!("`{}` cannot be sealed here, so it was not run", call.tool)))
    }
    /// Whether [`GateExec::exec_sealed`] can run a call in the checkout `dir` on `worker` now.
    fn seals(&self, _worker: &str, _dir: &str) -> bool {
        false
    }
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
