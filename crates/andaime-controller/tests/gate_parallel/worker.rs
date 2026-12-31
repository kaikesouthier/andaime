//! Pretend workers: they answer the gate's calls from the repository, and break as they are told.

use crate::bare::Bare;
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{CleanOutcome, ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

// ---- the parallel fake workers --------------------------------------------------------------------

#[derive(Clone)]
pub(super) struct WorkerCfg {
    pub(super) id: String,
    pub(super) capacity: u32,
    pub(super) busy: u32,
    pub(super) cleanup: bool,
    pub(super) pressure: u32,
    pub(super) strained: bool,
    pub(super) leaves: bool,
}

pub(super) fn worker_cfg(id: &str, capacity: u32, cleanup: bool) -> WorkerCfg {
    WorkerCfg { id: id.into(), capacity, busy: 0, cleanup, pressure: 0, strained: false, leaves: false }
}

#[derive(Clone)]
pub(super) struct Hold {
    pub(super) command: String,
    pub(super) worker: Option<String>,
    pub(super) permits: Arc<Semaphore>,
    pub(super) waiting: Arc<AtomicUsize>,
    pub(super) notify: Arc<Notify>,
}

impl Hold {
    async fn wait(&self) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        let _guard = WaitGuard(&self.waiting);
        if let Ok(permit) = self.permits.acquire().await {
            drop(permit);
        }
    }
}

struct WaitGuard<'a>(&'a AtomicUsize);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct CheckGuard<'a>(&'a AtomicUsize);

impl Drop for CheckGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub(super) struct ConflictCfg {
    pub(super) branch: String,
    pub(super) stale_once: bool,
}

#[derive(Clone)]
pub(super) struct ConflictAfterMove {
    pub(super) branch: String,
    pub(super) base_main: String,
}

pub(super) struct ParallelFake {
    pub(super) bare: Bare,
    pub(super) workers: Mutex<Vec<WorkerCfg>>,
    journal: Mutex<HashMap<(String, String), ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    pub(super) failing: Mutex<HashSet<String>>,
    /// A command that fails in every batch whose combined tree has all of these files.
    pub(super) fail_batches_with: Mutex<Option<(Vec<String>, String)>>,
    /// What a failing command prints.
    pub(super) failure: Mutex<String>,
    /// What each part of a check says that runs by itself, if every one fails.
    pub(super) fails_alone: Mutex<Option<String>>,
    /// A command that fails on every main and in every batch without this file.
    pub(super) fail_without: Mutex<Option<(String, String)>>,
    /// A command that fails by chance: only the second run of a check passes it.
    pub(super) by_chance: Mutex<Option<String>>,
    pub(super) fail_task_attempt_from: Mutex<Vec<(String, u32, String)>>,
    pub(super) conflict: Mutex<Option<ConflictCfg>>,
    /// A branch, and the commit it cannot be merged with.
    pub(super) clashes: Mutex<Vec<(String, String)>>,
    pub(super) conflict_after_move: Mutex<Option<ConflictAfterMove>>,
    pub(super) conflict_stale_once: AtomicBool,
    pub(super) hold: Mutex<Option<Hold>>,
    pub(super) batch_hold: Mutex<Option<Hold>>,
    pub(super) repo_hold: Mutex<Option<(String, Hold)>>,
    pub(super) delay_ms: AtomicU64,
    pub(super) move_main_left: AtomicUsize,
    pub(super) move_main_on_batches_left: AtomicUsize,
    pub(super) disk_error: AtomicBool,
    pub(super) panic_once: AtomicBool,
    pub(super) error_on_removed: AtomicBool,
    /// How many exec calls the worker still answers with `WorkerGone` while staying listed.
    pub(super) gone_calls: AtomicUsize,
    pub(super) in_check: AtomicUsize,
    pub(super) max_in_check: AtomicUsize,
    pub(super) cleaned: Mutex<Vec<(String, String)>>,
    pub(super) clean_fail: Mutex<HashSet<String>>,
    /// The workers take no path to clean for a gate checkout.
    pub(super) clean_refused: AtomicBool,
    pub(super) clean_asked: Mutex<Vec<String>>,
    pub(super) abandoned: Mutex<Vec<(String, String)>>,
    /// The workers can check main in a checkout of its own.
    pub(super) own_checkouts: AtomicBool,
    /// With this file in it, or with all of these (`a+b`), the finished product fails at the second step of every
    /// outcome.
    pub(super) breaks_outcomes: Mutex<Option<String>>,
}

impl ParallelFake {
    /// Takes one of the worker-gone calls left to answer, while the worker stays listed.
    #[allow(deprecated, reason = "its new name, `try_update`, needs a newer Rust than this project's")]
    fn take_gone(&self) -> bool {
        self.gone_calls.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
    }
}

/// Whether `call` runs in a checkout of main by itself.
pub(super) fn is_on_main(call: &ExecCall) -> bool {
    call.cwd.as_deref().is_some_and(|c| c.starts_with("gate-baselines/")) && !is_second_run(call)
}

/// Whether `call` runs in the checkout of a check's second run, which has the files it failed on.
pub(super) fn is_second_run(call: &ExecCall) -> bool {
    call.cwd.as_deref().is_some_and(|c| c.ends_with(".again") || c.ends_with(".againb"))
}

/// Takes one of what is `left`; false when there is none.
#[allow(deprecated, reason = "its new name, `try_update`, needs a newer Rust than this project's")]
fn take_one(left: &AtomicUsize) -> bool {
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
}

/// What [`ParallelFake::set_batch_hold`] calls the trial of what works for a customer.
pub(super) const TRIAL: &str = "(the finished product)";

impl ParallelFake {
    pub(super) fn new(bare: Bare, workers: Vec<WorkerCfg>) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(workers),
            journal: Mutex::default(),
            ran: Mutex::default(),
            failing: Mutex::default(),
            fail_batches_with: Mutex::default(),
            failure: Mutex::new("error: failing check".into()),
            fails_alone: Mutex::default(),
            fail_without: Mutex::default(),
            by_chance: Mutex::default(),
            fail_task_attempt_from: Mutex::default(),
            conflict: Mutex::default(),
            clashes: Mutex::default(),
            conflict_after_move: Mutex::default(),
            conflict_stale_once: AtomicBool::new(false),
            hold: Mutex::default(),
            batch_hold: Mutex::default(),
            repo_hold: Mutex::default(),
            delay_ms: AtomicU64::new(0),
            move_main_left: AtomicUsize::new(0),
            move_main_on_batches_left: AtomicUsize::new(0),
            disk_error: AtomicBool::new(false),
            panic_once: AtomicBool::new(false),
            error_on_removed: AtomicBool::new(false),
            gone_calls: AtomicUsize::new(0),
            in_check: AtomicUsize::new(0),
            max_in_check: AtomicUsize::new(0),
            cleaned: Mutex::default(),
            clean_fail: Mutex::default(),
            clean_refused: AtomicBool::new(false),
            clean_asked: Mutex::default(),
            abandoned: Mutex::default(),
            own_checkouts: AtomicBool::new(false),
            breaks_outcomes: Mutex::default(),
        })
    }

    async fn shell(&self, call: &ExecCall) -> ToolOutput {
        let command = call.input["command"].as_str().unwrap_or_default();
        if command == "pwd" {
            let cwd = call.cwd.as_deref().unwrap_or_default();
            return ToolOutput::ok(format!("/work/{cwd}\n"));
        }
        if let Some(said) = self.product(call, command) {
            let hold = self.batch_hold.lock().unwrap().clone().filter(|h| h.command == TRIAL);
            if let Some(hold) = hold {
                hold.wait().await;
            }
            return said;
        }
        assert!(!self.panic_once.swap(false, Ordering::SeqCst), "the fake gate check panicked");
        if self.disk_error.load(Ordering::SeqCst) {
            return ToolOutput::error("Error: No space left on device (os error 28)");
        }
        // A part of a check fails where all of it does.
        let part = command.split_once('\n').filter(|(first, _)| first.starts_with("export CHECK_ONLY="));
        let command = part.map_or(command, |(_, all)| all);
        if let Some(said) = self.fails_alone.lock().unwrap().clone().filter(|_| part.is_some()) {
            return ToolOutput::ok(format!("{said}\n[exit code: 1]")).with_metadata(json!({"exit_code": 1}));
        }
        let again = is_second_run(call);
        let in_batch = call.cwd.as_deref().is_some_and(|c| c.starts_with("gate-batches/"))
            || (again && call.id.starts_with("batch."));
        let on_main = is_on_main(call);
        let attempt_parts: Vec<&str> = call.id.split('.').collect();
        let attempt_hit =
            if !on_main && attempt_parts.first() == Some(&"gate") && attempt_parts.len() > 3 {
                let task = attempt_parts[1];
                let attempt_no = attempt_parts[3].parse::<u32>().unwrap_or(0);
                self.fail_task_attempt_from.lock().unwrap().iter().any(|(want_task, min_attempt, cmd)| {
                    cmd == command && want_task == task && attempt_no >= *min_attempt
                })
            } else {
                false
            };
        if self.failing.lock().unwrap().contains(command)
            || (in_batch && self.fails_in_batch(call, command))
            || self.fails_on_main(call, command)
            || (!again && !on_main && self.by_chance.lock().unwrap().as_deref() == Some(command))
            || attempt_hit
        {
            let failure = self.failure.lock().unwrap().clone();
            return ToolOutput::ok(format!("{failure}\n[exit code: 1]")).with_metadata(json!({"exit_code": 1}));
        }
        let current = self.in_check.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.max_in_check.fetch_max(current, Ordering::SeqCst);
        let _guard = CheckGuard(&self.in_check);
        let hold = self
            .hold
            .lock()
            .unwrap()
            .clone()
            .filter(|h| h.command == command && h.worker.as_deref().is_none_or(|worker| worker == call.worker));
        if let Some(hold) = hold {
            hold.wait().await;
        }
        if in_batch {
            let hold = self.batch_hold.lock().unwrap().clone().filter(|h| h.command == command);
            if let Some(hold) = hold {
                hold.wait().await;
            }
        }
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.move_main_left.load(Ordering::SeqCst) > 0 && take_one(&self.move_main_left) {
            let main = self.bare.rev("refs/heads/main");
            self.bare.commit_on(MAIN, &main, "someone else's merge");
        }
        if in_batch
            && self.move_main_on_batches_left.load(Ordering::SeqCst) > 0
            && take_one(&self.move_main_on_batches_left)
        {
            let main = self.bare.rev("refs/heads/main");
            self.bare.commit_on(MAIN, &main, "someone else's merge");
        }
        if command == "pytest -q" {
            ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
        } else {
            ToolOutput::ok("test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]")
                .with_metadata(json!({"exit_code": 0}))
        }
    }

    /// What building the finished product says, or trying an outcome with two steps on it.
    fn product(&self, call: &ExecCall, command: &str) -> Option<ToolOutput> {
        let mark = command.split_once("echo \"@@")?.1.split(' ').next()?;
        if command.contains(&format!("@@{mark} build")) {
            return Some(ToolOutput::ok(format!("@@{mark} build 0\n")));
        }
        let dir = call.cwd.as_deref()?;
        let ran = self.ran.lock().unwrap();
        let made = |c: &&ExecCall| c.input["action"] == "checkout_commit" && c.input["dir"] == dir;
        let commit = ran.iter().rfind(made)?.input["commit"].as_str()?;
        let breaks = self.breaks_outcomes.lock().unwrap().clone();
        let broken = breaks.is_some_and(|files| files.split('+').all(|f| self.bare.has_file(commit, f)));
        let second = if broken { "wrong /api/signup answered 400" } else { "ok" };
        Some(ToolOutput::ok(format!("@@{mark} steps 0\nSTEP 1 ok\nSTEP 2 {second}\n@@{mark} err\n@@{mark} end\n")))
    }

    async fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap_or_default().to_owned();
                let into = call.input["into"].as_str().unwrap_or(MAIN).to_owned();
                let repo_hold = self.repo_hold.lock().unwrap().clone();
                if let Some((want, hold)) = repo_hold
                    && want == branch
                {
                    hold.wait().await;
                }
                if let Some(cfg) = self.conflict_after_move.lock().unwrap().clone()
                    && cfg.branch == branch
                {
                    let main = self.bare.rev("refs/heads/main");
                    if into != MAIN || main != cfg.base_main {
                        return ToolOutput::ok(
                            json!({"merged": false, "base": main, "conflicts": ["app.py"]}).to_string(),
                        );
                    }
                }
                if let Some(conflict) = self.conflict.lock().unwrap().clone()
                    && conflict.branch == branch
                {
                    if conflict.stale_once && self.conflict_stale_once.swap(false, Ordering::SeqCst) {
                        let old = self.bare.rev("refs/heads/main");
                        self.bare.commit_on(MAIN, &old, "someone else's merge");
                        return ToolOutput::ok(
                            json!({"merged": false, "base": old, "conflicts": ["app.py"]}).to_string(),
                        );
                    }
                    let base = self.bare.rev(&format!("refs/heads/{into}"));
                    return ToolOutput::ok(json!({"merged": false, "base": base, "conflicts": ["app.py"]}).to_string());
                }
                let clashes = self.clashes.lock().unwrap().clone();
                if clashes.iter().any(|(who, with)| *who == branch && self.bare.contains(with, &into)) {
                    let base = self.bare.rev(&format!("refs/heads/{into}"));
                    return ToolOutput::ok(json!({"merged": false, "base": base, "conflicts": ["app.py"]}).to_string());
                }
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge_into(&branch, &into, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["a.txt"], "stat": " a.txt | 1 +", "patch": "+work", "truncated": false}).to_string(),
            ),
            ("repo", "checkout_commit" | "verify_checkout") => {
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                ToolOutput::ok(json!({"head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("shell", _) => self.shell(call).await,
            ("read", _) => ToolOutput::ok("print('a')"),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for ParallelFake {
    fn workers(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.workers.lock().unwrap().iter().map(|w| w.id.clone()).collect();
        ids.sort();
        ids
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let cfg = self.cfg(worker)?;
        Some(GateWorker {
            id: cfg.id.clone(),
            boot_id: format!("boot-{}", cfg.id),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            cpus: 4,
            memory_mb: 4096,
            slots: cfg.capacity,
            running: cfg.busy,
            labels: Vec::new(),
            checkout_commit: self.own_checkouts.load(Ordering::SeqCst),
            verify_checkout: self.own_checkouts.load(Ordering::SeqCst),
            gate_cleanup: cfg.cleanup,
            look: false,
            pressure: cfg.pressure,
            strained: cfg.strained,
            leaves: cfg.leaves,
            ..GateWorker::default()
        })
    }

    async fn clean_dir(
        &self,
        worker: &str,
        dir: &str,
        _min_age_secs: u32,
        _cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        let supported = self.cfg(worker).is_some_and(|w| w.cleanup);
        if !supported {
            return Ok(CleanOutcome::Unsupported);
        }
        self.clean_asked.lock().unwrap().push(dir.to_owned());
        if self.clean_refused.load(Ordering::SeqCst) {
            return Ok(CleanOutcome::Refused(format!("{dir} is not a gate checkout path Andaime cleans")));
        }
        if self.clean_fail.lock().unwrap().contains(worker) {
            return Err(GateError::Worker(format!("clean_dir on {worker} keeps failing")));
        }
        self.cleaned.lock().unwrap().push((worker.to_owned(), dir.to_owned()));
        Ok(CleanOutcome::Cleaned)
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, _reason: &str) -> Result<usize, GateError> {
        self.abandoned.lock().unwrap().push((worker.to_owned(), prefix.to_owned()));
        let mut journal = self.journal.lock().unwrap();
        let before = journal.len();
        journal.retain(|(w, id), _| !(w == worker && id.starts_with(prefix)));
        Ok(before - journal.len())
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if self.take_gone() {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        if !self.workers.lock().unwrap().iter().any(|w| w.id == call.worker) {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        // As the store does: an id names one call for good.
        if self.ran.lock().unwrap().iter().any(|c| c.id == call.id && (&c.input, &c.cwd) != (&call.input, &call.cwd)) {
            return Err(GateError::Worker("an exec id cannot name another worker or payload".into()));
        }
        let key = (call.worker.clone(), call.id.clone());
        if let Some(out) = self.journal.lock().unwrap().get(&key) {
            return Ok(out.clone());
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run_call(&call).await;
        if self.error_on_removed.load(Ordering::SeqCst)
            && !self.workers.lock().unwrap().iter().any(|w| w.id == call.worker)
        {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        self.journal.lock().unwrap().insert(key, out.clone());
        Ok(out)
    }
}
