//! W4 Phase 1: parallel gate attempts, scheduler, committer, pause/landing lock, kill switch,
//! cleanup and recovery.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::assign;
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{
    BatchLandOutcome, CleanOutcome, ExecCall, Gate, GateCommitter, GateControl, GateError, GateExec, GateMetrics,
    GateScheduler, GateWorker, LandOutcome, land_if_main_at, run_gate_with, set_paused_locked,
};
use andaime_controller::run::repo;
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{
    AgentRow, AgentState, AttemptCarry, AttemptEnd, AttemptState, AttemptTimings, BatchLeftOut, BatchState,
    BatchTimings, EnrollOutcome, Enrollment, GateAttemptRow, GateBatchEntryRow, GateBatchRow, GateCheck, GateProgress,
    GateState, MainTest, NewAgent, NewExec, NewGateBatchEntry, NewProofRun, NewTask, NewToken, OutcomeData,
    OutcomeStep, ProofResult, Store, TaskData, TaskState, TestCounts,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Barrier, Notify, Semaphore, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

// ---- git on the controller's bare repository ------------------------------------------------------

fn git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[derive(Clone)]
struct Bare {
    path: PathBuf,
    home: PathBuf,
}

impl Bare {
    fn git(&self, args: &[&str]) -> String {
        git(&self.path, &self.home, args)
    }

    fn rev(&self, r: &str) -> String {
        self.git(&["rev-parse", r])
    }

    fn git_with_input(&self, args: &[&str], input: &str) -> String {
        use std::io::Write as _;
        let mut child = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", message]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// A new commit on top of `parent` with `file` set to `text`, put on `branch`.
    fn commit_file(&self, branch: &str, parent: &str, file: &str, text: &str) -> String {
        let blob = self.git_with_input(&["hash-object", "-w", "--stdin"], text);
        let listing = self.git(&["ls-tree", parent]);
        let mut entries: Vec<String> =
            listing.lines().filter(|l| !l.ends_with(&format!("\t{file}"))).map(str::to_owned).collect();
        entries.push(format!("100644 blob {blob}\t{file}"));
        let tree = self.git_with_input(&["mktree"], &format!("{}\n", entries.join("\n")));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", &format!("{branch}: {file}")]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// What the worker's merge does for disjoint files: `branch` merged into `into` (main or a
    /// previous batch step branch), pushed as `gate_branch`. Main merged into itself changes
    /// nothing: the clean tree of main.
    fn merge_into(&self, branch: &str, into: &str, gate_branch: &str) -> (String, String) {
        let main = if into == MAIN { self.rev("refs/heads/main") } else { self.rev(&format!("refs/heads/{into}")) };
        if branch == MAIN {
            self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &main]);
            return (main.clone(), main);
        }
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.git(&["merge-tree", "--write-tree", &main, &task]);
        let tree = tree.lines().next().unwrap().to_owned();
        let c = self.git(&["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }

    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        self.merge_into(branch, MAIN, gate_branch)
    }

    fn has_file(&self, commit: &str, file: &str) -> bool {
        self.git(&["ls-tree", "--name-only", commit]).lines().any(|name| name == file)
    }

    fn contains(&self, ancestor: &str, commit: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .status()
            .unwrap()
            .success()
    }
}

// ---- the parallel fake workers --------------------------------------------------------------------

#[derive(Clone)]
struct WorkerCfg {
    id: String,
    capacity: u32,
    busy: u32,
    cleanup: bool,
    pressure: u32,
    strained: bool,
    leaves: bool,
}

fn worker_cfg(id: &str, capacity: u32, cleanup: bool) -> WorkerCfg {
    WorkerCfg { id: id.into(), capacity, busy: 0, cleanup, pressure: 0, strained: false, leaves: false }
}

#[derive(Clone)]
struct Hold {
    command: String,
    worker: Option<String>,
    permits: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
    notify: Arc<Notify>,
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
struct ConflictCfg {
    branch: String,
    stale_once: bool,
}

#[derive(Clone)]
struct ConflictAfterMove {
    branch: String,
    base_main: String,
}

struct ParallelFake {
    bare: Bare,
    workers: Mutex<Vec<WorkerCfg>>,
    journal: Mutex<HashMap<(String, String), ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    failing: Mutex<HashSet<String>>,
    /// A command that fails in every batch whose combined tree has all of these files.
    fail_batches_with: Mutex<Option<(Vec<String>, String)>>,
    /// What a failing command prints.
    failure: Mutex<String>,
    /// What each part of a check says that runs by itself, if every one fails.
    fails_alone: Mutex<Option<String>>,
    /// A command that fails on every main and in every batch without this file.
    fail_without: Mutex<Option<(String, String)>>,
    /// A command that fails by chance: only the second run of a check passes it.
    by_chance: Mutex<Option<String>>,
    fail_task_attempt_from: Mutex<Vec<(String, u32, String)>>,
    conflict: Mutex<Option<ConflictCfg>>,
    /// A branch, and the commit it cannot be merged with.
    clashes: Mutex<Vec<(String, String)>>,
    conflict_after_move: Mutex<Option<ConflictAfterMove>>,
    conflict_stale_once: AtomicBool,
    hold: Mutex<Option<Hold>>,
    batch_hold: Mutex<Option<Hold>>,
    repo_hold: Mutex<Option<(String, Hold)>>,
    delay_ms: AtomicU64,
    move_main_left: AtomicUsize,
    move_main_on_batches_left: AtomicUsize,
    disk_error: AtomicBool,
    panic_once: AtomicBool,
    error_on_removed: AtomicBool,
    in_check: AtomicUsize,
    max_in_check: AtomicUsize,
    cleaned: Mutex<Vec<(String, String)>>,
    clean_fail: Mutex<HashSet<String>>,
    /// The workers take no path to clean for a gate checkout.
    clean_refused: AtomicBool,
    clean_asked: Mutex<Vec<String>>,
    abandoned: Mutex<Vec<(String, String)>>,
    /// The workers can check main in a checkout of its own.
    own_checkouts: AtomicBool,
    /// With this file in it, or with all of these (`a+b`), the finished product fails at the second step of every
    /// outcome.
    breaks_outcomes: Mutex<Option<String>>,
}

/// Takes one of what is `left`; false when there is none.
#[allow(deprecated, reason = "its new name, `try_update`, needs a newer Rust than this project's")]
/// Whether `call` runs in a checkout of main by itself.
fn is_on_main(call: &ExecCall) -> bool {
    call.cwd.as_deref().is_some_and(|c| c.starts_with("gate-baselines/")) && !is_second_run(call)
}

/// Whether `call` runs in the checkout of a check's second run, which has the files it failed on.
fn is_second_run(call: &ExecCall) -> bool {
    call.cwd.as_deref().is_some_and(|c| c.ends_with(".again") || c.ends_with(".againb"))
}

fn take_one(left: &AtomicUsize) -> bool {
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
}

/// What [`ParallelFake::set_batch_hold`] calls the trial of what works for a customer.
const TRIAL: &str = "(the finished product)";

impl ParallelFake {
    fn new(bare: Bare, workers: Vec<WorkerCfg>) -> Arc<Self> {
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

    fn fail_clean(&self, worker: &str) {
        self.clean_fail.lock().unwrap().insert(worker.to_owned());
    }

    fn cfg(&self, worker: &str) -> Option<WorkerCfg> {
        self.workers.lock().unwrap().iter().find(|w| w.id == worker).cloned()
    }

    fn remove_worker(&self, worker: &str) {
        self.workers.lock().unwrap().retain(|w| w.id != worker);
    }

    fn ran(&self) -> Vec<ExecCall> {
        self.ran.lock().unwrap().clone()
    }

    fn ran_commands(&self) -> Vec<String> {
        self.ran()
            .iter()
            .filter(|c| c.tool == "shell" && c.input["command"].as_str() != Some("pwd"))
            .map(|c| c.input["command"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn set_hold(&self, command: &str, permits: usize) -> Hold {
        let hold = Hold {
            command: command.into(),
            worker: None,
            permits: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        };
        *self.hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    /// Holds `command` only on `worker` (other workers run it normally).
    fn set_worker_hold(&self, worker: &str, command: &str, permits: usize) -> Hold {
        let hold = Hold {
            command: command.into(),
            worker: Some(worker.into()),
            permits: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        };
        *self.hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    fn clear_hold(&self) {
        *self.hold.lock().unwrap() = None;
    }

    fn hold_waiting(&self) -> usize {
        self.hold.lock().unwrap().as_ref().map_or(0, |h| h.waiting.load(Ordering::SeqCst))
    }

    fn set_delay(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::SeqCst);
    }

    fn fail_batches_with(&self, file: &str, command: &str) {
        self.fail_batches_with_all(&[file], command);
    }

    fn fail_batches_with_all(&self, files: &[&str], command: &str) {
        let files = files.iter().map(|f| (*f).to_owned()).collect();
        *self.fail_batches_with.lock().unwrap() = Some((files, command.to_owned()));
    }

    /// Whether `command`, run for the batch that `call` belongs to, fails there.
    fn fails_in_batch(&self, call: &ExecCall, command: &str) -> bool {
        let Some((files, failing)) = self.fail_batches_with.lock().unwrap().clone() else { return false };
        failing == command
            && self.batch_head(call).is_some_and(|head| files.iter().all(|file| self.bare.has_file(&head, file)))
    }

    /// The branch with all the members of the batch that `call` belongs to. A merge that was refused left
    /// none.
    fn batch_head(&self, call: &ExecCall) -> Option<String> {
        let batch = call.id.split('.').take(2).collect::<Vec<_>>().join(".");
        let merges = format!("{batch}.merge");
        let ran = self.ran.lock().unwrap();
        let mut branches = ran.iter().filter(|c| c.id.starts_with(&merges)).rev();
        let pushed = |c: &ExecCall| c.input["gate_branch"].as_str().unwrap().to_owned();
        let there = |branch: &String| !self.bare.git(&["branch", "--list", branch]).is_empty();
        branches.by_ref().map(pushed).find(there)
    }

    /// `command` fails wherever main is without `file`: in a checkout of main, and in every batch
    /// that does not bring it.
    fn fail_without(&self, file: &str, command: &str) {
        self.own_checkouts.store(true, Ordering::SeqCst);
        *self.fail_without.lock().unwrap() = Some((file.to_owned(), command.to_owned()));
    }

    fn fails_on_main(&self, call: &ExecCall, command: &str) -> bool {
        let Some((file, failing)) = self.fail_without.lock().unwrap().clone() else { return false };
        let head = if is_on_main(call) { Some(MAIN.to_owned()) } else { self.batch_head(call) };
        failing == command && head.is_some_and(|head| !self.bare.has_file(&head, &file))
    }

    /// `task` does not merge with anything that has `with`, a commit.
    fn clash(&self, task: &str, with: &str) {
        self.clashes.lock().unwrap().push((format!("task/{task}"), with.to_owned()));
    }

    fn fail_task_from_attempt(&self, task: &str, attempt_no: u32, command: &str) {
        self.fail_task_attempt_from.lock().unwrap().push((task.to_owned(), attempt_no, command.to_owned()));
    }

    fn conflict_after_main_moves(&self, branch: &str, base_main: &str) {
        *self.conflict_after_move.lock().unwrap() =
            Some(ConflictAfterMove { branch: branch.to_owned(), base_main: base_main.to_owned() });
    }

    fn move_main_on_next_batch_checks(&self, times: usize) {
        self.move_main_on_batches_left.store(times, Ordering::SeqCst);
    }

    fn set_batch_hold(&self, command: &str, permits: usize) -> Hold {
        let hold = Hold {
            command: command.into(),
            worker: None,
            permits: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        };
        *self.batch_hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    fn clear_batch_hold(&self) {
        *self.batch_hold.lock().unwrap() = None;
    }

    fn batch_hold_waiting(&self) -> usize {
        self.batch_hold.lock().unwrap().as_ref().map_or(0, |h| h.waiting.load(Ordering::SeqCst))
    }

    fn move_main_on_next_checks(&self, times: usize) {
        self.move_main_left.store(times, Ordering::SeqCst);
    }

    fn set_disk_error(&self, on: bool) {
        self.disk_error.store(on, Ordering::SeqCst);
    }

    fn panic_next_check(&self) {
        self.panic_once.store(true, Ordering::SeqCst);
    }

    fn set_error_on_removed(&self, on: bool) {
        self.error_on_removed.store(on, Ordering::SeqCst);
    }

    fn set_repo_hold(&self, branch: &str, permits: usize) -> Hold {
        let hold = Hold {
            command: branch.into(),
            worker: None,
            permits: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        };
        *self.repo_hold.lock().unwrap() = Some((branch.into(), hold.clone()));
        hold
    }

    fn clear_repo_hold(&self) {
        *self.repo_hold.lock().unwrap() = None;
    }

    fn repo_hold_waiting(&self) -> usize {
        self.repo_hold.lock().unwrap().as_ref().map_or(0, |(_, h)| h.waiting.load(Ordering::SeqCst))
    }

    fn max_in_check(&self) -> usize {
        self.max_in_check.load(Ordering::SeqCst)
    }

    fn reset_max_in_check(&self) {
        self.max_in_check.store(self.in_check.load(Ordering::SeqCst), Ordering::SeqCst);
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

// ---- the world -------------------------------------------------------------------------------------

struct World {
    dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<ParallelFake>,
    bare: Bare,
    run_id: i64,
}

async fn world_with(parallelism: u32, checks: Vec<Check>, done_test: Option<&str>, workers: Vec<WorkerCfg>) -> World {
    world_full(parallelism, checks, done_test, workers, Arc::new(NoModels)).await
}

async fn world_batch(
    parallelism: u32,
    batch_size: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
) -> World {
    world_settings(parallelism, batch_size, checks, done_test, workers, Arc::new(NoModels)).await
}

async fn world_full(
    parallelism: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
    models: Arc<dyn Models>,
) -> World {
    world_settings(parallelism, 1, checks, done_test, workers, models).await
}

async fn world_settings(
    parallelism: u32,
    batch_size: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
    models: Arc<dyn Models>,
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    git(&src, &home, &["add", "."]);
    git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let _main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home };
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: done_test.map(str::to_owned),
        checks,
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: parallelism,
        gate_batch_size: batch_size,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(4096);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = ParallelFake::new(bare.clone(), workers);
    World { dir, ctx, fake, bare, run_id }
}

async fn world(parallelism: u32, workers: Vec<WorkerCfg>) -> World {
    world_with(
        parallelism,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        workers,
    )
    .await
}

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<andaime_agent::Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &andaime_core::Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

/// A provider that waits until both concurrent audits have asked, then approves each; later
/// calls (a CAS loser's new attempt) approve at once.
struct JointAuditProvider {
    ready: Arc<Barrier>,
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for JointAuditProvider {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < 2 {
            self.ready.wait().await;
        }
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"decision": "approve"}).to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// An auditor that sends the first change it sees back, and approves what comes after.
#[derive(Default)]
struct StrictOnce {
    asked: AtomicUsize,
}

#[async_trait]
impl Provider for StrictOnce {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let verdict = if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
            json!({"decision": "send_back", "reasons": ["The key is logged."]})
        } else {
            json!({"decision": "approve"})
        };
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: verdict.to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct JointAuditModels {
    routes: Routes,
}

impl Models for JointAuditModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        Ok(self.routes.clone())
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

fn joint_audit_models(ready: Arc<Barrier>) -> Arc<dyn Models> {
    audit_models(Arc::new(JointAuditProvider { ready, calls: AtomicUsize::new(0) }))
}

fn audit_models(provider: Arc<dyn Provider>) -> Arc<dyn Models> {
    let routes = Routes {
        main: ModelRoute {
            provider,
            model: "qwen".into(),
            scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("bulk", BreakerConfig::default())),
            accepts_images: true,
            context_window: 100_000,
            max_tokens: 1000,
        },
        fallback: None,
        rescue: None,
        pool: Vec::new(),
    };
    Arc::new(JointAuditModels { routes })
}

impl World {
    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn env_tag(&self, worker: &str) -> String {
        let info = self.fake.worker_info(worker).expect("worker info");
        andaime_store::EnvIdentity {
            project: "demo".into(),
            worker_id: info.id,
            boot_id: info.boot_id,
            os: info.os,
            arch: info.arch,
            shell_env_digest: info.shell_env_digest,
            toolchain_digest: String::new(),
        }
        .tag()
    }

    fn has_branch(&self, branch: &str) -> bool {
        self.bare.git(&["branch", "--list", branch]).contains(branch)
    }

    fn gate_branches(&self) -> String {
        self.bare.git(&["branch", "--list", "gate/*"])
    }

    async fn add_task(
        &self,
        key: &str,
        files: &[&str],
        file: &str,
        text: &str,
        done_test: &str,
    ) -> (String, String, i64) {
        let main = self.bare.rev("refs/heads/main");
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: files.clone(), done_test: done_test.into(), ..TaskData::default() },
        };
        let ids = self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap();
        let id = ids[0].clone();
        let branch = format!("task/{id}");
        let commit = self.bare.commit_file(&branch, &main, file, text);
        let data = TaskData { branch, files, done_test: done_test.into(), ..TaskData::default() };
        assert!(self.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        let gate_id = self.ctx.store.gate_enter(self.run_id, &id).await.unwrap();
        (id, commit, gate_id)
    }

    /// A task in the gate whose branch starts from the work of `below`, which is there too.
    async fn add_task_on(&self, below: &str, key: &str) -> (String, String, i64) {
        let file = format!("{key}.txt");
        let (id, _, gate) = self.add_task(key, &[&file], &file, key, "").await;
        let head = self.bare.rev(&format!("refs/heads/task/{below}"));
        let commit = self.bare.commit_file(&format!("task/{id}"), &head, &file, key);
        let task = self.ctx.store.task(&id).await.unwrap().unwrap();
        let data = TaskData { builds_on: Some(below.to_owned()), ..task.data };
        self.ctx.store.set_task_data(&id, &data).await.unwrap();
        (id, commit, gate)
    }

    async fn task_state(&self, id: &str) -> TaskState {
        self.ctx.store.task(id).await.unwrap().unwrap().state
    }

    /// Adds a Ready task (no gate entry) to this run, with the given file lease.
    async fn add_ready_task(&self, key: &str, files: &[&str]) -> String {
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
        };
        self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap()[0].clone()
    }

    /// Adds one idle agent of `cluster` placed on `worker`.
    async fn add_idle_agent(&self, id: &str, cluster: &str, worker: &str) {
        self.ctx
            .store
            .upsert_agent(NewAgent {
                id: id.into(),
                run_id: self.run_id,
                cluster: cluster.into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
        self.ctx.store.set_agent_work(id, None, Some(worker)).await.unwrap();
    }

    /// Adds a waiting task that depends on `dep`; it becomes ready when `dep` merges.
    async fn add_dependent_task(&self, key: &str, dep: &str) -> String {
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: vec![dep.into()],
            data: TaskData::default(),
        };
        self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap()[0].clone()
    }

    /// Claims an attempt for a gate entry and takes it all the way to `ready` by merging the
    /// task branch into main with the real bare repository (for batch tests that need ready
    /// attempts without running the attempt driver).
    #[allow(clippy::too_many_arguments)]
    async fn manual_ready_attempt(
        &self,
        gate_id: i64,
        task_id: &str,
        attempt_no: u32,
        slot: u32,
        worker: &str,
        checks: Vec<GateCheck>,
        task_tests: Option<TestCounts>,
        audits: u32,
    ) -> (GateAttemptRow, String, String, String) {
        let task = self.ctx.store.task(task_id).await.unwrap().unwrap();
        let task_head = self.bare.rev(&format!("refs/heads/task/{task_id}"));
        let base = self.main();
        let branch = format!("gate/{task_id}.{gate_id}.{attempt_no}.manual");
        let (merged_base, merged) = self.bare.merge_into(&format!("task/{task_id}"), MAIN, &branch);
        assert_eq!(merged_base, base);
        let tree = self.bare.rev(&format!("{merged}^{{tree}}"));
        let dir = format!("gate-attempts/demo/{gate_id}.{attempt_no}.manual");
        let fp = repo::plan_fingerprint(&self.ctx.settings, &task);
        let env_tag = self.env_tag(worker);
        let attempt = self
            .ctx
            .store
            .claim_gate_attempt(
                gate_id,
                attempt_no,
                slot,
                worker,
                &dir,
                &branch,
                &fp,
                &env_tag,
                AttemptCarry::default(),
            )
            .await
            .unwrap()
            .expect("claimed manual attempt");
        assert!(self.ctx.store.attempt_record_candidate(attempt.id, &base, &task_head, &merged, &tree).await.unwrap());
        if audits > 0 {
            assert!(
                self.ctx
                    .store
                    .attempt_progress(attempt.id, &checks, audits, 0, &AttemptTimings::default())
                    .await
                    .unwrap()
            );
        }
        assert!(
            self.ctx
                .store
                .attempt_ready(attempt.id, &checks, task_tests, None, None, &AttemptTimings::default())
                .await
                .unwrap()
        );
        (self.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap(), base, merged, tree)
    }

    /// Every one of `tasks` (with their gate entries) passed its checks, and then main moved:
    /// they have to be checked together once more. Returns main as it is now.
    async fn ready_on_an_older_main(&self, tasks: &[(&str, i64)]) -> String {
        for ((task, gate), slot) in tasks.iter().zip(0..) {
            let worker = format!("w-0{}", slot % 4 + 1);
            self.manual_ready_attempt(*gate, task, 0, slot, &worker, vec![build_check()], None, 0).await;
        }
        self.bare.commit_on(MAIN, &self.main(), "someone else's merge")
    }

    /// The batches so far, the oldest first.
    async fn batches(&self) -> Vec<GateBatchRow> {
        let mut batches = self.ctx.store.gate_batches_for_run(self.run_id).await.unwrap();
        batches.sort_by_key(|b| b.id);
        batches
    }

    /// How each batch ended and whose work was in it, the oldest first.
    async fn batches_of(&self) -> Vec<(BatchState, Vec<String>)> {
        let mut of = Vec::new();
        for batch in self.batches().await {
            let entries = self.ctx.store.gate_batch_entries(batch.id).await.unwrap();
            of.push((batch.state, entries.into_iter().map(|e| e.task_id).collect()));
        }
        of
    }

    /// How often `batch` ran `command`.
    fn runs_in(&self, batch: i64, command: &str) -> usize {
        let of = format!("batch.{batch}.");
        let ran = self.fake.ran();
        ran.iter().filter(|c| c.id.starts_with(&of) && c.input["command"] == command).count()
    }

    async fn send_backs(&self, task: &str) -> u32 {
        self.ctx.store.task(task).await.unwrap().unwrap().data.send_backs
    }

    /// The finished product does `outcomes` for a customer, as the last round on main found.
    async fn works(&self, outcomes: &[&str]) {
        let store = &self.ctx.store;
        let recipe = json!({"build": "make", "build_secs": 60, "start_secs": 10,
            "start": [{"name": "app", "start": "run", "ready": "true"}]});
        store.put_proof("demo", None, recipe, "owner").await.unwrap();
        for (rank, id) in (0..).zip(outcomes) {
            let step = |says: &str| OutcomeStep { says: says.into(), ..OutcomeStep::default() };
            let data = OutcomeData {
                says: "They sign up".into(),
                kind: "journey".into(),
                steps: vec![step("they open the form"), step("they have an account")],
                ..OutcomeData::default()
            };
            store.put_outcome("demo", id, rank, data).await.unwrap();
            store.put_proof("demo", Some(id), json!({"run": "prove", "secs": 30}), "owner").await.unwrap();
            let run = NewProofRun {
                project: "demo".into(),
                outcome: (*id).to_owned(),
                proof: 1,
                recipe: 1,
                commit: self.main(),
                worker: "w-01".into(),
                task: None,
                result: ProofResult::Green,
                green: 2,
                detail: String::new(),
                log: String::new(),
                began: 1,
                ms: 1,
            };
            store.add_proof_run(run).await.unwrap();
        }
    }

    /// The only attempt of a gate entry.
    async fn only_attempt(&self, gate: i64) -> GateAttemptRow {
        let mut attempts = self.ctx.store.gate_attempts(gate).await.unwrap();
        assert_eq!(attempts.len(), 1, "it was checked by itself once: {attempts:?}");
        attempts.remove(0)
    }

    async fn batch_events(&self) -> Vec<andaime_store::EventRow> {
        self.ctx.store.recent_events(200).await.unwrap()
    }
}

fn spawn_scheduler(
    w: &World,
    ctx: RunCtx,
    grace: Option<Duration>,
    cleanup: Option<Duration>,
    gc: Option<Duration>,
) -> (JoinHandle<()>, Arc<GateMetrics>, Arc<GateControl>) {
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let gate = Gate::with_control(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>, control.clone(), metrics.clone());
    let mut scheduler = GateScheduler::new(gate);
    if let Some(grace) = grace {
        scheduler = scheduler.with_dir_grace(grace);
    }
    if let Some(cleanup) = cleanup {
        scheduler = scheduler.with_cleanup_every(cleanup);
    }
    if let Some(gc) = gc {
        scheduler = scheduler.with_gc_every(gc);
    }
    (tokio::spawn(scheduler.run()), metrics, control)
}

async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // Every step runs git several times, which takes seconds each on a machine that builds beside this.
    tokio::time::timeout(Duration::from_secs(600), async {
        loop {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn fresh_ctx(w: &World) -> RunCtx {
    let (events, _rx) = broadcast::channel(4096);
    RunCtx { shutdown: CancellationToken::new(), events, ..w.ctx.clone() }
}

// ---- tests -----------------------------------------------------------------------------------------

#[tokio::test]
async fn parallel_gate_merges_disjoint_entries_concurrently() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main), "main holds both task commits");
    assert!(w.fake.max_in_check() >= 2, "the two checks overlapped on separate attempts");
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    assert!(attempts_a.iter().any(|a| a.checkout_dir.starts_with("gate-attempts/demo/")), "{attempts_a:?}");
    assert!(attempts_b.iter().any(|b| b.checkout_dir.starts_with("gate-attempts/demo/")), "{attempts_b:?}");
    assert!(
        attempts_a.iter().all(|a| attempts_b.iter().all(|b| a.checkout_dir != b.checkout_dir)),
        "each attempt has its own checkout dir"
    );
    assert!(
        attempts_a.iter().all(|a| attempts_b.iter().all(|b| a.gate_branch != b.gate_branch)),
        "each attempt has its own gate branch"
    );
    assert!(attempts_a.iter().chain(&attempts_b).all(|a| !a.checkout_dir.starts_with("gate/demo")));
    assert_eq!(
        w.ctx.store.gate_rows(w.run_id, 10).await.unwrap().iter().filter(|r| r.state == GateState::Merged).count(),
        2
    );
    let _ = (ca, cb);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert_eq!(w.gate_branches(), "", "terminal entries clean their gate branches");
}

#[tokio::test]
async fn parallel_cas_loser_remerges_rechecks_with_a_new_attempt_and_sibling_accounting() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let mut loser = None;
    for (task, gate) in [(&a, ga), (&b, gb)] {
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        if let Some(attempt) = attempts.iter().find(|r| r.state == AttemptState::Superseded) {
            assert_eq!(attempt.cause, "main_moved_sibling", "{attempt:?}");
            assert_eq!((attempt.moves, attempt.external_moves), (1, 0), "a sibling move never counts external");
            let next = attempts.iter().find(|r| r.attempt_no == attempt.attempt_no + 1).expect("a new attempt");
            assert_eq!(next.state, AttemptState::Merged);
            assert_ne!(next.gate_branch, attempt.gate_branch);
            assert_ne!(next.checkout_dir, attempt.checkout_dir);
            loser = Some(task.clone());
        }
    }
    assert!(loser.is_some(), "the second CAS loser was superseded as a sibling landing");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!(snapshot.cas_losses_sibling, 1, "{snapshot:?}");
    assert_eq!(snapshot.cas_losses_external, 0, "sibling losses never trip the external hold counter");
    assert!(snapshot.attempts_superseded >= 1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_overlapping_leases_are_serialized() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    w.fake.set_delay(80);
    let (a, _, _) = w.add_task("a", &["src/**"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["src/**"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "overlapping leases never check concurrently");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_empty_lease_entry_runs_alone() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    w.fake.set_delay(60);
    let (a, _, _) = w.add_task("a", &[], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "an empty (any-file) lease runs alone");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert!(snapshot.skips.empty_lease >= 1, "the blocked entry records EmptyLease: {snapshot:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_drain_requeues_only_that_workers_attempt() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    let on_a = active.iter().find(|x| x.gate_id == ga).expect("attempt for a");
    let on_b = active.iter().find(|x| x.gate_id == gb).expect("attempt for b");
    assert_eq!(on_a.worker_id.as_deref(), Some("w-01"));
    assert_eq!(on_b.worker_id.as_deref(), Some("w-02"));
    // w-01 drains while its check is in flight: only A's attempt is lost.
    w.fake.remove_worker("w-01");
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    assert_eq!(attempts_a.iter().find(|x| x.attempt_no == 0).unwrap().state, AttemptState::Superseded);
    assert_eq!(attempts_a.iter().find(|x| x.attempt_no == 0).unwrap().cause, "worker_gone");
    // One more when B landed after A's second attempt had begun: main moved under it then.
    let again: Vec<_> = attempts_a.iter().filter(|x| x.attempt_no > 0).collect();
    assert!((1..=2).contains(&again.len()), "{again:?}");
    assert!(again.iter().all(|x| x.worker_id.as_deref() == Some("w-02")), "{again:?}");
    assert_eq!(again.iter().filter(|x| x.state == AttemptState::Merged).count(), 1, "{again:?}");
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    assert_eq!(attempts_b.len(), 1, "B's attempt on w-02 was untouched");
    assert_eq!((attempts_b[0].attempt_no, attempts_b[0].state), (0, AttemptState::Merged));
    assert!(
        w.fake
            .abandoned
            .lock()
            .unwrap()
            .iter()
            .any(|(worker, prefix)| worker == "w-01" && prefix.starts_with("gate.T-001.1.0."))
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert_eq!(w.gate_branches(), "");
}

#[tokio::test]
async fn parallel_restart_resumes_same_attempts_dirs_branches_and_exec_ids() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let _hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both attempts in their checks", || async { w.fake.hold_waiting() >= 2 }).await;
    let before = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(before.len(), 2);
    let ids: Vec<(i64, u32, String, String)> =
        before.iter().map(|x| (x.id, x.attempt_no, x.checkout_dir.clone(), x.gate_branch.clone())).collect();
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    let after_crash = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(
        after_crash
            .iter()
            .map(|x| (x.id, x.attempt_no, x.checkout_dir.clone(), x.gate_branch.clone()))
            .collect::<Vec<_>>(),
        ids,
        "the stored attempts keep their ids, dirs and branches across the stop"
    );
    w.fake.clear_hold();
    let ctx = fresh_ctx(&w);
    let shutdown = ctx.shutdown.clone();
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let second = tokio::spawn(run_gate_with(ctx, exec));
    wait_until("both tasks merged after restart", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    for attempts in [&attempts_a, &attempts_b] {
        let first = attempts.iter().find(|x| x.attempt_no == 0).expect("attempt 0 resumed and kept its number");
        match first.state {
            AttemptState::Merged => assert_eq!(attempts.len(), 1, "{attempts:?}"),
            AttemptState::Superseded => {
                assert_eq!(first.cause, "main_moved_sibling", "only a sibling CAS loss superseded the resumed attempt");
                assert!(attempts.iter().any(|x| x.attempt_no == 1 && x.state == AttemptState::Merged));
            }
            other => panic!("unexpected attempt state after restart: {other:?}"),
        }
    }
    assert!(attempts_a[0].checkout_dir != attempts_b[0].checkout_dir);
    let merge0 = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "repo" && c.input["action"] == "merge" && c.id.contains(".0."))
        .count();
    assert_eq!(merge0, 2, "each attempt-0 merge ran once; the journal answered them after the restart");
    assert!(
        w.fake
            .ran()
            .iter()
            .filter(|c| c.tool == "shell" && c.input["command"].as_str() != Some("pwd"))
            .all(|c| c.id.starts_with("gate.T-00")),
        "all resumed calls use attempt-scoped exec ids"
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), second).await;
}

#[tokio::test]
async fn parallel_pause_stops_every_runner_and_resumes_the_same_attempts_and_exec_ids() {
    let w = world_with(
        2,
        vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() },
            Check { name: "lint".into(), command: "cargo clippy".into(), timeout_secs: 300, ..Check::default() },
        ],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    let before = w.main();
    let stored_before: HashMap<i64, (String, String)> = w
        .ctx
        .store
        .active_gate_attempts(w.run_id)
        .await
        .unwrap()
        .into_iter()
        .map(|x| (x.gate_id, (x.checkout_dir, x.gate_branch)))
        .collect();
    w.ctx.store.set_run_paused(w.run_id, true).await.unwrap();
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("the pause persisted after check0", || async {
        let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
        active.len() == 2
            && active.iter().all(|x| {
                x.state == AttemptState::Running
                    && x.checks.first().map(|c| c.state.as_str()) == Some("pass")
                    && x.checks.get(1).map(|c| c.state.as_str()) == Some("queued")
            })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!w.fake.ran_commands().iter().any(|c| c == "cargo clippy"), "no check started while paused");
    assert_eq!(w.main(), before, "no landing happened while paused");
    assert_eq!(w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().len(), 2);
    w.ctx.store.set_run_paused(w.run_id, false).await.unwrap();
    w.ctx.emit(RunEvent::Run);
    wait_until("both tasks merged after resume", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let check0_ids: Vec<String> = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "shell" && c.input["command"].as_str() == Some("cargo build"))
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(
        check0_ids.iter().filter(|id| id.contains(".0.")).count(),
        2,
        "the journal answered each attempt-0 check0 on resume; it was not run twice: {check0_ids:?}"
    );
    let unique: HashSet<&String> = check0_ids.iter().collect();
    assert_eq!(unique.len(), check0_ids.len(), "no exec id ran twice: {check0_ids:?}");
    for gate in [ga, gb] {
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        let first = attempts.iter().find(|x| x.attempt_no == 0).expect("the stored attempt stayed attempt 0");
        assert_eq!(
            (first.checkout_dir.clone(), first.gate_branch.clone()),
            stored_before[&gate].clone(),
            "resume kept the stored attempt's dir and branch"
        );
        match first.state {
            AttemptState::Merged => {}
            AttemptState::Superseded => assert_eq!(first.cause, "main_moved_sibling"),
            other => panic!("unexpected attempt state after resume: {other:?}"),
        }
    }
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_kill_switch_stops_new_claims_then_parallel_resumes_when_cleared() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    w.ctx.store.set_gate_parallel_off(w.run_id, true).await.unwrap();
    let (a, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("a and b merged serially under the switch", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "the kill switch drains new work to cap 1");
    let (c, _, _) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let (d, _, _) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    w.fake.reset_max_in_check();
    w.ctx.store.set_gate_parallel_off(w.run_id, false).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("both new entries run concurrently after clearing the switch", || async { w.fake.hold_waiting() >= 2 })
        .await;
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("c and d merged", || async {
        w.task_state(&c).await == TaskState::Merged && w.task_state(&d).await == TaskState::Merged
    })
    .await;
    assert!(w.fake.max_in_check() >= 2, "clearing the switch restores parallel claims");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_conflict_on_stale_base_retries_then_sends_back_when_current() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    *w.fake.conflict.lock().unwrap() = Some(ConflictCfg { branch: format!("task/{task}"), stale_once: true });
    w.fake.conflict_stale_once.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate_run = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate_run.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    let after = w.main();
    assert_ne!(after, before, "the stale conflict superseded only; main moved externally");
    assert_eq!(w.ctx.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack);
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    let first = attempts.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!(first.state, AttemptState::Superseded);
    assert_eq!(first.cause, "conflict_stale_base_external");
    assert_eq!((first.moves, first.external_moves), (1, 1));
    let second = attempts.iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!((second.state, second.cause.as_str()), (AttemptState::SentBack, "conflict"));
    let reason = w.ctx.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "{reason}");
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!(task_row.data.send_backs, 1, "the stale conflict did not count as a send-back");
    let noted: Value = serde_json::from_str(&w.ctx.store.meta("crowded.demo").await.unwrap().unwrap()).unwrap();
    let clashes = noted["app.py"]["clashes"].as_array().unwrap();
    assert_eq!((clashes.len(), clashes[0][1].as_str()), (1, Some(task.as_str())), "nor against the file: {noted}");
}

#[tokio::test]
async fn parallel_task_branch_changed_supersedes_the_attempt() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the attempt check running", || async { w.fake.hold_waiting() >= 1 }).await;
    let old_head = w.bare.rev(&format!("refs/heads/task/{task}"));
    let new_head = w.bare.commit_file(&format!("task/{task}"), &old_head, "a.txt", "forced move\n");
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the task merged", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let first = attempts.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!(first.state, AttemptState::Superseded);
    assert_eq!(first.cause, "task_branch_changed");
    let second = attempts.iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!(second.state, AttemptState::Merged);
    assert_eq!(second.task_head_sha.as_deref(), Some(new_head.as_str()));
    assert!(w.bare.contains(&new_head, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_cleanup_only_on_capable_workers_and_respects_busy_dir() {
    // Capable worker: terminal attempt and audit dirs are cleaned after the (zero) grace.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the task merged", || async { w.task_state(&task).await == TaskState::Merged }).await;
    wait_until("the attempt directory cleaned", || async {
        w.ctx.store.gate_attempts(gate).await.unwrap().iter().any(|a| a.dir_clean)
    })
    .await;
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().next().unwrap();
    let audit = format!("gate-audit/demo/{gate}.0");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &attempt.checkout_dir), "{cleaned:?}");
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &audit), "{cleaned:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Old worker: no cleanup call is sent and the row stays for a later upgrade.
    let old = world(1, vec![worker_cfg("w-01", 4, false)]).await;
    let (task, _, gate) = old.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) =
        spawn_scheduler(&old, old.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the task merged on the old worker", || async { old.task_state(&task).await == TaskState::Merged })
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let attempt = old.ctx.store.gate_attempts(gate).await.unwrap().into_iter().next().unwrap();
    assert!(!attempt.dir_clean, "an old worker's row stays dir_clean = 0 for a later upgrade");
    assert!(old.fake.cleaned.lock().unwrap().is_empty(), "no cleanup was sent to an old worker");
    old.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_pause_and_landing_are_serialized() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task_id, task_commit, gate_id) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (base, commit) = w.bare.merge(&format!("task/{task_id}"), &format!("gate/T-001.{gate_id}.0.manual"));
    let dir = format!("gate-attempts/demo/{gate_id}.0.manual");
    let branch = format!("gate/T-001.{gate_id}.0.manual");
    let task = w.ctx.store.task(&task_id).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task);
    let env_tag = w.env_tag("w-01");
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(gate_id, 0, 0, "w-01", &dir, &branch, &fp, &env_tag, AttemptCarry::default())
        .await
        .unwrap()
        .expect("claimed");
    let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_commit, &commit, &tree).await.unwrap());
    assert!(
        w.ctx
            .store
            .attempt_ready(attempt.id, &[], None, None, None, &andaime_store::AttemptTimings::default())
            .await
            .unwrap()
    );
    let attempt = w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap();
    let entry = w.ctx.store.gate_row(gate_id).await.unwrap().unwrap();
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let committer =
        Arc::new(GateCommitter::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>, control.clone(), metrics));

    // Pause recorded first: land returns Paused and main stays at base.
    w.ctx.store.set_run_paused(w.run_id, true).await.unwrap();
    let out = committer.land(&attempt, &entry, &task).await.unwrap();
    assert!(matches!(out, LandOutcome::Paused), "{out:?}");
    assert_eq!(w.main(), base);
    assert_eq!(w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Ready);

    // The panel's pause write waits for the landing lock.
    let guard = control.lock().await;
    let store = w.ctx.store.clone();
    let control2 = Arc::clone(&control);
    let unpause = tokio::spawn(async move {
        set_paused_locked(&store, Some(&control2), store.current_run("demo").await.unwrap().id, false).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!unpause.is_finished(), "the pause write waits on the landing lock");
    assert!(w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap().paused);
    drop(guard);
    unpause.await.unwrap();
    assert!(!w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap().paused);

    // A landing waits on the same lock, then wins and moves main.
    let guard = control.lock().await;
    let committer2 = Arc::clone(&committer);
    let (attempt2, entry2, task2) = (attempt.clone(), entry.clone(), task.clone());
    let landing = tokio::spawn(async move { committer2.land(&attempt2, &entry2, &task2).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!landing.is_finished(), "the landing waits on the landing lock");
    assert_eq!(w.main(), base);
    drop(guard);
    let out = landing.await.unwrap();
    assert!(matches!(out, LandOutcome::Merged { .. }), "{out:?}");
    assert_eq!(w.main(), commit);
    assert_eq!(w.ctx.store.task(&task_id).await.unwrap().unwrap().state, TaskState::Merged);
}

#[tokio::test]
async fn parallel_settle_waits_for_attempts_and_binds_the_verdict_to_current_main() {
    let w = world_with(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    let mut probe = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(probe.settle().await.unwrap(), Settle::Idle, "settle returns Idle while attempts are active");
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    let joined =
        tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler finished after settling");
    joined.unwrap();
    let run = w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap();
    assert!(run.is_done(), "the run ended once every attempt was merged");
    let main = w.main();
    assert_eq!(run.done_commit.as_deref(), Some(main.as_str()));
    assert_eq!(w.task_state(&a).await, TaskState::Merged);
    assert_eq!(w.task_state(&b).await, TaskState::Merged);
    let verdict = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main verdict");
    assert_eq!(verdict.commit, main, "the verdict is bound to the exact main commit");
    assert!(verdict.passed);
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
}

#[tokio::test]
async fn ready_attempt_on_main_finalizes_without_overwriting_a_newer_verdict() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task_id, task_commit, gate_id) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let base = w.main();
    let (_, commit) = w.bare.merge("task/T-001", "gate/T-001.x");
    w.bare.git(&["update-ref", "refs/heads/main", &commit]);
    let task = w.ctx.store.task(&task_id).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task);
    let env_tag = w.env_tag("w-01");
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/x",
            "gate/T-001.1.0.x",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_commit, &commit, &tree).await.unwrap());
    let stale = MainTest {
        commit: "another-commit".into(),
        passed: false,
        tests: None,
        detail: "x".into(),
        at: 1,
        env: String::new(),
    };
    assert!(
        w.ctx
            .store
            .attempt_ready(attempt.id, &[], None, None, Some(&stale), &andaime_store::AttemptTimings::default())
            .await
            .unwrap()
    );
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    assert!(w.fake.ran().is_empty(), "finalizing books runs no exec");
    assert_eq!(w.main(), commit);
    assert_eq!(w.task_state(&task_id).await, TaskState::Merged);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap(), None, "a stale verdict is never written");
    let attempts = w.ctx.store.gate_attempts(gate_id).await.unwrap();
    assert_eq!(attempts[0].state, AttemptState::Merged);
}

#[tokio::test]
async fn parallel_stale_gate_branch_late_push_is_cleaned_and_active_branch_kept() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate_id) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // Land it once so the entry is terminal and its branches are gone.
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    assert_eq!(w.task_state(&task).await, TaskState::Merged);
    assert_eq!(w.gate_branches(), "", "terminal entry branches are deleted");
    let orphan = format!("gate/T-001.{gate_id}.0.01late00000000000000000000");
    w.bare.commit_on(&orphan, &w.main(), "late abandoned push");
    assert!(w.has_branch(&orphan));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, Some(Duration::ZERO));
    wait_until("the late gate branch is swept", || async { !w.has_branch(&orphan) }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_branch_gc_keeps_an_open_runs_batch_branches_and_sweeps_ended_runs() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let ended_run = w.run_id;
    // `new_run` ends the run this scheduler serves and opens a fresh active run.
    let active_run = w.ctx.store.new_run("demo").await.unwrap().id;
    let active = format!("gate/batch.demo.{active_run}.b1.0.01active");
    let ended = format!("gate/batch.demo.{ended_run}.b1.0.01ended");
    w.bare.commit_on(&active, &w.main(), "active batch step");
    w.bare.commit_on(&ended, &w.main(), "ended batch step");
    let stale = "gate/main.999.0.01stale".to_owned();
    w.bare.commit_on(&stale, &w.main(), "stale settle");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, Some(Duration::ZERO));
    wait_until("the ended run's batch branch is swept", || async { !w.has_branch(&ended) }).await;
    assert!(w.has_branch(&active), "an open run's batch branch is never deleted by GC");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// On a worker with 78 things to run on 16 processors, three of five whole checks ran out of time,
/// and a task was sent back for it, while two other workers had room.
#[tokio::test]
async fn a_worker_with_too_much_to_run_gets_no_check_unless_all_have() {
    let strained = |id: &str| WorkerCfg { strained: true, ..worker_cfg(id, 8, true) };
    let w = world(4, vec![strained("w-01"), worker_cfg("w-02", 8, true)]).await;
    let mut gates = Vec::new();
    for name in ["a", "b"] {
        let file = format!("{name}.txt");
        gates.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    for (id, ..) in &gates {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    for (_, _, gate) in &gates {
        for attempt in w.ctx.store.gate_attempts(*gate).await.unwrap() {
            assert_eq!(attempt.worker_id.as_deref(), Some("w-02"));
        }
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    let w = world(4, vec![strained("w-01")]).await;
    let (id, ..) = w.add_task("a", &["a.txt"], "a.txt", "x\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the only worker takes it", || async { w.task_state(&id).await == TaskState::Merged }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// An update takes w-01 out of service soon: what it checks goes on to its end there, and what
/// comes after that starts on another worker.
#[tokio::test]
async fn a_worker_about_to_be_updated_ends_its_check_and_gets_no_other() {
    let w = world(4, vec![worker_cfg("w-01", 8, true)]).await;
    let (first, _, first_gate) = w.add_task("a", &["a.txt"], "a.txt", "x\n", "sh a.sh").await;
    let hold = w.fake.set_hold("sh a.sh", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs", || async { w.fake.hold_waiting() >= 1 }).await;
    *w.fake.workers.lock().unwrap() =
        vec![WorkerCfg { leaves: true, ..worker_cfg("w-01", 8, true) }, worker_cfg("w-02", 8, true)];
    let (second, _, second_gate) = w.add_task("b", &["b.txt"], "b.txt", "x\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    let on = async |gate: i64| {
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        attempts.into_iter().map(|a| a.worker_id.unwrap()).collect::<Vec<_>>()
    };
    wait_until("the second one is checked too", || async { !on(second_gate).await.is_empty() }).await;
    assert_eq!(on(second_gate).await, ["w-02"]);
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for id in [&first, &second] {
        wait_until("both merge", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    // Where the second one landed first, the first is checked once more on the new main.
    let tries = w.ctx.store.gate_attempts(first_gate).await.unwrap();
    let begun = tries.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!(begun.worker_id.as_deref(), Some("w-01"));
    assert!(begun.ready_at.is_some(), "it went on to the end: {tries:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// One worker alone checks as many attempts at once as `gate_per_worker` says, no more, each in its
/// own checkout, and they land together.
#[tokio::test]
async fn one_worker_checks_as_many_attempts_at_once_as_it_may() {
    let checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }];
    let w = world_batch(4, 4, checks, None, vec![worker_cfg("w-01", 8, true)]).await;
    let settings = RunSettings { gate_per_worker: 2, ..(*w.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..w.ctx.clone() };
    let mut tasks = Vec::new();
    for name in ["a", "b", "c"] {
        let file = format!("{name}.txt");
        tasks.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("two checks run on the one worker", || async { w.fake.hold_waiting() >= 2 }).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(running.len(), 2, "the third waits for room: {running:?}");
    assert!(running.iter().all(|a| a.worker_id.as_deref() == Some("w-01")));
    assert_ne!(running[0].checkout_dir, running[1].checkout_dir);
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for (id, commit, _) in &tasks {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
        assert!(w.bare.contains(commit, &w.main()));
    }
    assert!(w.fake.max_in_check() <= 2, "never more than two at once on it: {}", w.fake.max_in_check());
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a project had four places, changes waited three quarters of an hour for one of them, and two of six
/// workers were half idle. Now one more is checked, and the next when what that costs has shown.
#[tokio::test]
async fn a_worker_with_room_checks_one_more_than_the_settings_say() {
    let checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }];
    let with = |id: &str, pressure| WorkerCfg { pressure, ..worker_cfg(id, 8, true) };
    let w = world_with(2, checks, None, vec![with("w-01", 90), with("w-02", 90)]).await;
    let settings = RunSettings { gate_per_worker: 3, ..(*w.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..w.ctx.clone() };
    let mut tasks = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let file = format!("{name}.txt");
        tasks.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("two run, as the settings say", || async { w.fake.hold_waiting() >= 2 }).await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(w.fake.hold_waiting(), 2, "both workers have enough to do");

    w.fake.workers.lock().unwrap()[1].pressure = 30;
    w.ctx.emit(RunEvent::Gate);
    wait_until("one more runs", || async { w.fake.hold_waiting() >= 3 }).await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(running.len(), 3, "and not all at once: {running:?}");
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for (id, ..) in &tasks {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Ten long checks shared six workers: each took three times as long, tests in them ran out of their
/// time, and the checks ran again. A check goes where processors are free, one at a time.
#[tokio::test]
async fn a_check_waits_for_free_processors() {
    let checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }];
    let with = |id: &str, pressure| WorkerCfg { pressure, ..worker_cfg(id, 8, true) };
    let w = world_with(8, checks, None, vec![with("w-01", 160), with("w-02", 60)]).await;
    let settings = RunSettings { gate_per_worker: 3, ..(*w.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..w.ctx.clone() };
    let mut tasks = Vec::new();
    for name in ["a", "b", "c"] {
        let file = format!("{name}.txt");
        tasks.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("a check runs", || async { w.fake.hold_waiting() >= 1 }).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(running.len(), 1, "what it takes does not show yet: {running:?}");
    // It turned out to need little, and the others are looked at again without an event.
    w.fake.workers.lock().unwrap()[1].pressure = 20;
    wait_until("all run on the free worker", || async { w.fake.hold_waiting() >= 3 }).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert!(running.iter().all(|a| a.worker_id.as_deref() == Some("w-02")), "{running:?}");
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for (id, ..) in &tasks {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

// ---- wave 2 audit fixes ---------------------------------------------------------------------------

#[tokio::test]
async fn parallel_panicked_attempt_task_is_superseded_not_wedged() {
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.fake.panic_next_check();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the panicked attempt is superseded", || async {
        w.ctx
            .store
            .gate_attempts(gate)
            .await
            .unwrap()
            .iter()
            .any(|a| a.attempt_no == 0 && a.state == AttemptState::Superseded)
    })
    .await;
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!((attempt.cause.as_str(), attempt.failures), ("infra", 1));
    assert!(w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().is_empty(), "the handle was retired");
    assert_eq!(w.task_state(&task).await, TaskState::Gate);
    assert_eq!(w.ctx.store.task(&task).await.unwrap().unwrap().data.send_backs, 0);
    // The gate keeps working: another entry runs while the first is in backoff.
    let (b, cb, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    wait_until("the next entry merges", || async { w.task_state(&b).await == TaskState::Merged }).await;
    assert!(w.bare.contains(&cb, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_final_cleanup_cleans_last_attempt_dirs_after_the_run_is_done() {
    // The default 60 s grace leaves the last attempt's fresh rows alone; only the final pass
    // after Settle::Done drains them, and no later run would ever revisit this run's rows.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the task merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    w.ctx.store.finish_run(w.run_id, None, "done").await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler finished").unwrap();
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().next().unwrap();
    assert!(attempt.dir_clean, "the final pass cleaned the last attempt despite the 60 s grace");
    let audit = format!("gate-audit/demo/{gate}.0");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &attempt.checkout_dir),
        "the attempt checkout was cleaned: {cleaned:?}"
    );
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &audit), "{cleaned:?}");
}

#[tokio::test]
async fn parallel_final_cleanup_cleans_the_settle_checkout_after_the_run_is_done() {
    let w = world_with(1, Vec::new(), Some("pytest -q"), vec![worker_cfg("w-01", 4, true)]).await;
    let ready = w.add_ready_task("a", &["a.txt"]).await;
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler settled").unwrap();
    let run = w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap();
    assert!(run.is_done(), "the settle check ran on main and declared the run done");
    let check: Value = serde_json::from_str(
        &w.ctx.store.meta(&format!("main_check.{}", w.run_id)).await.unwrap().expect("the check was stored"),
    )
    .unwrap();
    let dir = check["dir"].as_str().unwrap().to_owned();
    assert!(dir.starts_with("gate-main/demo/"), "{dir}");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, d)| worker == "w-01" && d == &dir),
        "the final settle checkout was cleaned at done: {cleaned:?} ({dir})"
    );
    let queue = w.ctx.store.meta(&format!("gate.dir_clean.{}", w.run_id)).await.unwrap().unwrap_or_default();
    assert!(queue.is_empty() || queue == "[]", "the settle cleanup queue is drained: {queue}");
}

#[tokio::test]
async fn parallel_final_cleanup_excludes_failed_rows_and_reaches_later_cleanable_ones() {
    // More than one final-cleanup page of terminal rows on a permanently failing worker, with a
    // cleanable row after them: excluding failed rows lets the final pass reach the healthy row.
    let w = world(1, vec![worker_cfg("w-bad", 4, true), worker_cfg("w-good", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let mut bad = Vec::new();
    for i in 0..64u32 {
        let no = w.ctx.store.gate_attempt_next_no(gate).await.unwrap();
        let dir = format!("gate-attempts/demo/bad{i}");
        let branch = format!("gate/{task}.{gate}.{no}.bad");
        let attempt = w
            .ctx
            .store
            .claim_gate_attempt(gate, no, 0, "w-bad", &dir, &branch, "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .unwrap();
        assert!(w.ctx.store.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        bad.push(attempt.id);
    }
    let no = w.ctx.store.gate_attempt_next_no(gate).await.unwrap();
    let healthy = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            no,
            0,
            "w-good",
            "gate-attempts/demo/healthy",
            &format!("gate/{task}.{gate}.{no}.good"),
            "fp",
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(healthy.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    w.ctx.store.gate_update(gate, GateState::Merged, &[], "", Some("done")).await.unwrap();
    w.ctx.store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
    assert!(matches!(w.ctx.store.finish_run(w.run_id, None, "done").await.unwrap(), andaime_store::RunEnd::Done(_)));
    w.fake.fail_clean("w-bad");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler settled and finished").unwrap();
    assert!(
        w.ctx.store.gate_attempt(healthy.id).await.unwrap().unwrap().dir_clean,
        "the later cleanable row is reached after the failing page"
    );
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, dir)| worker == "w-good" && dir == "gate-attempts/demo/healthy"),
        "{cleaned:?}"
    );
    for id in bad {
        assert!(!w.ctx.store.gate_attempt(id).await.unwrap().unwrap().dir_clean, "a failing row is never marked clean");
    }
}

#[tokio::test]
async fn parallel_cleanup_drains_older_runs_settle_queues_across_runs() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let ended = w.run_id;
    let middle = w.ctx.store.new_run("demo").await.unwrap().id;
    let active = w.ctx.store.new_run("demo").await.unwrap().id;
    w.ctx
        .store
        .set_meta(
            &format!("gate.dir_clean.{ended}"),
            &json!([{"worker": "w-01", "dir": "gate-main/demo/10.0.old", "at": 0}]).to_string(),
        )
        .await
        .unwrap();
    w.ctx
        .store
        .set_meta(
            &format!("gate.dir_clean.{middle}"),
            &json!([{"worker": "w-01", "dir": "gate-main/demo/11.0.old", "at": 0}]).to_string(),
        )
        .await
        .unwrap();
    let current = "gate-main/demo/12.0.current";
    w.ctx
        .store
        .set_meta(
            &format!("main_check.{active}"),
            &json!({"commit": "abc", "round": 0, "worker": "w-01", "branch": "gate/main.12.0.x", "dir": current})
                .to_string(),
        )
        .await
        .unwrap();
    w.ctx
        .store
        .set_meta(
            &format!("gate.dir_clean.{active}"),
            &json!([
                {"worker": "w-01", "dir": "gate-main/demo/12.0.old", "at": 0},
                {"worker": "w-01", "dir": current, "at": 0}
            ])
            .to_string(),
        )
        .await
        .unwrap();
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the older runs' settle queues are drained", || async {
        let q1 = w.ctx.store.meta(&format!("gate.dir_clean.{ended}")).await.unwrap().unwrap_or_default();
        let q2 = w.ctx.store.meta(&format!("gate.dir_clean.{middle}")).await.unwrap().unwrap_or_default();
        // A directory leaves its queue only after the worker removed it.
        let q3 = w.ctx.store.meta(&format!("gate.dir_clean.{active}")).await.unwrap().unwrap_or_default();
        let cleaned = w.fake.cleaned.lock().unwrap().clone();
        (q1.is_empty() || q1 == "[]")
            && (q2.is_empty() || q2 == "[]")
            && !q3.contains("gate-main/demo/12.0.old")
            && cleaned.iter().any(|(_, d)| d == "gate-main/demo/12.0.old")
    })
    .await;
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(cleaned.iter().any(|(w, d)| w == "w-01" && d == "gate-main/demo/10.0.old"), "{cleaned:?}");
    assert!(cleaned.iter().any(|(w, d)| w == "w-01" && d == "gate-main/demo/11.0.old"), "{cleaned:?}");
    assert!(!cleaned.iter().any(|(_, d)| d == current), "an open run's current settle checkout is kept: {cleaned:?}");
    let queue: Value = serde_json::from_str(
        &w.ctx.store.meta(&format!("gate.dir_clean.{active}")).await.unwrap().expect("active queue"),
    )
    .unwrap();
    let dirs: Vec<&str> = queue.as_array().unwrap().iter().filter_map(|i| i["dir"].as_str()).collect();
    assert!(dirs.contains(&current), "the open run's current dir stays queued: {dirs:?}");
    assert!(!dirs.contains(&"gate-main/demo/12.0.old"), "the stale active-run dir is cleaned: {dirs:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_cleanup_drains_older_runs_and_does_not_starve_behind_stuck_rows() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // An older run of the same project with 8 terminal attempts on an offline worker and one
    // terminal attempt on the healthy worker (newer, so a filled page would have starved it).
    let older = w.ctx.store.new_run("demo").await.unwrap();
    let ids = w
        .ctx
        .store
        .add_tasks(
            older.id,
            vec![NewTask {
                key: "old".into(),
                cluster: "build".into(),
                title: "old".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData::default(),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    let old_task = ids[0].clone();
    assert!(w.ctx.store.claim_task(&old_task, "builder-01", TaskData::default()).await.unwrap());
    let old_gate = w.ctx.store.gate_enter(older.id, &old_task).await.unwrap();
    for i in 0..8u32 {
        let no = w.ctx.store.gate_attempt_next_no(old_gate).await.unwrap();
        let dir = format!("gate-attempts/demo/stuck{i}");
        let branch = format!("gate/{old_task}.{old_gate}.{no}.old");
        let attempt = w
            .ctx
            .store
            .claim_gate_attempt(old_gate, no, 0, "w-gone", &dir, &branch, "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .unwrap();
        assert!(w.ctx.store.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    }
    let no = w.ctx.store.gate_attempt_next_no(old_gate).await.unwrap();
    let healthy_branch = format!("gate/{old_task}.{old_gate}.{no}.healthy");
    let healthy = w
        .ctx
        .store
        .claim_gate_attempt(
            old_gate,
            no,
            0,
            "w-01",
            "gate-attempts/demo/healthy",
            &healthy_branch,
            "fp",
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(healthy.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());

    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the healthy older-run row is cleaned", || async {
        w.ctx.store.gate_attempt(healthy.id).await.unwrap().unwrap().dir_clean
    })
    .await;
    let stuck = w.ctx.store.gate_attempts(old_gate).await.unwrap();
    assert!(stuck.iter().filter(|a| a.id != healthy.id).all(|a| !a.dir_clean), "offline rows wait for their worker");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == "gate-attempts/demo/healthy"), "{cleaned:?}");
    assert!(!cleaned.iter().any(|(_, dir)| dir.starts_with("gate-attempts/demo/stuck")), "{cleaned:?}");
    assert!(w.task_state(&task).await != TaskState::SentBack);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A failed check is run on main as well, to know whom to blame. A restart in the middle of that
/// goes on with it, and keeps what the attempt had found out.
#[tokio::test]
async fn a_restart_during_the_check_of_main_goes_on_with_it() {
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.fake.fail_task_from_attempt(&a, 0, "cargo build");
    let _hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs on main", || async { w.fake.hold_waiting() >= 1 }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    w.fake.clear_hold();
    let second = tokio::spawn(run_gate_with(fresh_ctx(&w), Arc::clone(&w.fake) as Arc<dyn GateExec>));
    wait_until("the task came back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    second.abort();
    let attempts = w.ctx.store.gate_attempts(ga).await.unwrap();
    assert_eq!(attempts.len(), 1, "no attempt was thrown away: {attempts:?}");
    assert_eq!((attempts[0].state, attempts[0].cause.as_str()), (AttemptState::SentBack, "check"));
}

#[tokio::test]
async fn parallel_restart_recovers_legacy_progress_and_post_cas_commit_books_only() {
    // Part 1: a legacy checking entry with GateProgress round 2 starts at attempt 3 with its
    // counters carried and the progress key removed.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.ctx.store.gate_update(gate, GateState::Checking, &[], "", None).await.unwrap();
    w.ctx
        .store
        .set_gate_progress(
            gate,
            &GateProgress { round: 2, failures: 1, moves: 2, audits: 1, ..GateProgress::default() },
        )
        .await
        .unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the legacy-progress entry merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let recovered = attempts.iter().find(|a| a.attempt_no == 3).expect("attempt number past the legacy round");
    assert_eq!(
        (recovered.state, recovered.failures, recovered.moves, recovered.external_moves, recovered.audits),
        (AttemptState::Merged, 1, 2, 2, 2),
        "counters carried from the legacy progress; the audit counter advances for the new audit"
    );
    assert!(recovered.checkout_dir.starts_with(&format!("gate-attempts/demo/{gate}.3.")), "{}", recovered.checkout_dir);
    assert!(w.fake.ran().iter().all(|c| c.id.starts_with(&format!("gate.{task}.{gate}.3."))), "new attempt's exec ids");
    assert_eq!(w.ctx.store.gate_progress(gate).await.unwrap(), None, "the legacy progress key is dropped");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Part 2: a legacy post-CAS row (commit_sha already on main, branch deleted) finalizes books
    // only: a synthetic merged attempt, no execs, no re-merge.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let branch = format!("gate/{task}.{gate}.1.old");
    let (_, merge_commit) = w.bare.merge(&format!("task/{task}"), &branch);
    w.bare.git(&["update-ref", "refs/heads/main", &merge_commit]);
    w.bare.git(&["branch", "-D", &format!("task/{task}")]);
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    w.ctx.store.gate_update(gate, GateState::Checking, &checks, "", Some(&merge_commit)).await.unwrap();
    let sample = TestCounts { passed: 5, failed: 0 };
    let verdict = MainTest {
        commit: merge_commit.clone(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    w.ctx
        .store
        .set_gate_progress(
            gate,
            &GateProgress {
                round: 1,
                branch: Some(branch.clone()),
                sample: Some(sample),
                main: Some(verdict),
                ..GateProgress::default()
            },
        )
        .await
        .unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the legacy merge books are written", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert!(w.fake.ran().is_empty(), "books-only recovery runs no exec: {:?}", w.fake.ran());
    assert_eq!(w.main(), merge_commit, "main did not move");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        (attempts[0].attempt_no, attempts[0].state, attempts[0].merged_sha.as_deref(), attempts[0].dir_clean),
        (2, AttemptState::Merged, Some(merge_commit.as_str()), true)
    );
    assert!(attempts[0].reason.contains("recovered legacy landing"), "{}", attempts[0].reason);
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Merged);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap().unwrap().commit, merge_commit);
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1);
    assert_eq!(w.ctx.store.gate_progress(gate).await.unwrap(), None);
    wait_until("the old legacy gate branch is deleted", || async { !w.has_branch(&branch) }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_legacy_recovery_error_does_not_fall_through_to_fill_slots() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let branch = format!("gate/{task}.{gate}.1.old");
    let (_, merge_commit) = w.bare.merge(&format!("task/{task}"), &branch);
    w.bare.git(&["update-ref", "refs/heads/main", &merge_commit]);
    w.bare.git(&["branch", "-D", &format!("task/{task}")]);
    w.ctx.store.gate_update(gate, GateState::Checking, &[], "", Some(&merge_commit)).await.unwrap();
    // The task is not in the gate, so the legacy books-only recovery refuses. The old
    // fall-through went on to fill_slots, saw the deleted task branch and sent the task back
    // ("was never pushed") although its commit is already on main.
    w.ctx.store.set_task_state(&task, TaskState::Paused, None).await.unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        w.task_state(&task).await,
        TaskState::Paused,
        "a legacy recovery error must not fall through to fill_slots in the same tick"
    );
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Checking);
    // Once the task is back in the gate, the retry finalizes the books on main without a re-merge.
    w.ctx.store.set_task_state(&task, TaskState::Gate, None).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("the legacy merge books", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert!(w.fake.ran().is_empty(), "books-only recovery runs no exec: {:?}", w.fake.ran());
    assert_eq!(w.main(), merge_commit);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_recovered_landing_finalizes_on_main_before_plan_and_branch_checks() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, task_commit, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let branch = format!("gate/{task}.{gate}.0.old");
    let dir = format!("gate-attempts/demo/{gate}.0.old");
    let (base, commit) = w.bare.merge(&format!("task/{task}"), &branch);
    w.bare.git(&["update-ref", "refs/heads/main", &commit]);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(gate, 0, 0, "w-01", &dir, &branch, &fp, &env_tag, AttemptCarry::default())
        .await
        .unwrap()
        .unwrap();
    let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_commit, &commit, &tree).await.unwrap());
    assert!(
        w.ctx
            .store
            .attempt_ready(attempt.id, &[], None, None, None, &andaime_store::AttemptTimings::default())
            .await
            .unwrap()
    );
    assert!(w.ctx.store.attempt_landing(attempt.id).await.unwrap());
    // The crash left the attempt landing with main already moved; the task and gate branches are
    // gone and the check plan changed since the claim.
    w.bare.git(&["branch", "-D", &format!("task/{task}")]);
    w.bare.git(&["branch", "-D", &branch]);
    let mut settings = (*w.ctx.settings).clone();
    settings.checks =
        vec![Check { name: "different".into(), command: "cargo test".into(), timeout_secs: 10, ..Check::default() }];
    let shutdown = CancellationToken::new();
    let ctx = RunCtx { settings: Arc::new(settings), shutdown: shutdown.clone(), ..w.ctx.clone() };
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("the recovered landing finalizes", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert!(w.fake.ran().is_empty(), "books only: no merge, check or re-verification ran: {:?}", w.fake.ran());
    assert_eq!(w.main(), commit, "main was not moved again");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts[0].state, AttemptState::Merged);
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Merged);
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_revoke_or_disconnect_is_worker_gone_not_send_back() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.fake.set_error_on_removed(true);
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs on w-01", || async { w.fake.hold_waiting() >= 1 }).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].worker_id.as_deref(), Some("w-01"));
    // The worker goes away mid-check and its erred result is classified as WorkerGone.
    w.fake.remove_worker("w-01");
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the entry merges on the remaining worker", || async { w.task_state(&task).await == TaskState::Merged })
        .await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let first = attempts.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!((first.state, first.cause.as_str(), first.failures), (AttemptState::Superseded, "worker_gone", 0));
    let second = attempts.iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!(second.state, AttemptState::Merged);
    assert_eq!(second.worker_id.as_deref(), Some("w-02"));
    assert_ne!(
        (first.checkout_dir.clone(), first.gate_branch.clone()),
        (second.checkout_dir.clone(), second.gate_branch.clone())
    );
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Merged, 0), "never sent back");
    assert!(
        w.fake
            .abandoned
            .lock()
            .unwrap()
            .iter()
            .any(|(worker, prefix)| worker == "w-01" && prefix.starts_with(&format!("gate.{task}.{gate}.0.")))
    );
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_exec_id_collision_or_payload_change_is_rejected() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let s = &w.ctx.store;
    s.create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 4, ttl: Duration::from_secs(600) })
        .await
        .unwrap();
    let mut workers = Vec::new();
    for name in ["a", "b"] {
        let req = Enrollment { token_id: "t1".into(), secret: "s".into(), name: name.into(), capabilities: json!({}) };
        let outcome = s.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
        let EnrollOutcome::Enrolled { worker_id, .. } = outcome else { panic!("enrolled") };
        workers.push(worker_id);
    }
    let (w1, w2) = (workers[0].clone(), workers[1].clone());
    let call = |worker: &str, input: Value, cwd: Option<&str>| NewExec {
        id: Some("gate.T-001.1.0.check0".into()),
        worker_id: worker.to_owned(),
        tool: "shell".into(),
        input,
        cwd: cwd.map(str::to_owned),
        timeout_secs: 60,
        requested_by: "gate".into(),
    };
    let build = json!({"command": "cargo build"});
    let dir = Some("gate-attempts/demo/1.0.a");
    let (row, created) = s.create_exec(call(&w1, build.clone(), dir)).await.unwrap();
    assert!(created);
    s.finish_exec(&row.id, &ToolOutput::ok("done"), 1).await.unwrap();
    let (same, created) = s.create_exec(call(&w1, build.clone(), dir)).await.unwrap();
    assert!(!created);
    assert_eq!(same.output, Some(ToolOutput::ok("done")), "the same call still finds its result");
    assert!(
        matches!(s.create_exec(call(&w2, build.clone(), dir)).await, Err(andaime_store::StoreError::Refused(_))),
        "the same id sent to another worker cannot return the old row"
    );
    assert!(
        matches!(
            s.create_exec(call(&w1, json!({"command": "cargo test"}), dir)).await,
            Err(andaime_store::StoreError::Refused(_))
        ),
        "the same id with another payload cannot return the old row"
    );
    assert!(
        matches!(
            s.create_exec(call(&w1, build, Some("gate-attempts/demo/1.0.b"))).await,
            Err(andaime_store::StoreError::Refused(_))
        ),
        "the same id with another cwd cannot return the old row"
    );
}

#[tokio::test]
async fn parallel_sibling_moves_never_hold_but_external_moves_do() {
    // Sibling part: B's carried counters already have 4 sibling moves; its next attempt loses
    // one more to A's landing. Sibling moves are not external, so B is not held and retries.
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    // Hold B's check on w-02 until A has landed, so the sibling-move accounting is deterministic.
    let hold = w.fake.set_worker_hold("w-02", "cargo build", 0);
    let (a, ca, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let task_b = w.ctx.store.task(&b).await.unwrap().unwrap();
    let fp_b = repo::plan_fingerprint(&w.ctx.settings, &task_b);
    let env_b = w.env_tag("w-02");
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gb,
            0,
            0,
            "w-02",
            "gate-attempts/demo/old-b",
            "gate/T-002.old",
            &fp_b,
            &env_b,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "main_moved_sibling", "old", 4, 0, 0).await.unwrap().is_some());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A landed while B is held in its check", || async { w.task_state(&a).await == TaskState::Merged }).await;
    assert_eq!(w.task_state(&b).await, TaskState::Gate, "B is still checked on the old base");
    assert!(w.fake.hold_waiting() >= 1, "B's check on w-02 is held");
    hold.permits.add_permits(1);
    wait_until("both tasks merge", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    let lost = attempts_b
        .iter()
        .find(|x| x.state == AttemptState::Superseded && x.id != old.id)
        .expect("B lost one attempt to A's sibling landing");
    assert_eq!(lost.cause, "main_moved_sibling");
    assert_eq!((lost.moves, lost.external_moves), (5, 0), "sibling moves never count external");
    assert_eq!(w.task_state(&b).await, TaskState::Merged, "B was not held at 5 sibling moves");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // External part: the carried 4 external moves plus one external move during the next check
    // reach HOLD_AFTER and hold the entry.
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "main_moved_external", "old", 4, 4, 0).await.unwrap().is_some());
    w.fake.move_main_on_next_checks(1);
    let before = w.main();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the entry is held at five external moves", || async {
        w.ctx.store.gate_row(gate).await.unwrap().unwrap().state == GateState::SentBack
    })
    .await;
    let entry = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
    assert!(entry.reason.contains("Main moved under the merge gate 5 times"), "{}", entry.reason);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Paused, 0));
    assert_ne!(w.main(), before, "main moved externally");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let last = attempts.iter().find(|a| a.attempt_no == 1).expect("the retried attempt");
    assert_eq!((last.state, last.moves, last.external_moves), (AttemptState::Superseded, 5, 5));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_audits_have_distinct_sessions_and_exec_prefixes() {
    let ready = Arc::new(Barrier::new(2));
    let w = world_full(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
        joint_audit_models(Arc::clone(&ready)),
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after their concurrent audits", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let prefixes: HashSet<String> = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "shell" && c.input["command"] == "pwd")
        .filter_map(|c| c.id.strip_suffix(".pwd").map(str::to_owned))
        .collect();
    assert!(
        prefixes.contains(&format!("gate.{a}.{ga}.0.audit1")),
        "each audit runs under its own entry-scoped prefix: {prefixes:?}"
    );
    assert!(prefixes.contains(&format!("gate.{b}.{gb}.0.audit1")), "{prefixes:?}");
    assert!(prefixes.len() >= 2, "the two concurrent audits kept distinct prefixes: {prefixes:?}");
    for (task, gate) in [(&a, ga), (&b, gb)] {
        let prefix = format!("gate.{task}.{gate}.0.audit1.pwd");
        assert_eq!(w.fake.ran().iter().filter(|c| c.id == prefix).count(), 1, "one pwd per audit: {prefix}");
    }
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main), "each verdict bound its own merge commit");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B is approved while its check still runs, and loses main to A. Its next attempt merges the
/// same change, so the approval stands and the auditor is not asked again.
#[tokio::test]
async fn an_approval_stands_for_the_next_attempt_of_the_same_change() {
    // Neither is approved before both are asked: A cannot land before B's audit has begun.
    let auditor = Arc::new(JointAuditProvider { ready: Arc::new(Barrier::new(2)), calls: AtomicUsize::new(0) });
    let w = world_full(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
        audit_models(Arc::clone(&auditor) as Arc<dyn Provider>),
    )
    .await;
    let hold = w.fake.set_worker_hold("w-02", "cargo build", 0);
    let (a, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A merges and B is audited in its slow check", || async {
        w.task_state(&a).await == TaskState::Merged
            && auditor.calls.load(Ordering::SeqCst) == 2
            && w.fake.hold_waiting() == 1
    })
    .await;
    hold.permits.add_permits(1);
    wait_until("B merges", || async { w.task_state(&b).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gb).await.unwrap();
    let lost = attempts.iter().find(|x| x.attempt_no == 0).unwrap();
    assert_eq!((lost.state, lost.cause.as_str()), (AttemptState::Superseded, "main_moved_sibling"));
    let merged = attempts.iter().find(|x| x.state == AttemptState::Merged).expect("a later attempt merged");
    let audit = merged.checks.iter().find(|c| c.name == "audit").expect("it shows its audit");
    assert_eq!((audit.state.as_str(), audit.cached), ("pass", true));
    assert_eq!(auditor.calls.load(Ordering::SeqCst), 2, "one audit for each change");
    assert!(w.bare.contains(&cb, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A commit without an attempt lands only on the very main its caller looked at, and never in a
/// paused run.
#[tokio::test]
async fn a_direct_landing_needs_the_main_its_caller_saw() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let control = GateControl::new();
    let seen = w.main();
    let docs = w.bare.commit_file("task/docs", &seen, "README.md", "read me\n");
    let more = w.bare.commit_file("task/more", &docs, "README.md", "read me again\n");
    w.ctx.store.set_run_paused(w.run_id, true).await.unwrap();
    assert!(!land_if_main_at(&w.ctx, &control, &docs, &seen).await.unwrap(), "the run is paused");
    assert_eq!(w.main(), seen);
    w.ctx.store.set_run_paused(w.run_id, false).await.unwrap();
    assert!(land_if_main_at(&w.ctx, &control, &docs, &seen).await.unwrap());
    assert_eq!(w.main(), docs);
    assert!(!land_if_main_at(&w.ctx, &control, &more, &seen).await.unwrap(), "main moved since");
    assert_eq!(w.main(), docs);
}

/// An attempt that loses main to such a commit lost it to its own run: that never counts toward
/// holding its entry, as a stranger's commit does.
#[tokio::test]
async fn a_direct_landing_counts_as_a_siblings() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let seen = w.main();
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs", || async { w.fake.hold_waiting() == 1 }).await;
    let docs = w.bare.commit_file("task/docs", &seen, "README.md", "read me\n");
    assert!(land_if_main_at(&w.ctx, &control, &docs, &seen).await.unwrap());
    hold.permits.add_permits(1);
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(ga).await.unwrap();
    let lost = attempts.iter().find(|x| x.attempt_no == 0).unwrap();
    assert_eq!((lost.cause.as_str(), lost.moves, lost.external_moves), ("main_moved_sibling", 1, 0));
    assert!(w.bare.contains(&ca, &w.main()) && w.bare.contains(&docs, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The gate loads only the open tasks. An entry of a task that closed meanwhile is not among
/// them, and must not be told that its task never existed.
#[tokio::test]
async fn an_entry_of_a_closed_task_is_not_sent_back_as_missing() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ctx.store.set_task_state(&a, TaskState::Merged, None).await.unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the other task merges", || async { w.task_state(&b).await == TaskState::Merged }).await;
    let entry = w.ctx.store.gate_row(ga).await.unwrap().unwrap();
    assert_ne!(entry.state, GateState::SentBack, "{}", entry.reason);
    assert_eq!(w.task_state(&a).await, TaskState::Merged);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B waits for A's lease. Its branch is read once and not at every pass while neither main nor
/// the branch is known to have moved; before B is claimed it is read again, so a branch that
/// went away costs no attempt.
#[tokio::test]
async fn a_waiting_branch_is_read_once_and_again_before_its_claim() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, _, _) = w.add_task("a", &["src/**"], "a.txt", "a\n", "").await;
    let hold = w.fake.set_repo_hold(&format!("task/{a}"), 0);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A merges its branch", || async { w.fake.repo_hold_waiting() == 1 }).await;
    let (b, _, gb) = w.add_task("b", &["src/**"], "b.txt", "b\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    // How many passes found B's lease taken.
    let looked = || {
        let skips = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).skips;
        skips.lease_overlap + skips.lease_overlap_merge_risk
    };
    wait_until("B waits for A's lease", || async { looked() >= 1 }).await;
    w.bare.git(&["update-ref", "-d", &format!("refs/heads/task/{b}")]);
    // The first pass may have begun before the branch went away; the ones after it did not.
    let before = looked();
    wait_until("the gate looks for work again", || async {
        w.ctx.emit(RunEvent::Gate);
        looked() >= before + 3
    })
    .await;
    assert_eq!(w.task_state(&b).await, TaskState::Gate, "the branch was not read again");
    // A fails, so main stays where B's branch was found good. A keeps its lease until a split
    // replaces it.
    w.fake.fail_task_from_attempt(&a, 0, "cargo build");
    hold.permits.add_permits(1);
    wait_until("A is sent back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    w.ctx.store.set_task_state(&a, TaskState::Replaced, None).await.unwrap();
    w.ctx.emit(RunEvent::Task { id: a.clone() });
    wait_until("B is sent back", || async { w.task_state(&b).await == TaskState::SentBack }).await;
    assert!(w.ctx.store.gate_attempts(gb).await.unwrap().is_empty(), "no attempt was spent on it");
    let reason = w.ctx.store.gate_reason(&b).await.unwrap().unwrap();
    assert!(reason.contains("was never pushed"), "{reason}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// No model is configured once the budget is back, so tasks merge on their checks alone.
struct SpentModels(AtomicBool);

impl Models for SpentModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        if self.0.load(Ordering::SeqCst) {
            return Err(Unavailable::OverBudget { provider: "control".into() });
        }
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

/// While the audit model's budget is spent no attempt is claimed; nothing tells the gate when it
/// is back, so its next maintenance pass finds out.
#[tokio::test]
async fn no_attempt_is_claimed_while_the_audit_model_is_away() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let models = Arc::new(SpentModels(AtomicBool::new(true)));
    let ctx = RunCtx { models: Arc::clone(&models) as Arc<dyn Models>, ..w.ctx.clone() };
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, Some(Duration::from_millis(500)), None);
    let told = || async {
        let events = w.ctx.store.recent_events(50).await.unwrap();
        events.iter().filter(|e| e.title.contains("waits for an audit model")).count()
    };
    wait_until("the gate says that it waits", || async { told().await >= 1 }).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(told().await, 1, "it says so once");
    assert!(w.ctx.store.gate_attempts(ga).await.unwrap().is_empty(), "no attempt keeps a worker");
    models.0.store(false, Ordering::SeqCst);
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The worker does not take the path for a gate checkout. It never will, so it is asked once and
/// the row leaves the queue.
#[tokio::test]
async fn a_directory_the_worker_refuses_to_clean_is_asked_for_once() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    w.fake.clean_refused.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    wait_until("the attempt's row leaves the queue", || async {
        w.ctx.store.gate_attempts(ga).await.unwrap().iter().all(|x| x.dir_clean)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let asked = w.fake.clean_asked.lock().unwrap().clone();
    let once: HashSet<&String> = asked.iter().collect();
    assert!(once.len() >= 2, "the attempt's directory and the old gate checkout: {asked:?}");
    assert_eq!(asked.len(), once.len(), "each path was asked for once: {asked:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_duplicate_retry_is_at_most_once() {
    let w = world_with(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (task, commit, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "pytest -q").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let (env1, env2) = (w.env_tag("w-01"), w.env_tag("w-02"));
    let (r1, r2) = tokio::join!(
        w.ctx.store.claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/dup1",
            "gate/T-001.dup1",
            &fp,
            &env1,
            AttemptCarry::default(),
        ),
        w.ctx.store.claim_gate_attempt(
            gate,
            0,
            0,
            "w-02",
            "gate-attempts/demo/dup2",
            "gate/T-001.dup2",
            &fp,
            &env2,
            AttemptCarry::default(),
        )
    );
    let winners: Vec<_> = [r1.unwrap(), r2.unwrap()].into_iter().flatten().collect();
    assert_eq!(winners.len(), 1, "two concurrent claims yield one active attempt");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the task merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 1, "one attempt row: {attempts:?}");
    assert_eq!(attempts[0].state, AttemptState::Merged);
    let branch = format!("task/{task}");
    let merges: Vec<ExecCall> = w
        .fake
        .ran()
        .into_iter()
        .filter(|c| {
            c.tool == "repo" && c.input["action"] == "merge" && c.input["branch"].as_str() == Some(branch.as_str())
        })
        .collect();
    assert_eq!(merges.len(), 1, "one merge: {merges:?}");
    assert!(w.bare.contains(&commit, &w.main()));
    wait_until("the merged event", || async {
        let events = w.ctx.store.recent_events(50).await.unwrap();
        events.iter().any(|e| e.kind == "gate" && e.subject == task && e.title.contains(" merged"))
    })
    .await;
    let events = w.ctx.store.recent_events(50).await.unwrap();
    let merged_events =
        events.iter().filter(|e| e.kind == "gate" && e.subject == task && e.title.contains(" merged")).count();
    assert_eq!(merged_events, 1, "one merged event: {events:?}");
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one test sample");
    // A retry with the same worker and exec id returns the journaled result without running again.
    let before = w.fake.ran().len();
    let again = w.fake.exec(merges[0].clone(), &CancellationToken::new()).await.unwrap();
    assert!(again.content.contains("merged"), "{}", again.content);
    assert_eq!(w.fake.ran().len(), before, "at most once: the repeated id was answered from the journal");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_task_transition_during_check_is_rejected_at_terminal_write() {
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // The strict unmerged write refuses when the task moved, writing nothing.
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let pre = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/pre",
            "gate/T-001.pre",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    w.ctx.store.set_task_state(&task, TaskState::Paused, None).await.unwrap();
    assert!(
        !w.ctx
            .store
            .gate_attempt_unmerged(
                pre.id,
                gate,
                &task,
                AttemptEnd::SentBack,
                None,
                "check",
                "failed",
                &TaskData::default()
            )
            .await
            .unwrap()
    );
    assert_eq!(w.ctx.store.gate_attempt(pre.id).await.unwrap().unwrap().state, AttemptState::Running);
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(w.task_state(&task).await, TaskState::Paused, "the task is not overwritten");
    assert!(w.ctx.store.attempt_supersede(pre.id, "test_cleanup", "cleanup", 0, 0, 0).await.unwrap().is_some());
    w.ctx.store.set_task_state(&task, TaskState::Gate, None).await.unwrap();

    // The merged path through the scheduler supersedes (never moves main) when the task moves
    // while the check runs.
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check is running", || async { w.fake.hold_waiting() >= 1 }).await;
    let main_before = w.main();
    w.ctx.store.set_task_state(&task, TaskState::Paused, None).await.unwrap();
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the attempt is superseded instead of merged", || async {
        w.ctx
            .store
            .gate_attempts(gate)
            .await
            .unwrap()
            .iter()
            .any(|a| a.attempt_no == 1 && a.state == AttemptState::Superseded)
    })
    .await;
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!(attempt.cause, "invalid_state");
    assert_eq!(w.main(), main_before, "main never moved");
    assert_eq!(w.task_state(&task).await, TaskState::Paused, "the moved task is not overwritten to merged");
    assert_eq!(w.ctx.store.task(&task).await.unwrap().unwrap().data.send_backs, 0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_headroom_caps_and_backpressures_admission() {
    // Capacity 2, project done-test differs (call width 2) and ready work reserves one slot:
    // needed = 3 > 2, so the gate admits nothing and never sends the task back.
    let w = world_with(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 2, true)],
    )
    .await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "cargo test").await;
    let ready = w.add_ready_task("ready", &["r.txt"]).await;
    w.add_idle_agent("builder-01", "build", "w-01").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    // Wait for the scheduler to actually run a selection pass and record the headroom skip
    // instead of sleeping: the assertion cannot pass vacuously under load.
    wait_until("the headroom skip is recorded", || async {
        metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).skips.headroom >= 1
    })
    .await;
    assert!(
        w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().is_empty(),
        "reserve + call width do not fit the worker"
    );
    let t = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 0), "waiting does not send a task back");
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("the entry runs once the ready work is gone", || async {
        w.task_state(&task).await == TaskState::Merged
    })
    .await;
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Capacity 1 with width 1 and ready work: nothing admits until the ready task finishes.
    let w = world_with(
        1,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 1, true)],
    )
    .await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "pytest -q").await;
    let ready = w.add_ready_task("ready", &["r.txt"]).await;
    w.add_idle_agent("builder-01", "build", "w-01").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the serial headroom skip is recorded", || async {
        metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).skips.headroom >= 1
    })
    .await;
    assert!(w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().is_empty());
    assert_eq!(w.task_state(&task).await, TaskState::Gate);
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("the entry runs once the ready work is gone", || async {
        w.task_state(&task).await == TaskState::Merged
    })
    .await;
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_ready_task_blocked_by_gate_lease_does_not_deadlock_a_one_slot_worker() {
    let w = world_with(1, Vec::new(), None, vec![worker_cfg("w-01", 1, true)]).await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // The ready task overlaps the gate entry's lease, so dispatch cannot run it until the entry
    // merges; reserving a slot for it would deadlock a one-slot worker forever.
    let ready = w.add_ready_task("blocked", &["a.txt"]).await;
    w.add_idle_agent("builder-01", "build", "w-01").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the gate entry merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert_eq!(w.task_state(&ready).await, TaskState::Ready, "the overlapping ready task waits for the lease");
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_rejection_or_enospc_is_infra_not_send_back() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    // Four earlier non-task failures were carried by the previous attempt: this one reaches
    // HOLD_AFTER, so the entry is held with the reason and no send-back is charged.
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "infra", "old", 0, 0, 4).await.unwrap().is_some());
    let before = w.main();
    w.fake.set_disk_error(true);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the entry is held after HOLD_AFTER infrastructure failures", || async {
        w.ctx.store.gate_row(gate).await.unwrap().unwrap().state == GateState::SentBack
    })
    .await;
    let entry = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
    assert!(entry.reason.contains("No space left"), "the reason names the fault: {}", entry.reason);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Paused, 0), "infra is never charged");
    assert_eq!(w.main(), before, "the merge never landed");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let last = attempts.iter().find(|a| a.attempt_no == 1).expect("the retried attempt");
    assert_eq!((last.state, last.cause.as_str(), last.failures), (AttemptState::Superseded, "infra", 5));
    assert!(last.reason.contains("No space left"), "{}", last.reason);
    // The event and the count come after the entry's end is written.
    wait_until("the hold is told", || async {
        w.ctx.store.recent_events(50).await.unwrap().iter().any(|e| e.title.contains("held by the gate"))
    })
    .await;
    let held = || metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    wait_until("the hold is counted", || async { held().failures_by_class.get("worker_infra").copied() == Some(1) })
        .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_lease_released_only_after_terminal_task_write() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let other = w.add_ready_task("b", &["a.txt"]).await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check is running", || async { w.fake.hold_waiting() >= 1 }).await;
    let tasks = w.ctx.store.tasks(w.run_id).await.unwrap();
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id: w.run_id,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some("w-01".into()),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: Value::Null,
        origin: andaime_store::AgentOrigin::Configured,
    };
    let online: HashSet<String> = ["w-01".to_owned()].into();
    assert_eq!(w.task_state(&task).await, TaskState::Gate, "the task is in the gate while it checks");
    let picks = assign(
        &tasks,
        std::slice::from_ref(&agent),
        &online,
        &HashSet::new(),
        &HashSet::new(),
        andaime_store::LeasePolicy::Legacy,
    );
    assert!(
        !picks.iter().any(|p| p.task == other),
        "an overlapping ready task is not dispatched while the gate entry holds its lease: {picks:?}"
    );
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the task merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let tasks = w.ctx.store.tasks(w.run_id).await.unwrap();
    let picks = assign(&tasks, &[agent], &online, &HashSet::new(), &HashSet::new(), andaime_store::LeasePolicy::Legacy);
    assert!(picks.iter().any(|p| p.task == other), "the lease is released after the terminal task write: {picks:?}");
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_kill_switch_lets_active_attempts_finish_and_drains_new_claims() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both attempts run concurrently", || async { w.fake.hold_waiting() >= 2 }).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(active.len(), 2);
    let branches: Vec<String> = active.iter().map(|x| x.gate_branch.clone()).collect();
    for branch in &branches {
        assert!(w.has_branch(branch), "{branch} exists before the switch");
    }
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let (d, _, gd) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    w.ctx.store.set_gate_parallel_off(w.run_id, true).await.unwrap();
    for branch in &branches {
        assert!(w.has_branch(branch), "{branch} is not deleted by the kill switch");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(active.len(), 2, "no new claim is made while the two active attempts hold the cap");
    assert!(active.iter().all(|x| x.gate_id != gc && x.gate_id != gd));
    // Releasing the checks lets the two active attempts finish without cancellation. A delay
    // makes an overlapping check of the next entries visible in `max_in_check`.
    w.fake.set_delay(120);
    hold.permits.add_permits(2);
    wait_until("both active attempts merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    for attempts in [&attempts_a, &attempts_b] {
        assert!(
            attempts.iter().all(|x| x.state == AttemptState::Merged
                || (x.state == AttemptState::Superseded && x.cause == "main_moved_sibling")),
            "the active attempts were not cancelled by the switch: {attempts:?}"
        );
        assert!(attempts.iter().any(|x| x.state == AttemptState::Merged), "{attempts:?}");
    }
    assert!(w.bare.contains(&ca, &w.main()) && w.bare.contains(&cb, &w.main()));
    // New entries now run one at a time under the switch.
    w.fake.reset_max_in_check();
    wait_until("c and d merge serially", || async {
        w.task_state(&c).await == TaskState::Merged && w.task_state(&d).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "the switch serialized the new claims");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn settle_rechecks_pause_after_the_checkout_and_before_the_done_test() {
    let w = world_with(1, Vec::new(), Some("pytest -q"), vec![worker_cfg("w-01", 4, true)]).await;
    let ready = w.add_ready_task("a", &["a.txt"]).await;
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    let hold = w.fake.set_repo_hold(MAIN, 0);
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    let store = w.ctx.store.clone();
    let run_id = w.run_id;
    let settling = tokio::spawn(async move { gate.settle().await });
    wait_until("the settle checkout waits", || async { w.fake.repo_hold_waiting() >= 1 }).await;
    store.set_run_paused(run_id, true).await.unwrap();
    w.fake.clear_repo_hold();
    hold.permits.add_permits(1);
    let out = tokio::time::timeout(Duration::from_secs(60), settling).await.unwrap().unwrap().unwrap();
    assert_eq!(out, Settle::Idle, "a pause recorded during the checkout stops the settle round");
    assert!(!w.fake.ran_commands().iter().any(|c| c == "pytest -q"), "the done-test never started while paused");
    assert!(!w.ctx.store.run_by_id(run_id).await.unwrap().unwrap().is_done());
    // Resuming reuses the stored round and its journaled checkout, then runs the done-test.
    w.ctx.store.set_run_paused(run_id, false).await.unwrap();
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    let check: Value =
        serde_json::from_str(&w.ctx.store.meta(&format!("main_check.{run_id}")).await.unwrap().expect("stored check"))
            .unwrap();
    let dir = check["dir"].as_str().unwrap().to_owned();
    assert!(
        w.fake
            .ran()
            .iter()
            .any(|c| c.tool == "shell" && c.input["command"] == "pytest -q" && c.cwd.as_deref() == Some(dir.as_str())),
        "the done-test ran in the stored settle checkout"
    );
}

// ---- batches ------------------------------------------------------------------------------

/// Builds a batch row over already-ready member attempts and takes it through the real
/// construction chain (begin_step, bare merges, record_step, checks, ready) in the store.
async fn prepare_batch(w: &World, members: &[(String, i64, i64)]) -> (GateBatchRow, Vec<GateBatchEntryRow>, String) {
    let base = w.main();
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let entries: Vec<NewGateBatchEntry> = members
        .iter()
        .enumerate()
        .map(|(rank, (task, gate, attempt))| NewGateBatchEntry {
            gate_id: *gate,
            attempt_id: *attempt,
            task_id: task.clone(),
            rank: u32::try_from(rank).unwrap(),
        })
        .collect();
    let ulid = repo::new_ulid();
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.run_id, &base, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries)
        .await
        .unwrap()
        .expect("batch");
    let sorted = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    let mut prev_branch = String::new();
    let mut prev_commit = base.clone();
    for (i, entry) in sorted.iter().enumerate() {
        let step_branch = repo::batch_step_branch(batch.id, i);
        assert!(w.ctx.store.gate_batch_begin_step(batch.id, u32::try_from(i).unwrap(), &step_branch).await.unwrap());
        let task = w.ctx.store.task(&entry.task_id).await.unwrap().unwrap();
        let branch = repo::task_branch(&task);
        let into = if i == 0 { MAIN } else { prev_branch.as_str() };
        let (_, commit) = w.bare.merge_into(&branch, into, &step_branch);
        let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
        assert!(
            w.ctx
                .store
                .gate_batch_record_step(batch.id, u32::try_from(i).unwrap(), &commit, &step_branch, &tree, "w-01")
                .await
                .unwrap()
        );
        prev_branch = step_branch;
        prev_commit = commit;
    }
    let tree = w.bare.rev(&format!("{prev_commit}^{{tree}}"));
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    assert!(w.ctx.store.gate_batch_begin_checks(batch.id, &checks).await.unwrap());
    let sample = TestCounts { passed: 5, failed: 0 };
    let verdict = MainTest {
        commit: prev_commit.clone(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    assert!(
        w.ctx
            .store
            .gate_batch_ready(batch.id, &checks, &tree, Some(sample), Some(&verdict), &BatchTimings::default())
            .await
            .unwrap()
    );
    let batch_row = w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap();
    (batch_row, sorted, prev_commit)
}

static BATCH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn build_check() -> GateCheck {
    GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }
}

#[tokio::test]
async fn batch_lands_disjoint_ready_entries_in_one_cas_and_atomic_books() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        4,
        3,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true), worker_cfg("w-03", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "cargo test").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "cargo test").await;
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "cargo test").await;
    let dep = w.add_dependent_task("dep", &a).await;
    let task_heads: Vec<String> = [&a, &b, &c].iter().map(|t| w.bare.rev(&format!("refs/heads/task/{t}"))).collect();
    let checks = vec![build_check()];
    let tests = Some(TestCounts { passed: 5, failed: 0 });
    let (att_a, base, merged_a, tree_a) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", checks.clone(), tests, 1).await;
    let (att_b, _, merged_b, tree_b) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", checks.clone(), tests, 1).await;
    let (att_c, _, merged_c, tree_c) = w.manual_ready_attempt(gc, &c, 0, 2, "w-03", checks.clone(), tests, 1).await;
    w.bare.commit_on(MAIN, &base, "someone else's merge");
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the batch merges all three tasks", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
            && {
                let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
                snapshot.batches_landed == 1 && snapshot.cas_wins == 1
            }
    })
    .await;
    let batches = w.batches().await;
    assert_eq!(batches.len(), 1, "{batches:?}");
    let batch = &batches[0];
    let main = w.main();
    assert_eq!(batch.state, BatchState::Merged);
    assert_eq!((batch.step, batch.head_sha.as_deref()), (3, Some(main.as_str())));
    assert_ne!(main, base);
    for head in &task_heads {
        assert!(w.bare.contains(head, &main), "task head {head} is on main");
    }
    for merged in [&merged_a, &merged_b, &merged_c] {
        assert_ne!(merged.as_str(), base.as_str());
    }
    let entries = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    assert_eq!(
        entries.iter().map(|e| e.task_id.as_str()).collect::<Vec<_>>(),
        [a.as_str(), b.as_str(), c.as_str()],
        "members stay in rank order"
    );
    let main_tree = w.bare.rev(&format!("{main}^{{tree}}"));
    assert_eq!(batch.tree_sha.as_deref(), Some(main_tree.as_str()));
    assert_eq!(batch.binding.mode, "separate");
    assert_eq!(batch.binding.checks_commit_sha.as_deref(), Some(main.as_str()));
    assert_eq!(batch.binding.checks_tree_sha.as_deref(), Some(main_tree.as_str()));
    for (gate, attempt, merged, tree) in
        [(ga, &att_a, &merged_a, &tree_a), (gb, &att_b, &merged_b, &tree_b), (gc, &att_c, &merged_c, &tree_c)]
    {
        let row = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
        assert_eq!(row.state, GateState::Merged);
        assert_eq!(row.commit_sha.as_deref(), Some(main.as_str()), "the gate row records the landed batch head");
        assert_eq!(row.checks_commit_sha.as_deref(), Some(merged.as_str()), "verdict commit binding kept");
        assert_eq!(row.checks_tree_sha.as_deref(), Some(tree.as_str()), "verdict tree binding kept");
        assert_eq!(row.checks, checks, "per-entry checks stay on the gate row");
        let stored = w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(stored.state, AttemptState::Merged);
        assert_eq!(
            (stored.merged_sha.as_deref(), stored.tree_sha.as_deref()),
            (Some(merged.as_str()), Some(tree.as_str())),
            "the attempt keeps its individually checked candidate"
        );
        let entry = entries.iter().find(|e| e.gate_id == gate).unwrap();
        assert_eq!(
            (entry.attempt_merged_sha.as_str(), entry.attempt_tree_sha.as_str()),
            (merged.as_str(), tree.as_str())
        );
        assert_eq!(entry.task_tests, tests);
        assert_eq!(entry.audits, 1);
    }
    assert_ne!(tree_a, main_tree, "the member's checked tree differs from the combined batch tree");
    assert_eq!(w.ctx.store.task(&a).await.unwrap().unwrap().data.tests, tests);
    assert_eq!(w.task_state(&dep).await, TaskState::Ready, "dependents become ready in the merge transaction");
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one sample for the batch landing");
    let verdict = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main verdict");
    assert_eq!(verdict.commit, main, "the batch verdict binds to the landed commit");
    assert!(verdict.passed);
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!(snapshot.batches_started, 1);
    assert_eq!(snapshot.batches_landed, 1);
    assert_eq!(snapshot.batch_tasks_landed, 3);
    assert_eq!(snapshot.batches_failed, 0);
    assert_eq!(snapshot.cas_wins, 1, "one CAS moved main to the batch head");
    assert_eq!(snapshot.cas_losses_sibling + snapshot.cas_losses_external, 0);
    let ran = w.fake.ran();
    let batch_merges: Vec<&ExecCall> = ran
        .iter()
        .filter(|c| {
            c.tool == "repo" && c.input["action"] == "merge" && c.id.starts_with(&format!("batch.{}.merge", batch.id))
        })
        .collect();
    assert_eq!(
        batch_merges.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
        [
            format!("batch.{}.merge0", batch.id),
            format!("batch.{}.merge1", batch.id),
            format!("batch.{}.merge2", batch.id),
        ],
        "the steps merge in rank order"
    );
    let batch_shells: Vec<&ExecCall> = ran
        .iter()
        .filter(|c| c.tool == "shell" && c.cwd.as_deref().is_some_and(|d| d.starts_with("gate-batches/")))
        .collect();
    let commands: Vec<&str> = batch_shells.iter().filter_map(|c| c.input["command"].as_str()).collect();
    assert_eq!(commands.iter().filter(|c| **c == "cargo build").count(), 1, "project checks run once");
    assert_eq!(commands.iter().filter(|c| **c == "pytest -q").count(), 1, "project done-test runs once");
    assert_eq!(
        commands.iter().filter(|c| **c == "cargo test").count(),
        0,
        "task done-tests are not rerun in the batch"
    );
    assert!(batch_shells.iter().all(|c| c.id.starts_with(&format!("batch.{}.", batch.id))));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    wait_until("terminal gate and batch branches are deleted", || async { w.gate_branches() == "" }).await;
}

#[tokio::test]
async fn batch_size_one_is_identical_to_phase_one() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        1,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let joined = tokio::time::timeout(Duration::from_secs(240), handle).await.expect("the scheduler settled");
    joined.unwrap();
    assert!(w.batches().await.is_empty(), "batch_size = 1 creates no batch rows");
    assert!(w.fake.ran().iter().all(|c| !c.id.starts_with("batch.")), "batch_size = 1 runs no batch execs");
    assert_eq!(w.task_state(&a).await, TaskState::Merged);
    assert_eq!(w.task_state(&b).await, TaskState::Merged);
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!(
        (snapshot.batches_started, snapshot.batches_landed, snapshot.batches_failed, snapshot.batches_superseded),
        (0, 0, 0, 0)
    );
    assert!(snapshot.attempts_merged >= 2);
    assert!(snapshot.cas_wins >= 1);
}

#[tokio::test]
async fn one_ready_on_the_main_it_was_built_on_lands_without_another_check() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (att_a, _base, merged_a, _tree) =
        w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("it merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    assert!(w.batches().await.is_empty());
    assert!(w.fake.ran_commands().is_empty(), "nothing is checked again");
    assert_eq!(w.ctx.store.gate_attempt(att_a.id).await.unwrap().unwrap().state, AttemptState::Merged);
    assert_eq!(w.main(), merged_a);
    assert_eq!(w.ctx.store.gate_row(ga).await.unwrap().unwrap().commit_sha.as_deref(), Some(merged_a.as_str()));
    assert_eq!(metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).batches_started, 0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A passed on an older main than B. B lands as it is, and A is checked once more on top of it,
/// alone: its own checks are not run again.
#[tokio::test]
async fn an_attempt_on_an_older_main_is_checked_once_more_and_starts_no_other() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let external = w.ready_on_an_older_main(&[(&a, ga)]).await;
    let (_, new_base, merged_b, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    assert_eq!(new_base, external);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a.clone()])]);
    assert_eq!(w.batches().await[0].base_sha, merged_b, "B landed first, with the merge that was checked");
    assert_eq!(w.fake.ran_commands(), ["cargo build"], "one check, for the batch");
    for gate in [ga, gb] {
        assert_eq!(w.only_attempt(gate).await.state, AttemptState::Merged);
    }
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.cas_wins, snapshot.cas_losses_external, snapshot.cas_losses_sibling), (2, 0, 0));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A group passed together and landed, so main is as the group was: a task that fails after that is
/// at fault, and main is not tested to know it.
#[tokio::test]
async fn a_main_that_a_group_landed_on_is_known_to_pass() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a, b])]);
    let (c, ..) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    w.fake.fail_task_from_attempt(&c, 0, "cargo build");
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("C is sent back", || async { w.task_state(&c).await == TaskState::SentBack }).await;
    assert!(!w.fake.ran().iter().any(is_on_main), "main was not tested by itself");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Main itself fails a test, and so does every change. Seen live: next to nothing landed for hours. Now
/// main is asked once, then what is no worse than main lands, and only what repairs the test has to pass
/// it. A change that breaks another test goes back as ever.
#[tokio::test]
async fn what_main_fails_too_holds_nobody_up_but_its_repair() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 1, vec![build], None, workers).await;
    let test = "FAIL: tests/test_speed.py (exit 1)";
    *w.fake.failure.lock().unwrap() = format!("{test}\n  AssertionError: both lanes together took 71 seconds");
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let on_main = || w.fake.ran().iter().filter(|c| c.tool == "shell" && is_on_main(c)).count();
    for (n, file) in ["a.txt", "b.txt", "c.txt"].into_iter().enumerate() {
        let (task, ..) = w.add_task(file, &[file], file, "x\n", "").await;
        w.ctx.emit(RunEvent::Gate);
        wait_until("it lands", || async { w.task_state(&task).await == TaskState::Merged }).await;
        assert_eq!((w.send_backs(&task).await, on_main()), (0, 1), "main is asked once: {n}");
    }
    let events = w.batch_events().await;
    assert!(events.iter().any(|e| e.title == "Only tests failed that main fails too"), "{events:?}");
    assert!(!events.iter().any(|e| e.title == "gate.baseline_red_main"), "{events:?}");

    // The task that is to repair it does not get by with that.
    let (repair, ..) = w.add_task("r.txt", &["r.txt"], "r.txt", "x\n", "").await;
    let key = format!("chance.{}", w.ctx.settings.project);
    let mut book: Value = serde_json::from_str(&w.ctx.store.meta(&key).await.unwrap().unwrap()).unwrap();
    let known = book.as_object_mut().unwrap().values_mut().next().unwrap();
    assert!(known["red"].is_object(), "{known}");
    known["repair"] = json!({"task": repair, "since": andaime_store::now_ms()});
    w.ctx.store.set_meta(&key, &book.to_string()).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("it goes back", || async { w.task_state(&repair).await == TaskState::SentBack }).await;
    let reason = w.ctx.store.gate_reason(&repair).await.unwrap().unwrap();
    assert!(reason.contains("these are tests your task is to repair"), "{reason}");

    // A failure that main does not have is the change's.
    w.fake.failing.lock().unwrap().clear();
    *w.fake.failure.lock().unwrap() = "FAIL: tests/test_menu.py (exit 1)\n  AssertionError: no menu".into();
    let (bad, ..) = w.add_task("d.txt", &["d.txt"], "d.txt", "x\n", "").await;
    w.fake.fail_task_from_attempt(&bad, 0, "cargo build");
    w.ctx.emit(RunEvent::Gate);
    wait_until("it goes back too", || async { w.task_state(&bad).await == TaskState::SentBack }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a repair of what main fails did not help, and the two changes in its group waited with it for a
/// better main. Now the repair is parted off, and they land.
#[tokio::test]
async fn a_repair_that_does_not_help_goes_back_and_its_group_lands() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02", "w-03"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 3, vec![build], None, workers).await;
    *w.fake.failure.lock().unwrap() =
        "FAIL: tests/test_speed.py (exit 1)\n  AssertionError: both lanes together took 71 seconds".into();
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let now = andaime_store::now_ms();
    let red = json!({"since": now, "check": "build", "said": "", "passes": 0});
    let known = json!({"passed": 0, "failed": 0, "at": now, "told": now, "said": "", "ways": [], "excused": 0,
        "repair": {"task": b, "since": now}, "repairs": 1, "mended": 0, "red": red});
    let book = json!({"FAIL: tests/test_speed.py (exit #)": known});
    w.ctx.store.set_meta(&format!("chance.{}", w.ctx.settings.project), &book.to_string()).await.unwrap();
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb), (&c, gc)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the others land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    wait_until("the repair goes back", || async { w.task_state(&b).await == TaskState::SentBack }).await;
    let first = &w.batches_of().await[0];
    assert_eq!(first, &(BatchState::Failed, vec![a.clone(), b.clone(), c.clone()]));
    assert!(w.batches_of().await.contains(&(BatchState::Merged, vec![a, c])), "{:?}", w.batches_of().await);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The same for a group: it lands, though the check of all its work together fails.
#[tokio::test]
async fn a_batch_that_is_no_worse_than_main_lands() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(4).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    // One of its tests misses a program: the check ran all the same.
    *w.fake.failure.lock().unwrap() =
        "FAIL: tests/test_speed.py (exit 1)\n  sh: 1: tsc: not found\n  AssertionError: both lanes took 71 seconds"
            .into();
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batches = w.batches().await;
    let check = &batches[0].checks[0];
    assert!(check.state == "pass" && check.detail.contains("Passed but for tests that main fails too"), "{check:?}");
    for task in &tasks {
        assert_eq!(w.send_backs(task).await, 0);
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a test of main failed on one case beside all the others and on another one by itself, and main is asked
/// for its file alone. So nine groups in two hours waited for another main, though nothing of theirs was wrong. Now main
/// runs all of the check, once, and tells what it is: something of main's own, or of the change.
#[tokio::test]
async fn where_a_file_fails_in_another_way_by_itself_main_runs_all_of_the_check_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let all = "cargo build $CHECK_ONLY";
    let said = |case: &str, why: &str| {
        format!("FAIL: test_lanes.py (exit 1)\n  FAIL: {case} (test_lanes.Lanes.{case})\n  AssertionError: {why}")
    };
    for mains in [true, false] {
        let build = Check { name: "build".into(), command: all.into(), timeout_secs: 600, ..Check::default() };
        let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
        let w = world_batch(2, 2, vec![build], None, workers).await;
        w.bare.commit_file(MAIN, &w.main(), "test_lanes.py", "pass\n");
        w.fake.own_checkouts.store(true, Ordering::SeqCst);
        w.bare.commit_file(MAIN, &w.main(), "test_race.py", "pass\n");
        // A test that fails by chance beside it passes the second time, and that is noted.
        let race = "\nFAIL: test_race.py (exit 1)\n  AssertionError: the port was taken";
        *w.fake.failure.lock().unwrap() = said("test_cold", "the cold lane built nothing") + race;
        *w.fake.fails_alone.lock().unwrap() = Some(said("test_shared", "unknown names were asked for"));
        let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
        let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
        w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
        if mains {
            w.fake.failing.lock().unwrap().insert(all.into());
        } else {
            w.fake.fail_batches_with("a.txt", all);
        }
        let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
        let wants = if mains { TaskState::Merged } else { TaskState::SentBack };
        wait_until("A ends", || async { w.task_state(&a).await == wants }).await;
        wait_until("B lands", || async { w.task_state(&b).await == TaskState::Merged }).await;
        if mains {
            let whole = |c: &&ExecCall| is_on_main(c) && c.input["command"].as_str() == Some(all);
            assert_eq!(w.fake.ran().iter().filter(whole).count(), 1, "{:?}", w.fake.ran_commands());
            assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a.clone(), b.clone()])]);
        } else {
            let reason = w.ctx.store.gate_reason(&a).await.unwrap().unwrap();
            assert!(reason.contains("main passes the whole check") && reason.contains("test_cold"), "{reason}");
            // What failed lately goes first. Main fails that too, and so nobody is held up, but all the rest still runs.
            for id in w.batches().await.iter().map(|b| b.id) {
                let ran = w.fake.ran();
                let mut of = ran.iter().filter(|c| c.id.starts_with(&format!("batch.{id}.check")));
                assert!(of.any(|c| c.input["command"].as_str() == Some(all)), "{id}: {:?}", w.fake.ran_commands());
            }
        }
        let events = w.batch_events().await;
        assert!(!events.iter().any(|e| e.title == "gate.baseline_red_main"), "{events:?}");
        let book = w.ctx.store.meta(&format!("chance.{}", w.ctx.settings.project)).await.unwrap().unwrap();
        let book: Value = serde_json::from_str(&book).unwrap();
        assert!(book["FAIL: test_race.py (exit #)"]["passed"].as_u64() > Some(0), "{book}");
        w.ctx.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
}

/// The combined check fails by chance, as this test is known to: it runs once more on the same
/// files, passes, and everything lands. Nothing is halved and nobody is blamed.
#[tokio::test]
async fn a_batch_that_fails_by_chance_lands_after_a_second_run() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let known = json!({"error: failing check": {"passed": 1, "failed": 0, "at": andaime_store::now_ms(), "told": andaime_store::now_ms()}});
    w.ctx.store.set_meta(&format!("chance.{}", w.ctx.settings.project), &known.to_string()).await.unwrap();
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    *w.fake.by_chance.lock().unwrap() = Some("cargo build".into());
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a.clone(), b.clone()])]);
    assert_eq!(w.fake.ran_commands(), ["cargo build", "cargo build"], "the check, and once more");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    for task in [&a, &b] {
        assert_eq!(w.ctx.store.task(task).await.unwrap().unwrap().data.send_backs, 0);
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The combined check fails twice on a test that failed with three others' work: the group ends, its
/// members stay ready and lose nothing, and the next one lands.
#[tokio::test]
async fn a_batch_that_fails_on_everybodys_tests_is_checked_again() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    let mut blamed = Vec::new();
    for file in ["x.txt", "y.txt", "z.txt"] {
        let (task, ..) = w.add_task(file, &[file], file, "x\n", "").await;
        w.fake.fail_task_from_attempt(&task, 0, "cargo build");
        blamed.push(task);
    }
    let before = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let (handle, ..) = spawn_scheduler(&w, before.clone(), None, None, None);
    wait_until("three tasks are blamed for it", || async {
        let mut back = 0;
        for task in &blamed {
            back += usize::from(w.task_state(task).await == TaskState::SentBack);
        }
        back == blamed.len()
    })
    .await;
    before.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.fail_batches_with("b.txt", "cargo build");
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the group is given up", || async {
        w.batches_of().await.first().is_some_and(|(state, _)| *state == BatchState::Superseded)
    })
    .await;
    *w.fake.fail_batches_with.lock().unwrap() = None;
    wait_until("both land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    for task in [&a, &b] {
        assert_eq!(w.ctx.store.task(task).await.unwrap().unwrap().data.send_backs, 0);
    }
    let batches = w.batches_of().await;
    assert!(batches.iter().all(|(_, of)| of.len() == 2), "nobody looks for one at fault: {batches:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Four passed by themselves, and together they fail because of D. Both halves are checked at once, and
/// so are the parts of the one that fails: D goes back while the others are still checked, and hears
/// what it does not fit with. Nobody else loses anything.
#[tokio::test]
async fn a_failed_batch_is_parted_and_only_the_one_at_fault_is_sent_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates) = world_of_four(4).await;
    w.fake.fail_batches_with("d.txt", "cargo build");
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("D is sent back while the others are checked", || async {
        w.task_state(&tasks[3]).await == TaskState::SentBack && w.fake.batch_hold_waiting() == 2
    })
    .await;
    let expected = [
        (BatchState::Failed, tasks.to_vec()),
        (BatchState::Checking, tasks[..2].to_vec()),
        (BatchState::Failed, tasks[2..].to_vec()),
        (BatchState::Checking, tasks[2..3].to_vec()),
        (BatchState::Failed, tasks[3..].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    hold.permits.add_permits(10);
    wait_until("the others are merged", || all_merged(&w, &tasks[..3])).await;

    let [a, b, c, d] = &tasks;
    let first = &w.batches().await[0];
    let failed = format!("`build` failed on main merged with {a}, {b}, {c}, {d}");
    assert!(first.reason.contains(&failed), "{}", first.reason);
    assert!(first.reason.contains("exit code 1") && first.reason.contains("failing check"), "{}", first.reason);
    let main = w.main();
    let on_main = ["a.txt", "b.txt", "c.txt", "d.txt"].map(|file| w.bare.has_file(&main, file));
    assert_eq!(on_main, [true, true, true, false]);
    for (task, gate) in tasks.iter().zip(gates).take(3) {
        assert_eq!((w.only_attempt(gate).await.state, w.send_backs(task).await), (AttemptState::Merged, 0));
    }
    let sent_back = w.only_attempt(gates[3]).await;
    assert_eq!((sent_back.state, sent_back.cause.as_str()), (AttemptState::SentBack, "check"));
    let reason = w.ctx.store.gate_reason(d).await.unwrap().unwrap();
    assert!(reason.contains("`build` failed on main merged with your branch"), "{reason}");
    assert!(reason.contains("merge main into your branch"), "{reason}");
    assert_eq!(w.send_backs(d).await, 1);
    let events = w.batch_events().await;
    let title = format!("Checked together, {a}, {b}, {c}, {d} did not pass");
    assert!(events.iter().any(|e| e.title == title && e.level == andaime_store::Level::Note), "{events:?}");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_failed, snapshot.batches_landed), (3, 2));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The output names a test that is called like B's file: B is parted off at once, not half by half.
#[tokio::test]
async fn the_one_a_failure_names_is_parted_off_first() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 4, vec![build], None, workers).await;
    let (tasks, _) = all_ready(&w, &["a.txt", "billing_invoice_number.txt", "c.txt", "d.txt"]).await;
    w.fake.fail_batches_with("billing_invoice_number.txt", "cargo build");
    *w.fake.failure.lock().unwrap() = "FAIL: test_billing_invoice_number\nAssertionError: 7 != 8".into();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let others = [&tasks[0], &tasks[2], &tasks[3]].map(String::clone);
    wait_until("B is sent back and the others are merged", || async {
        w.task_state(&tasks[1]).await == TaskState::SentBack && all_merged(&w, &others).await
    })
    .await;
    let expected = [
        (BatchState::Failed, tasks.clone()),
        (BatchState::Merged, others.to_vec()),
        (BatchState::Failed, tasks[1..2].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

fn lint_and_build() -> Vec<Check> {
    let check = |name: &str, command: &str, timeout_secs| Check {
        name: name.into(),
        command: command.into(),
        timeout_secs,
        ..Check::default()
    };
    vec![check("lint", "cargo clippy", 60), check("build", "cargo build", 600)]
}

/// Three changes are checked by themselves with what is quick, and the long check runs once for each
/// group that lands, not once more for every change.
#[tokio::test]
async fn what_takes_long_is_checked_once_for_the_group() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true), worker_cfg("w-03", 4, true)];
    let w = world_batch(3, 3, lint_and_build(), Some("pytest -q"), workers).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("all three merge", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    // The last one may have been checked beside the first, and again on the main that one left.
    let batches = w.batches_of().await;
    let landed = batches.iter().filter(|(state, _)| *state == BatchState::Merged).count();
    assert!(landed <= 2 && batches.len() <= 3, "{batches:?}");
    let ran = w.fake.ran_commands();
    let times = |command: &str| ran.iter().filter(|c| *c == command).count();
    assert!((landed..=batches.len()).contains(&times("cargo build")), "{ran:?}");
    assert_eq!(
        (times("pytest -q"), times("cargo clippy")),
        (times("cargo build"), 3 + times("cargo build")),
        "{ran:?}"
    );
    for gate in [ga, gb, gc] {
        let checks = w.only_attempt(gate).await.checks;
        let states: Vec<&str> = checks.iter().map(|c| c.state.as_str()).collect();
        assert_eq!(states[..2], ["pass", "queued"], "{checks:?}");
        assert!(checks[1].detail.contains("once for the group"), "{checks:?}");
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: in five hours a long check failed in 13 of a thousand test files, and each time a group ran all of it to
/// hear that. What caught a change lately is run first: by the group, and by each change before that.
#[tokio::test]
async fn what_caught_a_change_lately_is_run_before_all_the_rest() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let all = "cargo build $CHECK_ONLY";
    let part = format!("export CHECK_ONLY='test_door.py'\n{all}");
    let build = Check { name: "build".into(), command: all.into(), timeout_secs: 600, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    w.bare.commit_file(MAIN, &w.main(), "test_door.py", "pass\n");
    *w.fake.failure.lock().unwrap() = "FAIL: test_door.py (exit 1)\n  AssertionError: nobody opens".into();
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    w.fake.fail_batches_with("a.txt", all);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let runs = |of: &str, command: &str| {
        let ran = w.fake.ran();
        let mine = |c: &&ExecCall| c.id.starts_with(of) && c.input["command"].as_str() == Some(command);
        ran.iter().filter(mine).filter(|c| !is_on_main(c) && !is_second_run(c)).count()
    };
    let ends = async |task: &str, state: TaskState| {
        wait_until("it ends", || async { w.task_state(task).await == state }).await;
    };
    ends(&a, TaskState::SentBack).await;
    ends(&b, TaskState::Merged).await;
    // Nobody knew before the first group. Then A fails without all the rest, and B runs that after the part.
    assert_eq!((runs("batch.", all), runs("batch.", &part)), (2, 2), "{:?}", w.fake.ran_commands());
    assert_eq!((runs("gate.", all), runs("gate.", &part)), (0, 0));

    // The next one does not come to a group with it.
    let before = w.batches().await.len();
    let (c, ..) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    w.fake.fail_task_from_attempt(&c, 0, all);
    w.ctx.emit(RunEvent::Gate);
    ends(&c, TaskState::SentBack).await;
    assert_eq!((w.batches().await.len(), runs("gate.", &part)), (before, 1));
    let reason = w.ctx.store.gate_reason(&c).await.unwrap().unwrap();
    assert!(reason.contains("The check `build` failed") && reason.contains("nobody opens"), "{reason}");
    let again = w.fake.ran().into_iter().filter(|c| c.id.starts_with("gate.") && c.id.contains(".again"));
    let again: Vec<_> = again.filter(|c| c.tool == "shell").map(|c| c.input["command"].clone()).collect();
    assert_eq!(again, [json!(part), json!(part)], "what failed runs again, as with the whole check");

    // Who passes it leaves the rest to the group, and that has nothing to run twice.
    let (d, _, gd) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    ends(&d, TaskState::Merged).await;
    let checks = w.only_attempt(gd).await.checks;
    assert!(checks[0].state == "queued" && checks[0].detail.contains("lately passes"), "{checks:?}");
    assert_eq!((runs("batch.", all), runs("batch.", &part), runs("gate.", &part)), (3, 2, 2));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a group of three failed a check of a quarter of an hour in one test file, and each part of it ran all
/// of the check again. The group's run said of all other tests that they pass with everybody's work. So the parts
/// run the one file, and only the one at fault goes back.
#[tokio::test]
async fn a_part_of_a_failed_group_runs_only_what_failed_for_the_group() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let all = "cargo build $CHECK_ONLY";
    let part = format!("export CHECK_ONLY='test_door.py'\n{all}");
    let build = Check { name: "build".into(), command: all.into(), timeout_secs: 600, ..Check::default() };
    let workers = (1..=5).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(5, 4, vec![build], None, workers).await;
    w.bare.commit_file(MAIN, &w.main(), "test_door.py", "pass\n");
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let runs = |command: &str| {
        let ran = w.fake.ran();
        let mine = |c: &&ExecCall| c.id.starts_with("batch.") && c.input["command"].as_str() == Some(command);
        ran.iter().filter(mine).filter(|c| !is_on_main(c) && !is_second_run(c)).count()
    };
    // One that passes says how many tests there are.
    let (z, ..) = w.add_task("z", &["z.txt"], "z.txt", "z\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
    wait_until("Z merges", || all_merged(&w, std::slice::from_ref(&z))).await;
    handle.abort();
    let _ = handle.await;
    assert_eq!(runs(all), 1);

    // Something else is checked after them, for as long as this takes.
    let hold = w.fake.set_hold("pytest -q", 0);
    let (e, ..) = w.add_task("e", &["e.txt"], "e.txt", "e\n", "pytest -q").await;
    // The first lands on the main it was checked on, and the others go together on the main that has it.
    let mut tasks = Vec::new();
    for (file, slot) in ["f.txt", "a.txt", "b.txt", "c.txt", "d.txt"].into_iter().zip(0..) {
        let (task, _, gate) = w.add_task(file, &[file], file, "x\n", "").await;
        let worker = format!("w-0{}", slot + 1);
        w.manual_ready_attempt(gate, &task, 0, slot, &worker, vec![build_check()], None, 0).await;
        tasks.push(task);
    }
    *w.fake.failure.lock().unwrap() =
        "FAIL: test_door.py (exit 1)\n  AssertionError: shut\ntest result: FAILED. 4 passed; 1 failed".into();
    w.fake.fail_batches_with("d.txt", all);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("D is sent back and the others are merged", || async {
        w.task_state(&tasks[4]).await == TaskState::SentBack && all_merged(&w, &tasks[..4]).await
    })
    .await;
    // The group, and then its halves, and then the parts of the one that failed.
    let ran: Vec<_> = w.fake.ran().into_iter().map(|c| (c.id, c.input["command"].clone())).collect();
    assert_eq!((runs(all), runs(&part)), (2, 4), "{ran:#?}");
    let landed: Vec<_> = w.batches().await.into_iter().filter(|b| b.state == BatchState::Merged).collect();
    let said = landed.iter().filter(|b| b.checks[0].detail.contains("all others passed with it")).count();
    assert!(said > 0, "{landed:?}");
    let reason = w.ctx.store.gate_reason(&tasks[4]).await.unwrap().unwrap();
    assert!(reason.contains("AssertionError: shut") && reason.contains("your branch"), "{reason}");

    // What nobody ran before is run in full, after what failed for others lately.
    hold.permits.add_permits(10);
    wait_until("E merges", || all_merged(&w, std::slice::from_ref(&e))).await;
    assert_eq!((runs(all), runs(&part)), (3, 5));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Four changes fail the long check, which nobody asked before their groups, and hear that this was the
/// first time. However many groups failed: D leaves that check to its group too, and it runs once for it. An
/// attempt that ran it would hold a place for as long, and the group would need it once more.
#[tokio::test]
async fn where_most_groups_fail_the_long_check_still_runs_once_for_a_change() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true), worker_cfg("w-03", 4, true)];
    let w = world_batch(3, 3, lint_and_build(), None, workers).await;
    let mut bad = Vec::new();
    for n in 0..4 {
        let file = format!("bad-{n}.txt");
        let (id, _, _) = w.add_task(&format!("bad-{n}"), &[&file], &file, "b\n", "").await;
        w.fake.fail_batches_with(&file, "cargo build");
        let (handle, _metrics, _control) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
        wait_until("it is sent back", || async { w.task_state(&id).await == TaskState::SentBack }).await;
        handle.abort();
        let _ = handle.await;
        bad.push(id);
    }
    assert!(w.batches_of().await.iter().all(|(state, _)| *state == BatchState::Failed));
    for id in &bad {
        let reason = w.ctx.store.gate_reason(id).await.unwrap().unwrap();
        assert!(reason.contains("ran for the first time on your work"), "{reason}");
        assert!(!reason.contains("Your branch passed on main"), "{reason}");
    }

    let before = w.batches().await.len();
    let builds = || w.fake.ran_commands().iter().filter(|c| *c == "cargo build").count();
    let built = builds();
    let (d, _, gd) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
    wait_until("D merges", || async { w.task_state(&d).await == TaskState::Merged }).await;
    assert_eq!((w.batches().await.len(), builds()), (before + 1, built + 1));
    let checks = w.only_attempt(gd).await.checks;
    let states: Vec<&str> = checks.iter().map(|c| c.state.as_str()).collect();
    assert_eq!(states[..2], ["pass", "queued"], "{checks:?}");
    handle.abort();
    let _ = handle.await;
}

/// Main itself fails the check: nobody in the batch is at fault, and the overseer hears of it. The
/// same batch waits for another main, but what becomes ready may be the repair, and leads.
#[tokio::test]
async fn a_batch_on_a_broken_main_blames_nobody_and_lands_with_its_repair() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    // Short enough for C to run it by itself, and be held there.
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02", "w-03"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(3, 3, vec![build], None, workers).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (c, cc, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    w.fake.fail_without("c.txt", "cargo build");
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let red = || async { w.batch_events().await.iter().filter(|e| e.title == "gate.baseline_red_main").count() };
    let both = (BatchState::Superseded, [&a, &b].map(String::clone).to_vec());

    wait_until("main is found broken", || async { red().await == 1 && w.fake.hold_waiting() == 1 }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.batches_of().await.as_slice(), std::slice::from_ref(&both), "the same again only fails again");
    // Another commit on main may have repaired it. It did not.
    w.bare.commit_on(MAIN, &w.main(), "someone else's merge");
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("the new main is found broken too", || async { red().await == 2 }).await;
    for (task, gate) in [(&a, ga), (&b, gb)] {
        assert_eq!(w.only_attempt(gate).await.state, AttemptState::Ready);
        assert_eq!(w.ctx.store.task(task).await.unwrap().unwrap().data.send_backs, 0);
    }

    // C repairs it, and passed on the main before.
    hold.permits.add_permits(10);
    wait_until("all of them land", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [both.clone(), both, (BatchState::Merged, vec![c, a, b])]);
    let main = w.main();
    assert!([&ca, &cb, &cc].iter().all(|commit| w.bare.contains(commit, &main)));
    assert_eq!((w.only_attempt(gc).await.state, red().await), (AttemptState::Merged, 2));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The combined commit is checked once by the command that is also the project's done-test, and
/// that run is main's verdict when the batch lands.
#[tokio::test]
async fn a_batch_runs_a_check_that_is_also_the_done_test_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "ci".into(), command: "sh ./ci.sh".into(), timeout_secs: 600, ..Check::default() }],
        Some("sh ./ci.sh"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    // Every task is merged and main is known green: the run ends without another look at main.
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the run settled").unwrap();
    assert_eq!((w.task_state(&a).await, w.task_state(&b).await), (TaskState::Merged, TaskState::Merged));
    // Each may have been checked by itself at the same time, and the one that lost main once more.
    let batches = w.batches().await;
    let merged = batches.iter().filter(|b| b.state == BatchState::Merged).count();
    assert!((1..=2).contains(&merged) && batches.len() <= 3, "{batches:?}");
    let test = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main's verdict");
    assert_eq!((test.commit, test.passed), (w.main(), true));
    for batch in &batches {
        let runs = w.runs_in(batch.id, "sh ./ci.sh");
        assert!(runs == 1 || (runs == 0 && batch.state == BatchState::Superseded), "one run for each: {batch:?}");
    }
    assert!(w.fake.ran_commands().iter().all(|c| c == "sh ./ci.sh"));
}

/// B cannot be merged after A. A goes on and lands without it; then B is merged with main itself, and
/// that conflict is for its agent to resolve.
#[tokio::test]
async fn a_member_that_conflicts_lets_the_others_land_and_is_sent_back_only_for_main() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let main = w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    w.fake.conflict_after_main_moves(&format!("task/{b}"), &main);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A lands and B is sent back with the conflict", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::SentBack
    })
    .await;
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && !w.bare.contains(&cb, &main));
    let expected = [(BatchState::Merged, vec![a.clone()]), (BatchState::Superseded, vec![b.clone()])];
    assert_eq!(w.batches_of().await, expected);
    let batches = w.batches().await;
    let left = |with_main, with: &[&String]| BatchLeftOut {
        task_id: b.clone(),
        gate_id: gb,
        attempt_id: batches[0].binding.left_out[0].attempt_id,
        with_main,
        with: with.iter().map(|task| (*task).clone()).collect(),
        files: vec!["app.py".into()],
    };
    assert_eq!(batches[0].binding.left_out, [left(false, &[&a])]);
    let alone = format!("conflict: {b} conflicts with main in app.py");
    assert!(batches[1].binding.left_out.is_empty() && batches[1].reason == alone, "{}", batches[1].reason);
    assert_eq!(w.fake.ran_commands(), ["cargo build"], "nothing is checked before everything is merged");
    assert_eq!(w.only_attempt(ga).await.state, AttemptState::Merged);
    let sent_back = w.only_attempt(gb).await;
    assert_eq!((sent_back.state, sent_back.cause.as_str()), (AttemptState::SentBack, "conflict"));
    let reason = w.ctx.store.gate_reason(&b).await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "{reason}");
    let task_b = w.ctx.store.task(&b).await.unwrap().unwrap();
    assert_eq!((task_b.data.send_backs, task_b.data.conflict_send_backs), (1, 1));
    // The file counts as crowded from when B fell out, and only once for both.
    let book: Value = serde_json::from_str(&w.ctx.store.meta("crowded.demo").await.unwrap().unwrap()).unwrap();
    let clashes = book["app.py"]["clashes"].as_array().unwrap();
    assert_eq!((clashes.len(), clashes[0][1].as_str()), (1, Some(b.as_str())), "{book}");
    assert!(clashes[0][0].as_i64().unwrap() <= batches[1].created_at, "{book}");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_failed, snapshot.batches_landed), (0, 1));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A world with five tasks that passed by themselves on an older main, for batches of `size`.
async fn five_in_line(parallelism: u32, size: u32) -> (World, Vec<String>, Vec<i64>) {
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(parallelism, size, vec![build], None, workers).await;
    let (tasks, gates) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]).await;
    (w, tasks, gates)
}

/// Those that fit are the members of the first batch, and each merge ran once, under an id of its own.
async fn landed_in_one_go(w: &World, members: &[&String]) {
    let first = &w.batches_of().await[0];
    assert_eq!((first.0, first.1.iter().collect::<Vec<_>>()), (BatchState::Merged, members.to_vec()));
    let id = w.batches().await[0].id;
    let ran = w.fake.ran();
    let merges: Vec<&str> =
        ran.iter().map(|c| c.id.as_str()).filter(|c| c.starts_with(&format!("batch.{id}.merge"))).collect();
    let once: HashSet<&str> = merges.iter().copied().collect();
    let tried = members.len() + w.batches().await[0].binding.left_out.len();
    assert_eq!((merges.len(), once.len()), (tried, tried), "{merges:?}");
    assert_eq!(w.runs_in(id, "cargo build"), 1);
}

/// The second of five does not merge with the first. The other three are merged after the first one all
/// the same: one batch, checked once, lands the four of them.
#[tokio::test]
async fn a_batch_goes_on_without_the_member_that_does_not_fit() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates) = five_in_line(2, 5).await;
    w.fake.clash(&tasks[1], &w.bare.rev(&format!("refs/heads/task/{}", tasks[0])));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the second is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
    let fit = [&tasks[0], &tasks[2], &tasks[3], &tasks[4]];
    landed_in_one_go(&w, &fit).await;
    let left = &w.batches().await[0].binding.left_out;
    assert_eq!((left.len(), &left[0].task_id, left[0].with_main), (1, &tasks[1], false));
    assert_eq!((left[0].with.as_slice(), left[0].files.as_slice()), (&tasks[..1], &["app.py".to_owned()][..]));
    // It waited for the first to land, and only main itself sent it back.
    assert_eq!(w.batches_of().await[1..], [(BatchState::Superseded, vec![tasks[1].clone()])]);
    assert_eq!(w.only_attempt(gates[1]).await.cause, "conflict");
    for task in fit {
        assert_eq!((w.task_state(task).await, w.send_backs(task).await), (TaskState::Merged, 0));
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The first conflicts with main: its agent hears it while the others are still merged. The fourth takes
/// its place, and does not fit either: it is named with the one that changed the file, and the fifth comes.
#[tokio::test]
async fn who_conflicts_with_main_goes_back_at_once_and_the_next_in_line_comes_in() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = five_in_line(1, 3).await;
    w.fake.clash(&tasks[0], &w.main());
    w.fake.clash(&tasks[3], &w.bare.rev(&format!("refs/heads/task/{}", tasks[2])));
    let third = w.ctx.store.task(&tasks[2]).await.unwrap().unwrap();
    let data = TaskData { actual_files: vec!["c.txt".into(), "app.py".into()], ..third.data };
    w.ctx.store.set_task_data(&tasks[2], &data).await.unwrap();
    let hold = w.fake.set_repo_hold(&format!("task/{}", tasks[2]), 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first is back while the third is merged", || async {
        w.fake.repo_hold_waiting() == 1 && w.task_state(&tasks[0]).await == TaskState::SentBack
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Constructing, tasks[1..4].to_vec())]);
    hold.permits.add_permits(10);
    let fit = [&tasks[1], &tasks[2], &tasks[4]];
    wait_until("the others are merged", || all_merged(&w, &tasks[1..3])).await;
    landed_in_one_go(&w, &fit).await;
    let left = &w.batches().await[0].binding.left_out;
    let of = |i: usize| (left[i].task_id.clone(), left[i].with_main, left[i].with.clone());
    assert_eq!((left.len(), of(0)), (2, (tasks[0].clone(), true, Vec::new())));
    assert_eq!(of(1), (tasks[3].clone(), false, vec![tasks[2].clone()]));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: what had passed waited two hours for its turn, only to hear that it does not merge with main.
/// Two are checked, and three wait when main moves in the files of all three.
#[tokio::test]
async fn who_waits_for_its_turn_hears_at_once_that_it_conflicts_with_main() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(1, 2, vec![build], None, workers).await;
    let (tasks, gates) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.json"]).await;
    let third = w.ctx.store.task(&tasks[2]).await.unwrap().unwrap();
    let told = TaskData { conflict_send_backs: 1, ..third.data };
    w.ctx.store.set_task_data(&tasks[2], &told).await.unwrap();
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first two are checked", || async { w.fake.batch_hold_waiting() == 1 }).await;
    assert_eq!(w.batches_of().await, [(BatchState::Checking, tasks[..2].to_vec())]);

    for file in ["c.txt", "d.txt", "e.json"] {
        w.bare.commit_file(MAIN, &w.main(), file, "another\n");
    }
    w.ctx.emit(RunEvent::Gate);
    wait_until("the fourth is back", || async { w.task_state(&tasks[3]).await == TaskState::SentBack }).await;
    assert_eq!(w.fake.batch_hold_waiting(), 1, "nobody's turn came meanwhile");
    let attempt = w.only_attempt(gates[3]).await;
    assert_eq!((attempt.cause.as_str(), w.send_backs(&tasks[3]).await), ("conflict", 1));
    assert!(attempt.reason.contains("into main conflicts in: d.txt"), "{}", attempt.reason);
    for (task, why) in [(&tasks[2], "it was told once before"), (&tasks[4], "a worker may merge it by key")] {
        assert_eq!(w.task_state(task).await, TaskState::Gate, "{why}");
    }
    hold.permits.add_permits(10);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The controller stops while the second is merged, which does not fit, and in another world after it
/// left. The same batch goes on where it was, and the second is not tried on the same main again.
#[tokio::test]
async fn a_batch_that_somebody_left_goes_on_after_a_restart() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    for held in [1, 2] {
        let (w, tasks, _) = five_in_line(2, 5).await;
        w.fake.clash(&tasks[1], &w.bare.rev(&format!("refs/heads/task/{}", tasks[0])));
        let hold = w.fake.set_repo_hold(&format!("task/{}", tasks[held]), 0);
        let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
        wait_until("one is being merged", || async { w.fake.repo_hold_waiting() == 1 }).await;
        w.ctx.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
        let batch = &w.batches().await[0];
        assert_eq!((batch.step, batch.branch_pending, batch.binding.left_out.len()), (1, true, held - 1));

        w.fake.clear_repo_hold();
        hold.permits.add_permits(10);
        let ctx = fresh_ctx(&w);
        let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
        wait_until("the second is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
        let fit = [&tasks[0], &tasks[2], &tasks[3], &tasks[4]].map(String::clone);
        let expected = [(BatchState::Merged, fit.to_vec()), (BatchState::Superseded, vec![tasks[1].clone()])];
        assert_eq!(w.batches_of().await, expected);
        assert_eq!(w.runs_in(batch.id, "cargo build"), 1);
        ctx.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
}

/// Two batches are merged at once. Who could take the place of one that leaves the first is in the second
/// by then: it stays there, and nobody is in two.
#[tokio::test]
async fn nobody_takes_a_place_who_is_in_the_batch_beside() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(2).await;
    w.fake.clash(&tasks[1], &w.bare.rev(&format!("refs/heads/task/{}", tasks[0])));
    let merge = w.fake.set_repo_hold(&format!("task/{}", tasks[1]), 0);
    let builds = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the second batch is checked", || async {
        w.fake.repo_hold_waiting() == 1 && w.fake.batch_hold_waiting() == 1
    })
    .await;
    let spares: Vec<String> = w.batches().await[0].binding.spares.iter().map(|spare| spare.task_id.clone()).collect();
    assert_eq!(spares, tasks[2..], "they were free when the first one began");
    merge.permits.add_permits(10);
    wait_until("the first batch is checked too", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [(BatchState::Checking, tasks[..1].to_vec()), (BatchState::Checking, tasks[2..].to_vec())];
    assert_eq!(w.batches_of().await, expected);
    builds.permits.add_permits(10);
    wait_until("the second is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
    wait_until("the others are merged", || async {
        all_merged(&w, &tasks[..1]).await && all_merged(&w, &tasks[2..]).await
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The project's done-test on the combined tree finds the member at fault as a check does.
#[tokio::test]
async fn a_batch_that_fails_the_projects_done_test_leaves_main_with_a_green_verdict() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.fake.fail_batches_with("b.txt", "pytest -q");
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A merges and B is sent back", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::SentBack
    })
    .await;
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && !w.bare.contains(&cb, &main));
    // B's own batch begins anew where A lands before it is checked.
    let mut states: Vec<BatchState> = w.batches().await.iter().map(|b| b.state).collect();
    states.retain(|state| *state != BatchState::Superseded);
    assert_eq!(states, [BatchState::Failed, BatchState::Merged, BatchState::Failed]);
    let reason = &w.batches().await[0].reason;
    assert!(reason.contains(&format!("done-test failed on main merged with {a}, {b}")), "{reason}");
    assert_eq!(w.only_attempt(ga).await.state, AttemptState::Merged);
    assert_eq!(w.only_attempt(gb).await.cause, "done_test");
    let verdict = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main verdict");
    assert_eq!((verdict.commit, verdict.passed), (main, true), "the verdict is of the commit that landed");
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one sample for one landing");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_failed, snapshot.batches_landed), (2, 1));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A world with four tasks that passed by themselves on an older main, for batches of `size`.
async fn world_of_four(size: u32) -> (World, [String; 4], [i64; 4]) {
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, size, vec![build], None, workers).await;
    let (tasks, gates) = four_ready(&w).await;
    (w, tasks, gates)
}

async fn four_ready(w: &World) -> ([String; 4], [i64; 4]) {
    let (tasks, gates) = all_ready(w, &["a.txt", "b.txt", "c.txt", "d.txt"]).await;
    (tasks.try_into().unwrap(), gates.try_into().unwrap())
}

/// A task for each of `files` that passed by itself on an older main.
async fn all_ready(w: &World, files: &[&str]) -> (Vec<String>, Vec<i64>) {
    let (mut tasks, mut gates) = (Vec::new(), Vec::new());
    for file in files {
        let (task, _, gate) = w.add_task(file, &[file], file, "x\n", "").await;
        tasks.push(task);
        gates.push(gate);
    }
    let ready: Vec<(&str, i64)> = tasks.iter().map(String::as_str).zip(gates.iter().copied()).collect();
    w.ready_on_an_older_main(&ready).await;
    (tasks, gates)
}

/// The same with a check that takes long, and with a fifth task whose own check hangs: the gate has more
/// work to come. Its hold is the last value.
async fn world_of_five(size: u32) -> (World, [String; 4], [i64; 4], (String, Hold)) {
    let workers = (1..=5).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(6, size, lint_and_build(), None, workers).await;
    let (tasks, gates) = four_ready(&w).await;
    let hold = w.fake.set_hold("test e", 0);
    let (last, ..) = w.add_task("e", &["e.txt"], "e.txt", "e\n", "test e").await;
    (w, tasks, gates, (last, hold))
}

/// Seen live: a gate with eight places had six groups of one or two changes in a check of twenty minutes, and
/// fourteen changes waited up to three quarters of an hour for a look of three minutes. Each group that ended
/// left its place to the next small one, as nothing else had got ready.
#[tokio::test]
async fn a_small_group_leaves_the_last_place_to_what_waits_for_its_first_look() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(2, 3, lint_and_build(), None, workers).await;
    let (first, _) = all_ready(&w, &["a.txt"]).await;
    let mut three = Vec::new();
    for file in ["b.txt", "c.txt", "d.txt"] {
        three.push(w.add_task(file, &[file], file, "x\n", "").await.0);
    }
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);

    wait_until("both places are in the long check", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [(BatchState::Checking, first.clone()), (BatchState::Checking, three.clone())];
    assert_eq!(w.batches_of().await, expected, "the three were looked at one after the other, and go together");
    hold.permits.add_permits(10);
    let all = [first, three].concat();
    wait_until("all four are merged", || all_merged(&w, &all)).await;
    w.ctx.shutdown.cancel();
    handle.await.unwrap();
}

/// Seen live: groups of one or two changes, the parts of groups that had failed, held all eight places for an
/// hour, and 54 changes waited for a first look of minutes. So the groups that followed were as small.
#[tokio::test]
async fn groups_leave_half_of_the_places_to_what_waits_for_its_first_look() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=6).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 2, lint_and_build(), None, workers).await;
    let (ready, _) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"]).await;
    let looks = w.fake.set_hold("test new", 0);
    let mut new = Vec::new();
    for file in ["g.txt", "h.txt"] {
        new.push(w.add_task(file, &[file], file, "x\n", "test new").await.0);
    }
    let builds = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);

    wait_until("all four places are taken", || async { w.fake.batch_hold_waiting() + w.fake.hold_waiting() == 4 })
        .await;
    assert_eq!(w.fake.hold_waiting(), 2, "both new ones are looked at, though a third group could have begun");
    // Nobody waits for a first look any more: the third group takes the next place, whoever leaves it.
    looks.permits.add_permits(10);
    wait_until("the third group is checked too", || async { w.fake.batch_hold_waiting() >= 3 }).await;
    builds.permits.add_permits(10);
    let all = [ready, new].concat();
    wait_until("all eight are merged", || all_merged(&w, &all)).await;
    w.ctx.shutdown.cancel();
    handle.await.unwrap();
}

async fn all_merged(w: &World, tasks: &[String]) -> bool {
    for task in tasks {
        if w.task_state(task).await != TaskState::Merged {
            return false;
        }
    }
    true
}

/// Seen live: six changes in one group, one of them breaks the tests of its own files, and more wait
/// behind them. Six, three, two and one were checked one after the other, ten minutes each, and nothing
/// landed. Now the first failure names the one at fault. It is checked alone beside the other five, and
/// the next group is beside them all the time.
#[tokio::test]
async fn one_bad_change_in_six_holds_nobody_up() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 6, lint_and_build(), None, workers).await;
    let bad = "test_account_sessions.py";
    let files = ["dns.py", "mail.py", bad, "usage.ts", "limits.txt", "quota.py"];
    let more = ["backup.py", "login.ts", "tickets.py", "domains.ts"];
    let (tasks, gates) = all_ready(&w, &[&files[..], &more[..]].concat()).await;
    w.fake.fail_batches_with(bad, "cargo build");
    let failure = "FAIL: test_account_sessions.Sessions.test_end\nAssertionError: 404 != 200";
    *w.fake.failure.lock().unwrap() = failure.into();
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);

    let (six, behind) = tasks.split_at(6);
    let five: Vec<String> = six.iter().filter(|t| **t != six[2]).cloned().collect();
    wait_until("the bad one is sent back, and everybody else is in their long check", || async {
        w.task_state(&six[2]).await == TaskState::SentBack && w.fake.batch_hold_waiting() == 2
    })
    .await;
    let mut of = w.batches_of().await;
    of.sort_by_key(|(_, members)| std::cmp::Reverse(members.len()));
    let expected = [
        (BatchState::Failed, six.to_vec()),
        (BatchState::Checking, five.clone()),
        (BatchState::Checking, behind.to_vec()),
        (BatchState::Failed, vec![six[2].clone()]),
    ];
    assert_eq!(of, expected);

    hold.permits.add_permits(10);
    let good = [&five[..], behind].concat();
    wait_until("the nine others are merged", || all_merged(&w, &good)).await;
    for (task, gate) in tasks.iter().zip(gates) {
        let attempt = w.only_attempt(gate).await;
        assert_eq!(w.send_backs(task).await, u32::from(*task == six[2]), "{attempt:?}");
    }
    let builds = w.fake.ran_commands().iter().filter(|c| *c == "cargo build").count();
    assert!(builds <= 5, "one for each of the four, and one for whichever landed last: {builds}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Two batches are checked at once on the same main. One lands; the other passed too, and lands on what
/// that one left with the short check alone. The next work is checked in full on all of it.
#[tokio::test]
async fn batches_are_checked_side_by_side_and_what_lost_main_is_carried() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, (last, last_hold)) = world_of_five(2).await;
    let main = w.main();
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [(BatchState::Checking, tasks[..2].to_vec()), (BatchState::Checking, tasks[2..].to_vec())];
    assert_eq!(w.batches_of().await, expected);
    assert!(w.batches().await.iter().all(|b| b.base_sha == main), "both stand on main");
    hold.permits.add_permits(10);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;

    let of = w.batches_of().await;
    let states = |of: &[(BatchState, Vec<String>)]| of.iter().map(|(state, _)| *state).collect::<Vec<_>>();
    assert_eq!(of.len(), 3, "{of:?}");
    assert_eq!(of[2].0, BatchState::Merged);
    let lost = of[..2].iter().position(|(state, _)| *state == BatchState::Superseded).expect("one lost main");
    assert_eq!((states(&of[1 - lost..2 - lost]), &of[lost].1), (vec![BatchState::Merged], &of[2].1));
    let batches = w.batches().await;
    let carried = &batches[2];
    assert_eq!(batches[lost].base_sha, main);
    assert_eq!((w.runs_in(carried.id, "cargo clippy"), w.runs_in(carried.id, "cargo build")), (1, 0));
    let build = carried.checks.iter().find(|c| c.name == "build").unwrap();
    assert!(build.state == "queued" && build.detail.starts_with("it passed on main as it was"), "{build:?}");
    for (task, gate) in tasks.iter().zip(gates) {
        let attempt = w.only_attempt(gate).await;
        assert_eq!((attempt.state, attempt.moves, w.send_backs(task).await), (AttemptState::Merged, 0, 0));
    }

    last_hold.permits.add_permits(1);
    wait_until("the fifth is merged", || async { w.task_state(&last).await == TaskState::Merged }).await;
    let batches = w.batches().await;
    assert_eq!((batches.len(), w.runs_in(batches[3].id, "cargo build")), (4, 1), "it is checked in full");
    assert_eq!(batches[3].base_sha, batches[2].head_sha.clone().unwrap());
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// What is carried lost main once. A batch that passes meanwhile waits for it, and is carried itself
/// then: else what is carried would begin again whenever another one lands.
#[tokio::test]
async fn a_batch_that_passes_lets_the_carried_one_land_first() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=5).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(6, 2, lint_and_build(), None, workers).await;
    let (tasks, _) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"]).await;
    let _last = w.fake.set_hold("test g", 0);
    w.add_task("g", &["g.txt"], "g.txt", "g\n", "test g").await;
    // The third one is held by itself, so it comes to its long check after the others.
    let merge = w.fake.set_repo_hold(&format!("task/{}", tasks[4]), 0);
    let builds = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("two batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let third = w.fake.set_batch_hold("cargo build", 0);
    merge.permits.add_permits(1);
    wait_until("the third one is checked too", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let state = async |i: usize| w.batches().await.get(i).map(|b| b.state);
    let count = async |state: BatchState| w.batches().await.iter().filter(|b| b.state == state).count();

    let lint = w.fake.set_batch_hold("cargo clippy", 0);
    builds.permits.add_permits(1);
    wait_until("one landed, and one is carried", || async {
        w.fake.batch_hold_waiting() == 1 && count(BatchState::Merged).await == 1
    })
    .await;
    let main = w.main();
    third.permits.add_permits(1);
    wait_until("the third one passed", || async { count(BatchState::Ready).await == 1 }).await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((w.main(), state(3).await), (main, Some(BatchState::Checking)), "the carried one goes first");
    lint.permits.add_permits(10);
    wait_until("all six are merged", || all_merged(&w, &tasks)).await;
    assert_eq!((state(3).await, state(4).await), (Some(BatchState::Merged), Some(BatchState::Merged)));
    let batches = w.batches().await;
    let builds: Vec<usize> = batches.iter().map(|b| w.runs_in(b.id, "cargo build")).collect();
    assert_eq!(builds, [1, 1, 1, 0, 0]);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Nothing else is in the gate: what passed and lost main is checked in full, for nobody else would.
#[tokio::test]
async fn the_last_batch_of_all_is_not_carried() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 2, lint_and_build(), None, workers).await;
    let (tasks, _) = four_ready(&w).await;
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    hold.permits.add_permits(10);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batches = w.batches().await;
    assert_eq!((batches.len(), batches[2].state), (3, BatchState::Merged));
    assert_eq!(w.runs_in(batches[2].id, "cargo build"), 1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B is at fault. The batch beside its own goes on as if nothing had happened.
#[tokio::test]
async fn a_batch_that_fails_leaves_the_one_beside_it_alone() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates) = world_of_four(2).await;
    w.fake.fail_batches_with("b.txt", "cargo build");
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B is sent back", || async {
        w.task_state(&tasks[1]).await == TaskState::SentBack && w.fake.batch_hold_waiting() == 2
    })
    .await;
    let mut of = w.batches_of().await;
    of.sort_by_key(|(_, members)| (std::cmp::Reverse(members.len()), members.clone()));
    let expected = [
        (BatchState::Failed, tasks[..2].to_vec()),
        (BatchState::Checking, tasks[2..].to_vec()),
        (BatchState::Checking, tasks[..1].to_vec()),
        (BatchState::Failed, tasks[1..2].to_vec()),
    ];
    assert_eq!(of, expected);
    hold.permits.add_permits(10);
    let others = [&tasks[0], &tasks[2], &tasks[3]].map(String::clone);
    wait_until("the others are merged", || all_merged(&w, &others)).await;
    for i in [0, 2, 3] {
        let attempt = w.only_attempt(gates[i]).await;
        assert_eq!((attempt.state, attempt.moves), (AttemptState::Merged, 0));
        assert_eq!(w.send_backs(&tasks[i]).await, 0);
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A and C pass alone and fail together. Each half passes, so the last one is not carried: it is
/// checked in full with the other on main, and the one that does not fit goes back.
#[tokio::test]
async fn what_fails_only_together_does_not_land_unchecked() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _, _last) = world_of_five(4).await;
    w.fake.fail_batches_with_all(&["a.txt", "c.txt"], "cargo build");
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both halves are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [
        (BatchState::Failed, tasks.to_vec()),
        (BatchState::Checking, tasks[..2].to_vec()),
        (BatchState::Checking, tasks[2..].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    hold.permits.add_permits(10);
    wait_until("one of the two is sent back and the rest is merged", || async {
        let (mut back, mut merged) = (0, 0);
        for task in &tasks {
            let state = w.task_state(task).await;
            back += usize::from(state == TaskState::SentBack);
            merged += usize::from(state == TaskState::Merged);
        }
        (back, merged) == (1, 3)
    })
    .await;
    let main = w.main();
    assert!(w.bare.has_file(&main, "a.txt") != w.bare.has_file(&main, "c.txt"), "never both");
    let states = [w.task_state(&tasks[0]).await, w.task_state(&tasks[2]).await];
    assert!(states.contains(&TaskState::SentBack), "{states:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// D passed with C, but git cannot merge it with what landed meanwhile. C lands without it and without
/// another long check, and D goes back with the conflict.
#[tokio::test]
async fn a_carried_batch_lands_without_the_member_that_conflicts() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, _last) = world_of_five(2).await;
    // The second one is held by itself, so it comes to its long check after the first.
    let merge = w.fake.set_repo_hold(&format!("task/{}", tasks[2]), 0);
    let first = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first batch is checked", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let second = w.fake.set_batch_hold("cargo build", 0);
    merge.permits.add_permits(1);
    wait_until("the second one is checked too", || async { w.fake.batch_hold_waiting() == 1 }).await;
    *w.fake.conflict.lock().unwrap() = Some(ConflictCfg { branch: format!("task/{}", tasks[3]), stale_once: false });
    first.permits.add_permits(1);
    wait_until("the first one landed", || async { w.batches().await.iter().any(|b| b.state == BatchState::Merged) })
        .await;
    second.permits.add_permits(1);
    wait_until("C is merged and D is sent back", || async {
        w.task_state(&tasks[2]).await == TaskState::Merged && w.task_state(&tasks[3]).await == TaskState::SentBack
    })
    .await;
    let expected = [
        (BatchState::Merged, tasks[..2].to_vec()),
        (BatchState::Superseded, tasks[2..].to_vec()),
        (BatchState::Merged, tasks[2..3].to_vec()),
        (BatchState::Superseded, tasks[3..].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    let batches = w.batches().await;
    let builds: Vec<usize> = batches.iter().map(|b| w.runs_in(b.id, "cargo build")).collect();
    assert_eq!(builds, [1, 1, 0, 0], "C had its long check pass already");
    assert_eq!(w.only_attempt(gates[3]).await.cause, "conflict");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Main fails the check by itself under both batches. Nobody is blamed or searched for, nothing is put
/// beside them, and everything lands once somebody mended main.
#[tokio::test]
async fn batches_side_by_side_on_a_broken_main_blame_nobody() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(2).await;
    w.fake.fail_without("mended.txt", "cargo build");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let red = [(BatchState::Superseded, tasks[..2].to_vec()), (BatchState::Superseded, tasks[2..].to_vec())];
    wait_until("both found it out", || async { w.batches_of().await == red }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.batches_of().await, red, "the same again only fails again");
    let told = w.batch_events().await.iter().filter(|e| e.title == "gate.baseline_red_main").count();
    assert_eq!(told, 1, "once for each main");
    w.bare.commit_file(MAIN, &w.main(), "mended.txt", "x\n");
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    for task in &tasks {
        assert_eq!(w.send_backs(task).await, 0);
    }
    assert!(w.batches_of().await.iter().all(|(state, _)| *state != BatchState::Failed));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The controller stops while two are checked, and again while what lost main is carried. The first two
/// go on with what they had. That something passed is forgotten: its long check runs then.
#[tokio::test]
async fn batches_side_by_side_go_on_after_a_restart() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _, _last) = world_of_five(2).await;
    let _hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let before: Vec<i64> = w.batches().await.iter().map(|b| b.id).collect();
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Those two did that check already, so only the one that is carried is held.
    let lint = w.fake.set_batch_hold("cargo clippy", 0);
    let ctx = fresh_ctx(&w);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
    wait_until("one landed, and the other is carried", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let batches = w.batches().await;
    assert_eq!(batches[..2].iter().map(|b| b.id).collect::<Vec<_>>(), before);
    assert_eq!((batches.len(), batches[2].state), (3, BatchState::Checking));
    ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    w.fake.clear_batch_hold();
    lint.permits.add_permits(10);
    let ctx = fresh_ctx(&w);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batches = w.batches().await;
    assert_eq!((batches.len(), batches[2].state), (3, BatchState::Merged));
    assert_eq!(w.runs_in(batches[2].id, "cargo build"), 1);
    ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The owner changes the checks while a batch is checked: it begins again with the new ones, and the old
/// ones do not go on on its worker.
#[tokio::test]
async fn what_runs_of_a_batch_that_is_given_up_stops() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(4).await;
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the batch is checked", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let first = w.batches().await.remove(0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    w.fake.clear_batch_hold();
    hold.permits.add_permits(10);
    let mut settings = (*w.ctx.settings).clone();
    settings.checks.push(Check { name: "new".into(), command: "true".into(), timeout_secs: 60, ..Check::default() });
    let ctx = RunCtx { settings: Arc::new(settings), ..fresh_ctx(&w) };
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    assert_eq!(w.ctx.store.gate_batch(first.id).await.unwrap().unwrap().state, BatchState::Superseded);
    let stopped = (first.worker_id.unwrap(), format!("batch.{}.", first.id));
    assert!(w.fake.abandoned.lock().unwrap().contains(&stopped));
    ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The controller before this one built batches on one another, and its store allows one for each base. The
/// new one comes up from that store while both are at work: nobody is blamed or checked by itself again.
#[tokio::test]
async fn batches_on_one_another_of_an_older_controller_go_on() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (mut w, tasks, gates) = world_of_four(2).await;
    let _hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // The upper one stands on the lower one's head, which is not on main.
    let [lower, upper] = &w.batches().await[..] else { panic!("two batches: {:?}", w.batches_of().await) };
    assert!(w.ctx.store.gate_batch_supersede(upper.id, "for the test").await.unwrap());
    let members: Vec<_> = (w.ctx.store.gate_batch_entries(upper.id).await.unwrap().into_iter())
        .map(|e| NewGateBatchEntry { gate_id: e.gate_id, attempt_id: e.attempt_id, task_id: e.task_id, rank: e.rank })
        .collect();
    let (base, on) = (lower.head_sha.clone().unwrap(), upper.worker_id.clone().unwrap());
    let made = w.ctx.store.create_gate_batch(w.run_id, &base, &upper.plan_fp, &on, "gate-batches/demo/", "x", &members);
    let stacked = made.await.unwrap().unwrap();
    let path = w.dir.path().join("andaime.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "DROP INDEX proofs_taken_away; DROP INDEX proof_runs_on_main; DROP INDEX notes_by_task;
             DROP INDEX execs_looks; DROP INDEX execs_looks_by; DROP INDEX gate_batch_active;
             DROP TABLE deleted_projects;
             CREATE UNIQUE INDEX gate_batch_one_on_a_base ON gate_batch (run_id, base_sha)
                 WHERE state IN ('constructing', 'checking', 'ready', 'landing');
             PRAGMA user_version = 20;",
        )
        .unwrap();

    w.ctx = RunCtx { store: Store::open(&path).await.unwrap(), ..fresh_ctx(&w) };
    w.fake.clear_batch_hold();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batch = async |id: i64| w.ctx.store.gate_batch(id).await.unwrap().unwrap().state;
    assert_eq!(batch(lower.id).await, BatchState::Merged);
    // It lands if the lower one was there first, and else its members are checked on main.
    let ended = batch(stacked.id).await;
    assert!(matches!(ended, BatchState::Merged | BatchState::Superseded), "{ended}");
    for (task, gate) in tasks.iter().zip(gates) {
        assert_eq!((w.only_attempt(gate).await.state, w.send_backs(task).await), (AttemptState::Merged, 0));
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Something else moves main while a batch is checked. That costs the check of the batch, and
/// nothing that its members passed by themselves.
#[tokio::test]
async fn a_main_that_moves_under_a_batch_costs_only_the_batch() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.fake.move_main_on_next_batch_checks(1);
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after the stale batch", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let both = vec![a.clone(), b.clone()];
    assert_eq!(w.batches_of().await, [(BatchState::Superseded, both.clone()), (BatchState::Merged, both)]);
    assert_eq!(w.fake.ran_commands(), ["cargo build"; 2]);
    let main = w.main();
    for (gate, commit) in [(ga, &ca), (gb, &cb)] {
        let attempt = w.only_attempt(gate).await;
        assert_eq!((attempt.state, attempt.moves), (AttemptState::Merged, 0));
        assert!(w.bare.contains(commit, &main));
    }
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_superseded, snapshot.batches_landed, snapshot.cas_losses_external), (1, 1, 1));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_restart_recovers_checking_batch_same_ids_and_landing_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() },
            Check { name: "lint".into(), command: "cargo clippy".into(), timeout_secs: 300, ..Check::default() },
        ],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let _hold = w.fake.set_batch_hold("cargo clippy", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the batch holds in its lint check", || async { w.fake.batch_hold_waiting() >= 1 }).await;
    let before = w.batches().await;
    assert_eq!(before.len(), 1, "{before:?}");
    let batch = before[0].clone();
    assert_eq!(batch.state, BatchState::Checking);
    assert_eq!(batch.step, 2);
    let entries_before = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    // Crash the controller while the batch is checking.
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    w.fake.clear_batch_hold();
    let after_crash = w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!(after_crash.state, BatchState::Checking, "the batch row survives the crash");
    let (handle2, _metrics2, _control2) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
    wait_until("both tasks merge after the batch resumes", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let after = w.batches().await;
    assert_eq!(after.len(), 1, "the same batch row resumed: {after:?}");
    assert_eq!(after[0].id, batch.id);
    assert_eq!(after[0].state, BatchState::Merged);
    assert_eq!(after[0].checkout_dir, batch.checkout_dir);
    assert_eq!(after[0].step, 2);
    assert_eq!(after[0].branch, batch.branch);
    assert_eq!(after[0].head_sha, batch.head_sha);
    let entries_after = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    assert_eq!(
        entries_after.iter().map(|e| e.attempt_id).collect::<Vec<_>>(),
        entries_before.iter().map(|e| e.attempt_id).collect::<Vec<_>>()
    );
    let ran = w.fake.ran();
    for step in ["merge0", "merge1"] {
        let id = format!("batch.{}.{step}", batch.id);
        assert_eq!(ran.iter().filter(|c| c.id == id).count(), 1, "{step} ran once; the journal answered after restart");
    }
    let build_id = ran
        .iter()
        .find(|c| {
            c.tool == "shell"
                && c.input["command"] == "cargo build"
                && c.cwd.as_deref().is_some_and(|d| d.starts_with("gate-batches/"))
        })
        .expect("batch build ran")
        .id
        .clone();
    assert!(build_id.starts_with(&format!("batch.{}.check0-", batch.id)), "{build_id}");
    assert_eq!(ran.iter().filter(|c| c.id == build_id).count(), 1, "the journal answered check0 after restart");
    let lint_ids: HashSet<String> = ran
        .iter()
        .filter(|c| {
            c.tool == "shell"
                && c.input["command"] == "cargo clippy"
                && c.cwd.as_deref().is_some_and(|d| d.starts_with("gate-batches/"))
        })
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(lint_ids.len(), 1, "the resumed check reused the same exec id: {lint_ids:?}");
    assert!(lint_ids.iter().all(|id| id.starts_with(&format!("batch.{}.check1-", batch.id))));
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle2).await;
}

#[tokio::test]
async fn batch_recovers_a_pending_step_branch_pushed_before_record() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let entries = vec![
        NewGateBatchEntry { gate_id: ga, attempt_id: att_a.id, task_id: a.clone(), rank: 0 },
        NewGateBatchEntry { gate_id: gb, attempt_id: att_b.id, task_id: b.clone(), rank: 1 },
    ];
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.run_id, &base, &plan_fp, "w-01", "gate-batches/demo/", "pending", &entries)
        .await
        .unwrap()
        .expect("batch");
    let step_branch = format!("gate/b.{}.0.crash", batch.id);
    assert!(w.ctx.store.gate_batch_begin_step(batch.id, 0, &step_branch).await.unwrap());
    // The worker pushed the step-0 merge before the controller died; record_step never ran.
    let (pushed_base, pushed) = w.bare.merge_into(&format!("task/{a}"), MAIN, &step_branch);
    assert_eq!(pushed_base, base);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after adopting the pending branch", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let batches = w.batches().await;
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].id, batch.id);
    assert_eq!(batches[0].state, BatchState::Merged);
    let ran = w.fake.ran();
    let merge_ids: Vec<String> =
        ran.iter().filter(|c| c.tool == "repo" && c.input["action"] == "merge").map(|c| c.id.clone()).collect();
    assert!(
        !merge_ids.iter().any(|id| id == &format!("batch.{}.merge0", batch.id)),
        "the already-pushed step 0 branch was adopted without rerunning its merge: {merge_ids:?}"
    );
    assert!(merge_ids.iter().any(|id| id == &format!("batch.{}.merge1", batch.id)), "{merge_ids:?}");
    let main = w.main();
    assert!(w.bare.contains(&pushed, &main));
    assert!(w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_restart_landing_finalizes_once_retries_or_supersedes() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    // (a) Crash after CAS: landing state with the head on main finalizes books only.
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, _base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, _entries, head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_landing(batch.id).await.unwrap());
    w.bare.git(&["update-ref", "refs/heads/main", &head]);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the recovered landing finalizes books", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert!(w.fake.ran().is_empty(), "books-only recovery runs no exec: {:?}", w.fake.ran());
    assert_eq!(w.main(), head, "main was not moved again");
    assert_eq!(w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);
    for att in [att_a.id, att_b.id] {
        assert_eq!(w.ctx.store.gate_attempt(att).await.unwrap().unwrap().state, AttemptState::Merged);
    }
    assert_eq!(w.ctx.store.gate_row(ga).await.unwrap().unwrap().state, GateState::Merged);
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one sample, never duplicated");
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap().unwrap().commit, head);

    // (b) Landing with head not on main and base moved: the batch ends, and its members stay ready.
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, _base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, _entries, _head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_landing(batch.id).await.unwrap());
    let base = w.main();
    let external = w.bare.commit_on(MAIN, &base, "someone else's merge");
    // No workers: no other batch starts while we inspect the books.
    w.fake.remove_worker("w-01");
    w.fake.remove_worker("w-02");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the landing batch is superseded", || async {
        w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state == BatchState::Superseded
    })
    .await;
    assert_eq!(w.main(), external, "main keeps the external move");
    for (gate, task, att) in [(&ga, &a, &att_a), (&gb, &b, &att_b)] {
        let stored = w.ctx.store.gate_attempt(att.id).await.unwrap().unwrap();
        assert_eq!((stored.state, stored.moves), (AttemptState::Ready, 0), "what it passed stays passed");
        assert_eq!(w.task_state(task).await, TaskState::Gate, "no terminal task books are written");
        assert_eq!(w.ctx.store.gate_row(*gate).await.unwrap().unwrap().state, GateState::Checking);
    }
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 0);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap(), None);
    assert!(w.fake.ran().is_empty());
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // (c) Landing with head not on main but main still at base: revert to ready and retry.
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, _base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, _entries, head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_landing(batch.id).await.unwrap());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the reverted landing retries and merges", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert_eq!(w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);
    assert_eq!(w.main(), head);
    assert!(w.fake.ran().is_empty(), "landing does not run execs");
}

#[tokio::test]
async fn batch_commit_refuses_if_any_member_state_changed_and_rolls_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, entries, _head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    // A member task leaves the gate before landing: the whole landing must roll back.
    w.ctx.store.set_task_state(&b, TaskState::Paused, None).await.unwrap();
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let committer = GateCommitter::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>, control, metrics);
    let out = committer.land_batch(&batch, &entries).await.unwrap();
    assert!(matches!(out, BatchLandOutcome::Superseded { .. }), "{out:?}");
    assert_eq!(w.main(), base, "main never moved");
    assert_eq!(w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Superseded);
    assert_eq!(w.task_state(&a).await, TaskState::Gate);
    assert_eq!(w.task_state(&b).await, TaskState::Paused, "the moved task is not overwritten");
    assert_eq!(w.ctx.store.gate_row(ga).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(w.ctx.store.gate_row(gb).await.unwrap().unwrap().state, GateState::Checking);
    for att in [att_a.id, att_b.id] {
        assert_eq!(w.ctx.store.gate_attempt(att).await.unwrap().unwrap().state, AttemptState::Ready);
    }
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 0);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap(), None);
    assert!(w.fake.ran().is_empty());
}

#[tokio::test]
async fn batch_audit_sessions_distinct_across_concurrent_members() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let ready = Arc::new(Barrier::new(2));
    let w = world_settings(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
        joint_audit_models(Arc::clone(&ready)),
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after their concurrent audits", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let batches = w.batches().await;
    let fell = |b: &GateBatchRow| !matches!(b.state, BatchState::Merged | BatchState::Superseded);
    assert!(!batches.is_empty() && !batches.iter().any(fell), "they land with a group: {batches:?}");
    let prefixes: HashSet<String> = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "shell" && c.input["command"] == "pwd")
        .filter_map(|c| c.id.strip_suffix(".pwd").map(str::to_owned))
        .collect();
    for (task, gate) in [(&a, ga), (&b, gb)] {
        assert!(
            prefixes.contains(&format!("gate.{task}.{gate}.0.audit1")),
            "each member audit keeps its own prefix: {prefixes:?}"
        );
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        let first = attempts.iter().find(|x| x.attempt_no == 0).unwrap();
        assert_eq!(first.audits, 1, "the audit ran once on the individual candidate");
        assert!(first.checks.iter().any(|c| c.name == "audit" && c.state == "pass"));
        let row = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
        assert_eq!(row.checks_tree_sha.as_deref(), first.tree_sha.as_deref());
        assert!(w.bare.contains(row.commit_sha.as_deref().unwrap(), &w.main()));
    }
    assert!(
        !prefixes.iter().any(|p| p.starts_with("batch.")),
        "the batch itself runs no audit; member audits stay bound to their attempts: {prefixes:?}"
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_cleanup_and_gc_cover_terminal_dirs_and_keep_active_batches() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    // Terminal batch 1 (superseded) with a late step branch under its short prefix.
    let (batch1, _, _) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_supersede(batch1.id, "old batch").await.unwrap());
    let old_branch = format!("gate/b.{}.0.late", batch1.id);
    w.bare.commit_on(&old_branch, &w.main(), "late batch push");
    // Active batch 2 over the same ready attempts, built to `checking` and held on its check.
    let entries = vec![
        NewGateBatchEntry { gate_id: ga, attempt_id: att_a.id, task_id: a.clone(), rank: 0 },
        NewGateBatchEntry { gate_id: gb, attempt_id: att_b.id, task_id: b.clone(), rank: 1 },
    ];
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let batch2 = w
        .ctx
        .store
        .create_gate_batch(w.run_id, &base, &plan_fp, "w-01", "gate-batches/demo/", "active", &entries)
        .await
        .unwrap()
        .unwrap();
    let sorted = w.ctx.store.gate_batch_entries(batch2.id).await.unwrap();
    let mut prev_branch = String::new();
    for (i, entry) in sorted.iter().enumerate() {
        let step_branch = repo::batch_step_branch(batch2.id, i);
        assert!(w.ctx.store.gate_batch_begin_step(batch2.id, u32::try_from(i).unwrap(), &step_branch).await.unwrap());
        let task = w.ctx.store.task(&entry.task_id).await.unwrap().unwrap();
        let into = if i == 0 { MAIN } else { prev_branch.as_str() };
        let (_, commit) = w.bare.merge_into(&repo::task_branch(&task), into, &step_branch);
        let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
        assert!(
            w.ctx
                .store
                .gate_batch_record_step(batch2.id, u32::try_from(i).unwrap(), &commit, &step_branch, &tree, "w-01")
                .await
                .unwrap()
        );
        prev_branch = step_branch;
    }
    assert!(w.ctx.store.gate_batch_begin_checks(batch2.id, &[]).await.unwrap());
    let _hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), Some(Duration::ZERO));
    wait_until("the terminal batch dir is cleaned and the old branch swept while the active batch is kept", || async {
        w.ctx.store.gate_batch(batch1.id).await.unwrap().unwrap().dir_clean
            && !w.has_branch(&old_branch)
            && w.fake.batch_hold_waiting() >= 1
    })
    .await;
    let active = w.ctx.store.gate_batch(batch2.id).await.unwrap().unwrap();
    assert_eq!(active.state, BatchState::Checking);
    assert!(!active.dir_clean, "an active batch directory is never cleaned");
    assert!(w.has_branch(&prev_branch), "the active batch's step branch is never deleted by GC");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &batch1.checkout_dir),
        "the terminal batch directory was cleaned: {cleaned:?}"
    );
    assert!(
        !cleaned.iter().any(|(_, dir)| dir == &active.checkout_dir),
        "the active batch directory was not cleaned: {cleaned:?}"
    );
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // An old cleanup-unsupported worker receives no batch cleanup call and keeps dir_clean = 0.
    let old = world_batch(
        1,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, false)],
    )
    .await;
    let (a, _, ga) = old.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (att_a, base, _, _) = old.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let plan_fp = repo::batch_plan_fingerprint(&old.ctx.settings);
    let failed = old
        .ctx
        .store
        .create_gate_batch(
            old.run_id,
            &base,
            &plan_fp,
            "w-01",
            "gate-batches/demo/",
            "oldworker",
            &[NewGateBatchEntry { gate_id: ga, attempt_id: att_a.id, task_id: a.clone(), rank: 0 }],
        )
        .await
        .unwrap()
        .unwrap();
    assert!(old.ctx.store.gate_batch_fail(failed.id, "old failed").await.unwrap());
    let (handle, _metrics, _control) =
        spawn_scheduler(&old, old.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), Some(Duration::ZERO));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!old.ctx.store.gate_batch(failed.id).await.unwrap().unwrap().dir_clean);
    assert!(old.fake.cleaned.lock().unwrap().is_empty(), "no cleanup was sent to an old worker");
    old.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

// ---- work that builds on other waiting work --------------------------------------------------------

/// A is in the gate and its done-test hangs; B builds on it.
async fn world_of_two_steps() -> (World, [String; 2], [i64; 2], Hold) {
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    let hold = w.fake.set_hold("test a", 0);
    let (a, _, gate_a) = w.add_task("a", &["a.txt"], "a.txt", "a", "test a").await;
    let (b, _, gate_b) = w.add_task_on(&a, "b").await;
    (w, [a, b], [gate_a, gate_b], hold)
}

/// While A is still checked, B is checked on top of it. It lands after A, and only the check of what
/// lands together is run again.
#[tokio::test]
async fn work_on_waiting_work_is_checked_at_once_and_lands_after_it() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, hold) = world_of_two_steps().await;
    let head_a = w.bare.rev(&format!("refs/heads/task/{}", tasks[0]));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B passed", || async {
        w.ctx.store.gate_attempts(gates[1]).await.unwrap().iter().any(|a| a.state == AttemptState::Ready)
    })
    .await;
    assert_eq!(w.only_attempt(gates[1]).await.base_sha, Some(head_a), "it was checked on the work of A");
    assert_eq!(w.only_attempt(gates[0]).await.state, AttemptState::Running);
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(w.task_state(&tasks[1]).await, TaskState::Gate, "it does not land before A");
    hold.permits.add_permits(1);
    wait_until("both are merged", || all_merged(&w, &tasks)).await;
    assert_eq!(w.only_attempt(gates[1]).await.state, AttemptState::Merged, "what it passed stood");
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![tasks[1].clone()])]);
    let landed = async |gate: i64| w.ctx.store.gate_row(gate).await.unwrap().unwrap().commit_sha.unwrap();
    assert!(w.bare.contains(&landed(gates[0]).await, &landed(gates[1]).await));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B passed on top of A, and A is sent back. What B passed says nothing any more: it waits for A to
/// come back, and is checked on what A is then. Nobody blames B.
#[tokio::test]
async fn what_was_found_on_waiting_work_is_void_once_that_is_sent_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, hold) = world_of_two_steps().await;
    w.fake.fail_task_from_attempt(&tasks[0], 0, "cargo build");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B passed", || async {
        w.ctx.store.gate_attempts(gates[1]).await.unwrap().iter().any(|a| a.state == AttemptState::Ready)
    })
    .await;
    hold.permits.add_permits(1);
    wait_until("A is sent back, and B's attempt ends", || async {
        w.task_state(&tasks[0]).await == TaskState::SentBack
            && w.only_attempt(gates[1]).await.state == AttemptState::Superseded
    })
    .await;
    assert_eq!(w.only_attempt(gates[1]).await.cause, "below_moved");
    w.fake.fail_task_attempt_from.lock().unwrap().clear();
    let branch = format!("task/{}", tasks[0]);
    let mended = w.bare.commit_file(&branch, &branch, "a.txt", "a, mended");
    let data = w.ctx.store.task(&tasks[0]).await.unwrap().unwrap().data;
    assert!(w.ctx.store.claim_task(&tasks[0], "builder-01", data).await.unwrap());
    w.ctx.store.gate_enter(w.run_id, &tasks[0]).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("both are merged", || all_merged(&w, &tasks)).await;
    let attempts = w.ctx.store.gate_attempts(gates[1]).await.unwrap();
    assert_eq!(attempts.len(), 2, "it was not checked while A was away: {attempts:?}");
    let newest = attempts.iter().max_by_key(|a| a.id).unwrap();
    assert!(w.bare.contains(&mended, newest.base_sha.as_deref().unwrap()));
    assert_eq!(w.ctx.store.task(&tasks[1]).await.unwrap().unwrap().data.send_backs, 0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B's check fails, and it fails on the work of A alone too: that is neither B's fault nor main's. B is
/// not checked again on the same work of A, and lands once A is on main.
#[tokio::test]
async fn a_failure_that_the_work_below_has_too_blames_nobody() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, hold) = world_of_two_steps().await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.fail_task_from_attempt(&tasks[1], 0, "cargo build");
    *w.fake.fail_without.lock().unwrap() = Some(("nowhere.txt".into(), "cargo build".into()));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B's attempt ends", || async {
        w.ctx.store.gate_attempts(gates[1]).await.unwrap().iter().any(|a| a.state == AttemptState::Superseded)
    })
    .await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let attempt = w.only_attempt(gates[1]).await;
    assert_eq!(attempt.cause, "below_fails");
    assert!(attempt.reason.contains(&format!("fails on task/{}", tasks[0])), "{}", attempt.reason);
    w.fake.fail_task_attempt_from.lock().unwrap().clear();
    *w.fake.fail_without.lock().unwrap() = None;
    hold.permits.add_permits(1);
    wait_until("both are merged", || all_merged(&w, &tasks)).await;
    assert_eq!(w.ctx.store.task(&tasks[1]).await.unwrap().unwrap().data.send_backs, 0);
    let events = w.batch_events().await;
    assert!(!events.iter().any(|e| e.title.contains("red_main")), "nobody hears that main is red: {events:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B does not merge with what A has become: its builder hears at once with whose work.
#[tokio::test]
async fn a_conflict_with_waiting_work_is_told_at_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _, hold) = world_of_two_steps().await;
    *w.fake.conflict.lock().unwrap() = Some(ConflictCfg { branch: format!("task/{}", tasks[1]), stale_once: false });
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
    assert_eq!(w.task_state(&tasks[0]).await, TaskState::Gate);
    let reason = w.ctx.store.gate_reason(&tasks[1]).await.unwrap().unwrap();
    assert!(reason.contains(&format!("Merge task/{} into your branch", tasks[0])), "{reason}");
    hold.permits.add_permits(1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

// ---- what the audit asks for is told while the checks run -------------------------------------------

/// One gate place and a strict auditor. A is audited while its first check hangs.
async fn world_of_a_strict_audit() -> (World, String, i64, Hold) {
    let check = |name: &str, command: &str| Check {
        name: name.into(),
        command: command.into(),
        timeout_secs: 300,
        ..Check::default()
    };
    let checks = vec![check("build", "cargo build"), check("lint", "cargo clippy")];
    let w = world_full(1, checks, None, vec![worker_cfg("w-01", 4, true)], audit_models(Arc::<StrictOnce>::default()))
        .await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (a, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a", "").await;
    (w, a, gate, hold)
}

/// The audit sends A back while its checks run: A is back at once. The checks go on in their place, and
/// what fails in them is added to the reason and told whoever works on A by then.
#[tokio::test]
async fn a_rejection_is_told_while_the_checks_run_and_what_they_find_is_added() {
    let (w, a, gate, hold) = world_of_a_strict_audit().await;
    w.fake.failing.lock().unwrap().insert("cargo clippy".into());
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let live = {
        let told = Arc::clone(&told);
        andaime_controller::run::LiveSessions::none()
            .with_tell(move |task, found| told.lock().unwrap().push((task.to_owned(), found.to_owned())))
    };
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let (control, metrics) = (Arc::new(GateControl::new()), Arc::new(GateMetrics::new()));
    let gate_of_run = Gate::with_control(w.ctx.clone(), exec, control, metrics).with_live(live);
    let handle = tokio::spawn(GateScheduler::new(gate_of_run).with_dir_grace(Duration::ZERO).run());
    wait_until("A is back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    assert_eq!(w.fake.hold_waiting(), 1, "its check still runs");
    let reason = async || w.ctx.store.gate_reason(&a).await.unwrap().unwrap();
    assert_eq!(reason().await, "The audit sent it back:\n- The key is logged.");
    assert!(!w.gate_branches().is_empty(), "a second run of a check needs the merged commit");

    let (b, _, gate_b) = w.add_task("b", &["b.txt"], "b.txt", "b", "").await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(w.ctx.store.gate_attempts(gate_b).await.unwrap().is_empty(), "the gate's only place is taken");
    assert!(w.fake.cleaned.lock().unwrap().is_empty(), "its checkout is in use");

    hold.permits.add_permits(1);
    wait_until("the failed check is told", || async { !told.lock().unwrap().is_empty() }).await;
    let all = reason().await;
    assert!(all.starts_with("The audit sent it back:\n- The key is logged.\n\nIts checks ran on"), "{all}");
    assert!(all.contains("The check `lint` failed"), "{all}");
    let (task, found) = told.lock().unwrap()[0].clone();
    assert!(task == a && found.contains("The check `lint` failed"), "{found}");
    let attempt = w.only_attempt(gate).await;
    assert_eq!((attempt.state, attempt.cause.as_str()), (AttemptState::SentBack, "audit"));
    let ended: Vec<(&str, &str)> = attempt.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(ended, [("build", "pass"), ("lint", "fail"), ("audit", "fail")]);
    let failed = w.ctx.store.failed_gate_checks(w.run_id, 0, 9).await.unwrap();
    assert!(failed.iter().any(|(task, said, _)| *task == a && said.contains("`lint` failed")), "{failed:?}");
    assert_eq!(w.ctx.store.task(&a).await.unwrap().unwrap().data.send_backs, 1, "it is one round");
    wait_until("B is checked", || async { w.task_state(&b).await == TaskState::SentBack }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A new version of A is in the gate before the checks of the old one ended. They are stopped, and the
/// new one has their place.
#[tokio::test]
async fn the_checks_of_a_version_that_was_mended_already_are_stopped() {
    let (w, a, gate, _hold) = world_of_a_strict_audit().await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A is back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    *w.fake.hold.lock().unwrap() = None;
    let branch = format!("task/{a}");
    w.bare.commit_file(&branch, &branch, "a.txt", "a, mended");
    let data = w.ctx.store.task(&a).await.unwrap().unwrap().data;
    assert!(w.ctx.store.claim_task(&a, "builder-01", data).await.unwrap());
    w.ctx.store.gate_enter(w.run_id, &a).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("A is merged", || async { w.task_state(&a).await == TaskState::Merged }).await;
    let stopped = format!("gate.{a}.{gate}.0.");
    assert!(w.fake.abandoned.lock().unwrap().iter().any(|(_, prefix)| *prefix == stopped));
    assert_eq!(w.only_attempt(gate).await.state, AttemptState::SentBack);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a check that builds the same panel eight times kept 68 of 82 busy processors, and a quarter of that was
/// for work that the auditor sent back a few minutes later. Now such a check begins once the auditor approved.
#[tokio::test]
async fn a_check_that_takes_minutes_waits_for_the_auditor() {
    let (w, a, gate, hold) = world_of_a_strict_audit().await;
    hold.permits.add_permits(9);
    let known = json!({"build": {"runs": [290_000, 300_000, 310_000]}, "lint": {"runs": [20_000]}});
    w.ctx.store.set_meta(&format!("pace.{}", w.ctx.settings.project), &known.to_string()).await.unwrap();
    let ran = |command: &str| w.fake.ran_commands().iter().filter(|c| c.contains(command)).count();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A is back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    wait_until("its attempt is over", || async { w.only_attempt(gate).await.state == AttemptState::SentBack }).await;
    assert_eq!(ran("cargo build"), 0, "nobody waits for that any more");

    let branch = format!("task/{a}");
    w.bare.commit_file(&branch, &branch, "a.txt", "a, mended");
    let data = w.ctx.store.task(&a).await.unwrap().unwrap().data;
    assert!(w.ctx.store.claim_task(&a, "builder-01", data).await.unwrap());
    w.ctx.store.gate_enter(w.run_id, &a).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("A is merged", || async { w.task_state(&a).await == TaskState::Merged }).await;
    assert_eq!((ran("cargo build"), ran("cargo clippy") > 0), (1, true));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

// ---- what works for a customer keeps working ---------------------------------------------------------

/// Seen live: one change made the sign-up form ask for more. All checks of the project passed, it landed, and
/// five outcomes were lost until somebody repaired them. Now the batch fails, its parts are tried, and only C
/// goes back, with what the customer could not do.
#[tokio::test]
async fn a_batch_that_breaks_what_worked_is_parted_and_only_the_one_at_fault_goes_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 3, vec![build], None, workers).await;
    w.works(&["A1", "A2"]).await;
    let (tasks, gates) = all_ready(&w, &["a.txt", "b.txt", "c.txt"]).await;
    *w.fake.breaks_outcomes.lock().unwrap() = Some("c.txt".into());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A and B are merged, and C is sent back", || async {
        all_merged(&w, &tasks[..2]).await && w.task_state(&tasks[2]).await == TaskState::SentBack
    })
    .await;
    let main = w.main();
    assert_eq!(["a.txt", "b.txt", "c.txt"].map(|file| w.bare.has_file(&main, file)), [true, true, false]);
    let batches = w.batches_of().await;
    assert_eq!(batches[0], (BatchState::Failed, tasks.clone()), "{batches:?}");
    let failed: Vec<&Vec<String>> =
        batches.iter().filter(|(s, _)| *s == BatchState::Failed).map(|(_, of)| of).collect();
    assert!(failed.iter().all(|of| of.contains(&tasks[2])), "nobody else was ever blamed: {batches:?}");
    let first = &w.batches().await[0].reason;
    let all = tasks.join(", ");
    assert!(first.contains(&format!("worked on main and does not work with {all} merged into it")), "{first}");
    for (task, sent_back) in tasks.iter().zip([0, 0, 1]) {
        assert_eq!(w.send_backs(task).await, sent_back);
    }
    let sent_back = w.only_attempt(gates[2]).await;
    assert_eq!((sent_back.state, sent_back.cause.as_str()), (AttemptState::SentBack, "check"));
    let reason = w.ctx.store.gate_reason(&tasks[2]).await.unwrap().unwrap();
    for part in [
        ": They sign up",
        "1. [works] they open the form",
        "2. [does not work] they have an account",
        "| /api/signup answered 400",
        "Merge main into your branch",
        "has to change: ",
    ] {
        assert!(reason.contains(part), "{part}\n---\n{reason}");
    }
    assert!(!reason.contains("Your branch passed on main as it was"), "{reason}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The project's checks are over in no time, and the trial of what works for a customer takes a quarter of an
/// hour. While one goes on, the changes behind it have their first look and share the next.
#[tokio::test]
async fn what_works_for_a_customer_is_tried_once_for_a_group() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 4, vec![build], None, workers).await;
    w.works(&["A1"]).await;
    let trial = w.fake.set_batch_hold(TRIAL, 0);
    let (a, ..) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A is tried", || async { w.fake.batch_hold_waiting() == 1 }).await;

    // C first: a B that passes before C is in the line has nobody to wait for.
    let look = w.fake.set_hold("test c", 0);
    let (c, ..) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "test c").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("C has its first look", || async { w.fake.hold_waiting() == 1 }).await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("B passed its first look, and C has not", || async {
        let of_b = w.ctx.store.gate_attempts(gb).await.unwrap();
        of_b.iter().any(|a| a.state == AttemptState::Ready) && w.fake.hold_waiting() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.batches_of().await, [(BatchState::Checking, vec![a.clone()])], "B waits for C");
    look.permits.add_permits(1);
    wait_until("the two are tried together", || async { w.fake.batch_hold_waiting() == 2 }).await;
    assert_eq!(w.batches_of().await[1], (BatchState::Checking, vec![b.clone(), c.clone()]));

    trial.permits.add_permits(1);
    wait_until("all of them land", || async { all_merged(&w, &[a.clone(), b.clone(), c.clone()]).await }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Two changes pass beside each other, each with all that works, and one lands. What the other makes of the main
/// that has it now is tried in short: here the product does not work with both of them.
#[tokio::test]
async fn what_breaks_only_together_does_not_land() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 2, vec![build], None, workers).await;
    w.works(&["A1"]).await;
    let trial = w.fake.set_batch_hold(TRIAL, 0);
    *w.fake.breaks_outcomes.lock().unwrap() = Some("a.txt+b.txt".into());
    let (a, ..) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first is tried", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let (b, ..) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("both are tried, each by itself", || async { w.fake.batch_hold_waiting() == 2 }).await;
    w.fake.clear_batch_hold();
    trial.permits.add_permits(1);
    wait_until("one lands, and the other goes back", || async {
        let states = [w.task_state(&a).await, w.task_state(&b).await];
        states.contains(&TaskState::Merged) && states.contains(&TaskState::SentBack)
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A single change that passed on the very main it lands on is tried too. It needs no other check again.
#[tokio::test]
async fn a_change_that_would_land_alone_is_tried_as_well() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=2).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(2, 3, vec![build], None, workers).await;
    w.works(&["A1"]).await;
    *w.fake.breaks_outcomes.lock().unwrap() = Some("bad.txt".into());
    let (bad, ..) = w.add_task("bad", &["bad.txt"], "bad.txt", "x\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("it is sent back", || async { w.task_state(&bad).await == TaskState::SentBack }).await;
    let (good, ..) = w.add_task("good", &["good.txt"], "good.txt", "x\n", "").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("the other lands", || async { w.task_state(&good).await == TaskState::Merged }).await;
    assert_eq!(w.batches_of().await, [(BatchState::Failed, vec![bad]), (BatchState::Merged, vec![good])]);
    let on_main = w.fake.ran().iter().filter(|c| c.id.ends_with(".main.A1.1")).count();
    assert_eq!(on_main, 1, "main is tried on the same worker before the one goes back, and else not");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
