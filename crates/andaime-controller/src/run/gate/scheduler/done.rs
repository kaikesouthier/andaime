//! An attempt ended: its task lands, goes back to its owner, or waits for its turn.

use super::{AttemptDone, AttemptHandle, GateScheduler, RedMain, baseline_backoff};
use crate::git::MAIN;
use crate::run::RunEvent;
use crate::run::gate::failure::{self, FailureClass, class_of};
use crate::run::gate::{
    AttemptOutcome, GateError, LandOutcome, MoveDelta, MoveKind, RETRY_AFTER, Step, UnmergedCause, UnmergedOutcome,
    below, move_cause,
};
use andaime_store::{GateAttemptRow, GateRow, Level, TaskRow};
use tokio::task::{Id as TaskId, JoinError};
use tokio::time::Instant;

/// An attempt that ended, and what it was for.
#[derive(Clone, Copy)]
struct Of<'a> {
    attempt: &'a GateAttemptRow,
    entry: &'a GateRow,
    task: &'a TaskRow,
}

impl GateScheduler {
    pub(super) async fn on_join(&mut self, res: Result<(TaskId, AttemptDone), JoinError>) {
        match res {
            Ok((task_id, done)) => {
                self.task_attempts.remove(&task_id);
                if let Err(e) = self.handle_done(done).await {
                    tracing::warn!(error = %e, "the gate could not apply a finished attempt");
                }
            }
            Err(e) => {
                let mapped = self.task_attempts.remove(&e.id());
                if e.is_cancelled() {
                    if let Some(attempt_id) = mapped {
                        self.handles.remove(&attempt_id);
                    }
                    return;
                }
                // The spawned task panicked or was aborted: its handle must not stay in
                // `handles` forever (the gate would treat the attempt as busy/running for good).
                tracing::warn!(error = %e, "a gate attempt task failed");
                if let Some(attempt_id) = mapped {
                    let handle = self.handles.get(&attempt_id).cloned();
                    let gate_id = match handle.as_ref() {
                        Some(h) => Some(h.gate_id),
                        None => self.gate.ctx.store.gate_attempt(attempt_id).await.ok().flatten().map(|a| a.gate_id),
                    };
                    if let Some(gate_id) = gate_id {
                        let done = AttemptDone {
                            handle: AttemptHandle { gate_id, attempt_id },
                            outcome: AttemptOutcome::Infra(GateError::Worker(format!(
                                "the gate attempt task failed: {e}"
                            ))),
                        };
                        if let Err(e2) = self.handle_done(done).await {
                            tracing::warn!(error = %e2, "the gate could not retire a failed attempt task");
                        }
                    } else {
                        self.handles.remove(&attempt_id);
                    }
                }
            }
        }
    }

    /// Applies how an attempt ended to its entry and its task.
    async fn handle_done(&mut self, done: AttemptDone) -> Result<(), GateError> {
        self.handles.remove(&done.handle.attempt_id);
        let Some(attempt) = self.gate.ctx.store.gate_attempt(done.handle.attempt_id).await? else {
            return Ok(());
        };
        if let AttemptOutcome::Told { late } = &done.outcome {
            return self.gate.told_late(&attempt, late.as_deref()).await;
        }
        if !attempt.state.is_active() {
            return Ok(());
        }
        let Some((entry, task)) = self.whose(&attempt).await? else { return Ok(()) };
        let of = Of { attempt: &attempt, entry: &entry, task: &task };
        match done.outcome {
            AttemptOutcome::Ready { .. } => self.passed(of).await,
            AttemptOutcome::Conflict { base, onto, files } => {
                let whose = (&attempt, &entry, &task);
                let out = self.gate.committer.conflict(whose, (&onto, &base), &files).await?;
                self.apply_unmerged(&entry, &task, &attempt, out).await
            }
            AttemptOutcome::SentBack { reason, cause, .. } => {
                self.not_merged(of, crate::run::gate::unmerged_cause(cause), &reason).await
            }
            AttemptOutcome::Held { reason, .. } => self.not_merged(of, UnmergedCause::AuditNoVerdict, &reason).await,
            AttemptOutcome::Stale { .. } => self.main_moved(of).await,
            AttemptOutcome::WorkerGone(why) => self.worker_gone(of, &why).await,
            AttemptOutcome::Infra(e) => self.could_not_check(of, &e.to_string()).await,
            AttemptOutcome::Wait(why) => {
                tracing::info!(%why, "the merge gate waits");
                self.retry_later(&entry);
                Ok(())
            }
            AttemptOutcome::Paused | AttemptOutcome::Stopped | AttemptOutcome::Told { .. } => Ok(()),
            AttemptOutcome::Superseded { cause, reason } => self.superseded(of, cause, &reason).await,
        }
    }

    /// It passed: it lands, now or when its turn comes.
    async fn passed(&mut self, of: Of<'_>) -> Result<(), GateError> {
        let batch_active = self.gate.ctx.store.active_gate_batch(self.gate.ctx.run_id).await?.is_some();
        if self.pooled(self.last_kill) || batch_active {
            // It lands through the landing lane, or after the batch that was running when
            // the parallel switch was turned off.
            self.gate.ctx.emit(RunEvent::Gate);
            return Ok(());
        }
        let out = self.gate.committer.land(of.attempt, of.entry, of.task).await?;
        self.apply_land(of.entry, of.task, of.attempt, out).await
    }

    /// It does not merge as it is, for a reason that its task has to do with.
    async fn not_merged(&mut self, of: Of<'_>, cause: UnmergedCause, reason: &str) -> Result<(), GateError> {
        let out = self.gate.committer.unmerged(of.attempt, of.entry, of.task, cause, reason, None).await?;
        self.apply_unmerged(of.entry, of.task, of.attempt, out).await
    }

    /// Main is not where it was when the attempt began, so what was checked is not what would land.
    async fn main_moved(&mut self, of: Of<'_>) -> Result<(), GateError> {
        let new_main = self.gate.ctx.repos.rev(self.gate.project(), MAIN).await?.unwrap_or_default();
        let kind = self.gate.committer.classify_main(&new_main).await?;
        let (cause, reason) = move_cause(kind, &of.task.id, &new_main);
        self.gate.committer.supersede(of.attempt, cause, &reason, MoveDelta::of(kind), 0).await?;
        self.after_move(of.entry, of.task, of.attempt.id, kind).await
    }

    /// Something around the checks failed, which is not the task's fault: they run again, a few times.
    async fn could_not_check(&mut self, of: Of<'_>, why: &str) -> Result<(), GateError> {
        let task = of.task;
        let row = self.gate.committer.supersede(of.attempt, "infra", why, MoveDelta::NONE, 1).await?;
        let failures = row.as_ref().map_or(1, |r| r.failures);
        self.gate.metrics.record_failure_class(FailureClass::WorkerInfra.as_str());
        let title = format!("The gate could not check {}", task.id);
        self.gate.event(Level::Warn, &task.id, title, why.to_owned()).await;
        if !self.gate.hold_after_fault(of.entry, task, "infra", Some(of.attempt.id), failures, why).await? {
            self.retry_later(of.entry);
        }
        Ok(())
    }

    /// The worker of the attempt went away. Its failure counts toward the entry's bound; the
    /// entry waits for another worker, or is held once the streak reaches [`super::HOLD_AFTER`].
    async fn worker_gone(&mut self, of: Of<'_>, why: &str) -> Result<(), GateError> {
        let Of { attempt, entry, task } = of;
        let row = self.gate.give_up(attempt, "worker_gone", why).await?;
        if self.gate.hold_if_bounded(entry, task, "worker_gone", row.as_ref(), why).await? {
            return Ok(());
        }
        // A worker that is gone from the eligible set is not chosen again, so another one (if
        // any) takes the entry at once. One that still claims to host the gate must not be asked
        // in a tight loop: wait before the next attempt.
        let still_there = attempt.worker_id.as_deref().is_some_and(|w| self.gate.eligible().iter().any(|e| e == w));
        if still_there {
            self.retry_later(entry);
        }
        Ok(())
    }

    /// It says nothing of the task. When its entry gets another attempt depends on why.
    async fn superseded(&mut self, of: Of<'_>, cause: &'static str, reason: &str) -> Result<(), GateError> {
        let Of { attempt, entry, task } = of;
        let bounded = failure::bounds_retries(cause);
        let row = self.gate.committer.supersede(attempt, cause, reason, MoveDelta::NONE, u32::from(bounded)).await?;
        let class = class_of(cause);
        self.gate.metrics.record_failure_class(class.as_str());
        if cause == "worker_fault" || cause == "worker_lost_checkout" {
            self.rest_worker(attempt, cause);
            self.bounded_fault(entry, task, row.as_ref(), cause, reason).await?;
        } else if cause == "baseline_red_main" {
            // The configured check fails on main too: never charged to the task and never held as
            // its fault; the entry keeps waiting on main with a backoff. After
            // `BASELINE_TELL_AFTER` tries on that main the owner is told again that main itself
            // needs repair.
            self.note_red_main(&task.id, reason).await;
            let base = attempt.base_sha.clone().unwrap_or_default();
            self.wait_for_main(entry, base.clone());
            let tries = self.gate.baseline_tries(entry, &base).await?;
            self.gate.tell_main_still_red(&task.id, "entry", &base, tries, reason).await;
        } else if cause == below::FAILS {
            self.red_below.insert(entry.id, attempt.base_sha.clone().unwrap_or_default());
        } else {
            if class == FailureClass::Environment {
                self.say_environment_fault(task, reason).await;
            }
            if bounded {
                self.bounded_fault(entry, task, row.as_ref(), cause, reason).await?;
            }
        }
        Ok(())
    }

    /// Applies the bound after a bounded non-task fault superseded the attempt: holds the entry
    /// at `HOLD_AFTER`, else backs off `RETRY_AFTER`. Never charges a task's send-back budget.
    async fn bounded_fault(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        row: Option<&GateAttemptRow>,
        cause: &str,
        why: &str,
    ) -> Result<bool, GateError> {
        if self.gate.hold_if_bounded(entry, task, cause, row, why).await? {
            return Ok(true);
        }
        self.retry_later(entry);
        Ok(false)
    }

    /// The worker of `attempt` takes nothing new for a while.
    fn rest_worker(&mut self, attempt: &GateAttemptRow, cause: &str) {
        let Some(worker) = attempt.worker_id.as_deref().filter(|w| !w.is_empty()) else { return };
        let rest = self.resting.fault(worker, Instant::now());
        tracing::warn!(worker, minutes = rest.as_secs() / 60, cause, "a worker rests from the gate's work");
    }

    /// Lets the entry wait after a check failed on `main` too: longer each time it does on the same one.
    fn wait_for_main(&mut self, entry: &GateRow, main: String) {
        let red = self.red_main.entry(entry.id).or_insert(RedMain { main: String::new(), tries: 0 });
        if red.main != main {
            *red = RedMain { main, tries: 0 };
        }
        red.tries = red.tries.saturating_add(1);
        self.retry_after.insert(entry.id, Instant::now() + baseline_backoff(red.tries));
    }

    /// A configured check/done-test whose command cannot run in the environment:
    /// not charged to the task; back off and retry once the environment is fixed.
    async fn say_environment_fault(&self, task: &TaskRow, reason: &str) {
        if self.gate.note_fault(&format!("env:{reason}")) {
            let title = "gate.environment_fault".into();
            self.gate.event(Level::Warn, &task.id, title, reason.to_owned()).await;
            self.gate.escalate("gate", format!("{}: {reason}", task.id));
        }
    }

    /// The entry gets no other attempt for a moment.
    fn retry_later(&mut self, entry: &GateRow) {
        self.retry_after.insert(entry.id, Instant::now() + RETRY_AFTER);
    }

    pub(super) async fn apply_land(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt: &GateAttemptRow,
        out: LandOutcome,
    ) -> Result<(), GateError> {
        match out {
            LandOutcome::Merged { .. } | LandOutcome::Paused | LandOutcome::Refused { .. } => Ok(()),
            LandOutcome::Superseded { .. } => {
                // The landing lane may supersede for a bounded fault too (a worker's merge
                // candidate vanished): apply the same bound as for an attempt's own outcome.
                if let Some(row) = self.gate.ctx.store.gate_attempt(attempt.id).await? {
                    self.gate.hold_if_bounded(entry, task, &row.cause, Some(&row), &row.reason).await?;
                }
                Ok(())
            }
            LandOutcome::Stale { kind, .. } => self.after_move(entry, task, attempt.id, kind).await,
        }
    }

    pub(super) async fn apply_unmerged(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt: &GateAttemptRow,
        out: UnmergedOutcome,
    ) -> Result<(), GateError> {
        match out {
            UnmergedOutcome::SentBack { .. } | UnmergedOutcome::Held { .. } | UnmergedOutcome::Superseded { .. } => {
                Ok(())
            }
            UnmergedOutcome::Stale { kind, .. } => self.after_move(entry, task, attempt.id, kind).await,
        }
    }

    pub(super) async fn after_move(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt_id: i64,
        kind: MoveKind,
    ) -> Result<(), GateError> {
        let serial = self.effective_cap(self.last_kill) <= 1;
        let step = self.gate.after_move(entry, task, attempt_id, kind, serial).await?;
        match step {
            Some(Step::Wait(_)) => {
                self.retry_later(entry);
            }
            Some(Step::Done) => {}
            _ => {
                if kind == MoveKind::Sibling {
                    self.retry_promoted.insert(entry.id);
                }
            }
        }
        Ok(())
    }
}
