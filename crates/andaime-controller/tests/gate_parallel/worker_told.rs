//! What a test tells the pretend workers to do, and what it asks them after.

use crate::worker::{ConflictAfterMove, Hold, ParallelFake, WorkerCfg, is_on_main};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::ExecCall;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Notify, Semaphore};

impl ParallelFake {
    pub(super) fn fail_clean(&self, worker: &str) {
        self.clean_fail.lock().unwrap().insert(worker.to_owned());
    }

    pub(super) fn cfg(&self, worker: &str) -> Option<WorkerCfg> {
        self.workers.lock().unwrap().iter().find(|w| w.id == worker).cloned()
    }

    pub(super) fn remove_worker(&self, worker: &str) {
        self.workers.lock().unwrap().retain(|w| w.id != worker);
    }

    pub(super) fn ran(&self) -> Vec<ExecCall> {
        self.ran.lock().unwrap().clone()
    }

    pub(super) fn ran_commands(&self) -> Vec<String> {
        self.ran()
            .iter()
            .filter(|c| c.tool == "shell" && c.input["command"].as_str() != Some("pwd"))
            .map(|c| c.input["command"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    pub(super) fn set_hold(&self, command: &str, permits: usize) -> Hold {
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
    pub(super) fn set_worker_hold(&self, worker: &str, command: &str, permits: usize) -> Hold {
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

    pub(super) fn clear_hold(&self) {
        *self.hold.lock().unwrap() = None;
    }

    pub(super) fn hold_waiting(&self) -> usize {
        self.hold.lock().unwrap().as_ref().map_or(0, |h| h.waiting.load(Ordering::SeqCst))
    }

    pub(super) fn set_delay(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::SeqCst);
    }

    pub(super) fn fail_batches_with(&self, file: &str, command: &str) {
        self.fail_batches_with_all(&[file], command);
    }

    pub(super) fn fail_batches_with_all(&self, files: &[&str], command: &str) {
        let files = files.iter().map(|f| (*f).to_owned()).collect();
        *self.fail_batches_with.lock().unwrap() = Some((files, command.to_owned()));
    }

    /// Whether `command`, run for the batch that `call` belongs to, fails there.
    pub(super) fn fails_in_batch(&self, call: &ExecCall, command: &str) -> bool {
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
    pub(super) fn fail_without(&self, file: &str, command: &str) {
        self.own_checkouts.store(true, Ordering::SeqCst);
        *self.fail_without.lock().unwrap() = Some((file.to_owned(), command.to_owned()));
    }

    pub(super) fn fails_on_main(&self, call: &ExecCall, command: &str) -> bool {
        let Some((file, failing)) = self.fail_without.lock().unwrap().clone() else { return false };
        let head = if is_on_main(call) { Some(MAIN.to_owned()) } else { self.batch_head(call) };
        failing == command && head.is_some_and(|head| !self.bare.has_file(&head, &file))
    }

    /// `task` does not merge with anything that has `with`, a commit.
    pub(super) fn clash(&self, task: &str, with: &str) {
        self.clashes.lock().unwrap().push((format!("task/{task}"), with.to_owned()));
    }

    pub(super) fn fail_task_from_attempt(&self, task: &str, attempt_no: u32, command: &str) {
        self.fail_task_attempt_from.lock().unwrap().push((task.to_owned(), attempt_no, command.to_owned()));
    }

    pub(super) fn conflict_after_main_moves(&self, branch: &str, base_main: &str) {
        *self.conflict_after_move.lock().unwrap() =
            Some(ConflictAfterMove { branch: branch.to_owned(), base_main: base_main.to_owned() });
    }

    pub(super) fn move_main_on_next_batch_checks(&self, times: usize) {
        self.move_main_on_batches_left.store(times, Ordering::SeqCst);
    }

    pub(super) fn set_batch_hold(&self, command: &str, permits: usize) -> Hold {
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

    pub(super) fn clear_batch_hold(&self) {
        *self.batch_hold.lock().unwrap() = None;
    }

    pub(super) fn batch_hold_waiting(&self) -> usize {
        self.batch_hold.lock().unwrap().as_ref().map_or(0, |h| h.waiting.load(Ordering::SeqCst))
    }

    pub(super) fn move_main_on_next_checks(&self, times: usize) {
        self.move_main_left.store(times, Ordering::SeqCst);
    }

    pub(super) fn set_disk_error(&self, on: bool) {
        self.disk_error.store(on, Ordering::SeqCst);
    }

    pub(super) fn panic_next_check(&self) {
        self.panic_once.store(true, Ordering::SeqCst);
    }

    pub(super) fn set_error_on_removed(&self, on: bool) {
        self.error_on_removed.store(on, Ordering::SeqCst);
    }

    pub(super) fn set_gone_calls(&self, calls: usize) {
        self.gone_calls.store(calls, Ordering::SeqCst);
    }

    pub(super) fn set_repo_hold(&self, branch: &str, permits: usize) -> Hold {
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

    pub(super) fn clear_repo_hold(&self) {
        *self.repo_hold.lock().unwrap() = None;
    }

    pub(super) fn repo_hold_waiting(&self) -> usize {
        self.repo_hold.lock().unwrap().as_ref().map_or(0, |(_, h)| h.waiting.load(Ordering::SeqCst))
    }

    pub(super) fn max_in_check(&self) -> usize {
        self.max_in_check.load(Ordering::SeqCst)
    }

    pub(super) fn reset_max_in_check(&self) {
        self.max_in_check.store(self.in_check.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}
