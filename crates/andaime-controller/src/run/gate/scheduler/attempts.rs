//! The attempts at work: each has a runner of its own, and what a restart cut short goes on.

use super::{AttemptDone, AttemptHandle, GateScheduler};
use crate::run::gate::attempt::run_attempt;
use crate::run::gate::{AttemptOutcome, GateError, MoveDelta};
use crate::run::repo;
use andaime_store::{AttemptState, BatchState, GateAttemptRow, GateBatchRow, GateRow, GateState, TaskRow, TaskState};
use futures::FutureExt as _;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use tokio::time::Instant;

/// What the landing lane did in one pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Lane {
    /// It has nothing to do, or as many batches run as may.
    #[default]
    Idle,
    /// Ready attempts need a batch, and there is no room for it yet: the next room is its own.
    Waiting,
    /// A batch was created and its runner spawned.
    Started,
}

impl Lane {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Started => "started",
        }
    }
}

/// What the workers check as attempts are resumed.
struct Hosts {
    /// What each worker hosts, spawned attempts and batches: stored Running rows past what it may
    /// host are superseded cleanly.
    hosted: HashMap<String, u32>,
    per_worker: u32,
    /// How many single attempts may run. A batch occupies one effective slot of the run; batched member
    /// attempts are excluded from single-attempt occupancy while batched (audit P0-10).
    most: usize,
}

impl Hosts {
    fn full(&self, worker: &str) -> bool {
        self.hosted.get(worker).is_some_and(|n| *n >= self.per_worker)
    }
}

impl GateScheduler {
    /// Resumes stored active attempts: ready/landing through the committer; running on their
    /// stored worker/dir/branch/exec ids when valid and within the effective cap.
    pub(super) async fn resume_active(&mut self, kill: bool) -> Result<(), GateError> {
        let cap = self.cap_to_resume(kill);
        let run_id = self.gate.ctx.run_id;
        let batches = self.gate.ctx.store.active_gate_batches(run_id).await?;
        let member_ids = Self::members_of(&batches);
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await?;
        let mut hosts = self.hosts(cap, &batches, &active);
        for attempt in active {
            if self.handles.contains_key(&attempt.id) || member_ids.contains(&attempt.id) {
                continue;
            }
            let Some((entry, task)) = self.whose(&attempt).await? else { continue };
            if entry.state != GateState::Checking || task.state != TaskState::Gate {
                self.gate
                    .committer
                    .supersede(&attempt, "invalid_state", "the gate entry or task moved", MoveDelta::NONE, 0)
                    .await?;
                continue;
            }
            match attempt.state {
                // They land through the landing lane, or after the batch that was running
                // when the parallel switch was turned off.
                AttemptState::Ready | AttemptState::Landing if self.pooled(kill) || !batches.is_empty() => {}
                AttemptState::Ready | AttemptState::Landing => {
                    let out = self.gate.committer.land(&attempt, &entry, &task).await?;
                    self.apply_land(&entry, &task, &attempt, out).await?;
                }
                AttemptState::Running => self.run_again(attempt, entry, task, &mut hosts).await?,
                _ => {}
            }
        }
        Ok(())
    }

    /// How many may be at work as they are resumed: what went on beyond the settings goes on.
    fn cap_to_resume(&self, kill: bool) -> usize {
        if kill || self.parallelism < 2 {
            self.effective_cap(kill)
        } else {
            self.parallelism.saturating_mul(2).min(self.worker_room().max(1))
        }
    }

    /// Who hosts what, with the runners there are of `active` and the `batches` at work.
    fn hosts(&self, cap: usize, batches: &[GateBatchRow], active: &[GateAttemptRow]) -> Hosts {
        let batched = Self::at_work(batches).map(|b| &b.worker_id);
        let spawned = active.iter().filter(|a| self.handles.contains_key(&a.id)).map(|a| &a.worker_id);
        let mut hosted: HashMap<String, u32> = HashMap::new();
        for worker in batched.chain(spawned).flatten().filter(|w| !w.is_empty()) {
            *hosted.entry(worker.clone()).or_default() += 1;
        }
        Hosts { hosted, per_worker: self.per_worker(), most: cap.saturating_sub(Self::at_work(batches).count()) }
    }

    /// The entry and the task of `attempt`. One whose entry or task is gone ends.
    pub(super) async fn whose(&self, attempt: &GateAttemptRow) -> Result<Option<(GateRow, TaskRow)>, GateError> {
        let store = &self.gate.ctx.store;
        let gone = match store.gate_row(attempt.gate_id).await? {
            Some(entry) => match store.task(&entry.task_id).await? {
                Some(task) => return Ok(Some((entry, task))),
                None => "the task no longer exists",
            },
            None => "the gate entry no longer exists",
        };
        self.gate.committer.supersede(attempt, "orphaned", gone, MoveDelta::NONE, 0).await?;
        Ok(None)
    }

    /// Gives a running attempt a runner again on the worker it began on. If that cannot be, it is given up.
    async fn run_again(
        &mut self,
        attempt: GateAttemptRow,
        entry: GateRow,
        task: TaskRow,
        hosts: &mut Hosts,
    ) -> Result<(), GateError> {
        if self.retry_after.get(&attempt.gate_id).is_some_and(|t| *t > Instant::now()) {
            return Ok(());
        }
        let worker = attempt.worker_id.clone().unwrap_or_default();
        if let Some((cause, reason)) = self.out_of_date(&attempt, &task, &worker).await? {
            let row = self.gate.give_up(&attempt, cause, &reason).await?;
            self.gate.hold_if_bounded(&entry, &task, cause, row.as_ref(), &reason).await?;
            return Ok(());
        }
        if hosts.full(&worker) {
            let reason = format!("worker {worker} already checks as many gate attempts as it may");
            let row = self.gate.give_up(&attempt, "worker_conflict", &reason).await?;
            self.gate.hold_if_bounded(&entry, &task, "worker_conflict", row.as_ref(), &reason).await?;
            return Ok(());
        }
        if self.handles.len() >= hosts.most {
            return Ok(());
        }
        *hosts.hosted.entry(worker).or_default() += 1;
        self.spawn_attempt(attempt, entry, task);
        Ok(())
    }

    /// What is no longer as it was when `attempt` began on `worker`, as the cause and the reason to give it up.
    async fn out_of_date(
        &self,
        attempt: &GateAttemptRow,
        task: &TaskRow,
        worker: &str,
    ) -> Result<Option<(&'static str, String)>, GateError> {
        if !self.gate.keeps(worker) {
            return Ok(Some(("worker_gone", format!("the gate worker {worker} cannot host the gate now"))));
        }
        if attempt.plan_fp != repo::plan_fingerprint(&self.gate.ctx.settings, task) {
            return Ok(Some(("plan_changed", "the check plan changed while the attempt ran".to_owned())));
        }
        if self.gate.env_tag(worker) != attempt.env_tag && !self.gate.exec.away(worker) {
            let reason = "the gate worker's environment changed while the attempt ran".to_owned();
            return Ok(Some(("env_changed", reason)));
        }
        let Some(head) = attempt.task_head_sha.as_deref() else { return Ok(None) };
        let branch = repo::task_branch(task);
        let now_head = self.gate.ctx.repos.rev(self.gate.project(), &branch).await?;
        if now_head.as_deref() == Some(head) {
            return Ok(None);
        }
        Ok(Some(("task_branch_changed", format!("the task branch {branch} moved while the attempt ran"))))
    }

    pub(super) fn spawn_attempt(&mut self, attempt: GateAttemptRow, entry: GateRow, task: TaskRow) {
        let attempt_id = attempt.id;
        let handle = AttemptHandle { gate_id: attempt.gate_id, attempt_id };
        self.handles.insert(attempt_id, handle.clone());
        let ctx = self.gate.ctx.clone();
        let exec = std::sync::Arc::clone(&self.gate.exec);
        let metrics = std::sync::Arc::clone(&self.gate.metrics);
        let committer = std::sync::Arc::clone(&self.gate.committer);
        let abort = self.running.spawn(async move {
            let run = Box::pin(run_attempt(&ctx, &exec, &metrics, &committer, attempt, entry, task));
            let outcome = AssertUnwindSafe(run)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| AttemptOutcome::Infra(GateError::Worker("the gate attempt task panicked".into())));
            AttemptDone { handle, outcome }
        });
        self.task_attempts.insert(abort.id(), attempt_id);
        self.runners.insert(attempt_id, abort);
    }

    /// The active attempts, and as running ones those whose task an audit sent back while their checks
    /// go on: these keep their place until then. Once a new version of the task is in the gate, the
    /// checks of the old one say nothing any more and are stopped.
    pub(super) async fn attempts_at_work(&mut self) -> Result<Vec<GateAttemptRow>, GateError> {
        let store = self.gate.ctx.store.clone();
        let mut attempts = store.active_gate_attempts(self.gate.ctx.run_id).await?;
        self.runners.retain(|id, _| self.handles.contains_key(id));
        let known: HashSet<i64> = attempts.iter().map(|a| a.id).collect();
        let ended: Vec<i64> = self.handles.keys().filter(|id| !known.contains(id)).copied().collect();
        for id in ended {
            let Some(row) = store.gate_attempt(id).await? else { continue };
            if !matches!(row.state, AttemptState::SentBack | AttemptState::Held) {
                continue;
            }
            if !store.task(&row.task_id).await?.is_some_and(|t| t.state == TaskState::Gate) {
                attempts.push(GateAttemptRow { state: AttemptState::Running, ..row });
                continue;
            }
            if let Some(runner) = self.runners.remove(&id) {
                runner.abort();
            }
            self.handles.remove(&id);
            let worker = row.worker_id.clone().unwrap_or_default();
            let prefix = crate::run::gate::attempt_exec_prefix(&row.task_id, row.gate_id, row.attempt_no);
            let _ = self.gate.exec.abandon_prefix(&worker, &prefix, "a new version of the task is in the gate").await;
            self.gate.told_late(&row, None).await?;
        }
        Ok(attempts)
    }

    /// The batches that are checked now, not those that passed and land.
    pub(super) fn at_work(batches: &[GateBatchRow]) -> impl Iterator<Item = &GateBatchRow> {
        batches.iter().filter(|b| matches!(b.state, BatchState::Constructing | BatchState::Checking))
    }
}
