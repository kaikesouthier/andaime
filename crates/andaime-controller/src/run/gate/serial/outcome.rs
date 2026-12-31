//! An attempt of the entry ended: that ends its turn, or the next try begins at once.

use super::{Step, Stepped, Turn, wait};
use crate::git::MAIN;
use crate::run::gate::end::End;
use crate::run::gate::failure::{self, FailureClass, class_of};
use crate::run::gate::{
    AttemptOutcome, Gate, GateError, LandOutcome, MoveDelta, MoveKind, UnmergedCause, UnmergedOutcome, move_cause,
    unmerged_cause,
};
use andaime_store::{GateAttemptRow, GateRow, Level, TaskRow};

impl Gate {
    /// Applies how `attempt` ended.
    pub(super) async fn apply(&mut self, turn: &Turn, attempt: &GateAttemptRow, outcome: AttemptOutcome) -> Stepped {
        let Turn { entry, task, .. } = turn;
        match outcome {
            AttemptOutcome::Ready { .. } => self.lands(turn, attempt).await,
            AttemptOutcome::Conflict { base, onto, files } => {
                let told = self.committer.conflict((attempt, entry, task), (&onto, &base), &files);
                let out = Box::pin(told).await?;
                self.not_landed(turn, attempt, out).await
            }
            AttemptOutcome::SentBack { reason, cause, .. } => {
                self.unmerged(turn, attempt, unmerged_cause(cause), &reason).await
            }
            AttemptOutcome::Held { reason, .. } => {
                self.unmerged(turn, attempt, UnmergedCause::AuditNoVerdict, &reason).await
            }
            AttemptOutcome::Stale { .. } => self.main_moved(turn, attempt).await,
            AttemptOutcome::WorkerGone(why) => {
                let row = self.give_up(attempt, "worker_gone", &why).await?;
                if self.hold_if_bounded(&turn.entry, &turn.task, "worker_gone", row.as_ref(), &why).await? {
                    return Err(End::With(Step::Done));
                }
                // A worker gone from the eligible set is not chosen again, so another one (if
                // any) takes the entry at once. One that still claims to host the gate is waited
                // for instead of being asked again in a tight loop.
                let eligible = self.eligible();
                let still_there = attempt.worker_id.as_deref().is_some_and(|w| eligible.iter().any(|e| e == w));
                if still_there || eligible.is_empty() {
                    return Err(wait(why));
                }
                Ok(())
            }
            AttemptOutcome::Infra(e) => self.not_checked(turn, attempt, &e).await,
            AttemptOutcome::Wait(why) => Err(wait(why)),
            AttemptOutcome::Paused => Err(End::With(Step::Paused)),
            AttemptOutcome::Stopped => Err(End::With(Step::Stopped)),
            AttemptOutcome::Told { late } => {
                Box::pin(self.told_late(attempt, late.as_deref())).await?;
                Err(End::With(Step::Done))
            }
            AttemptOutcome::Superseded { cause, reason } => self.superseded(turn, attempt, cause, reason).await,
        }
    }

    /// Lands an attempt that passed, on what its entry and its task are by now.
    pub(super) async fn lands(&mut self, turn: &Turn, attempt: &GateAttemptRow) -> Stepped {
        let store = &self.ctx.store;
        let entry = store.gate_row(turn.entry.id).await?.unwrap_or_else(|| turn.entry.clone());
        let task = store.task(&turn.task.id).await?.unwrap_or_else(|| turn.task.clone());
        match Box::pin(self.committer.land(attempt, &entry, &task)).await? {
            LandOutcome::Merged { .. } => Err(End::With(Step::Done)),
            LandOutcome::Paused => Err(End::With(Step::Paused)),
            LandOutcome::Stale { kind, .. } => self.moved(&entry, &task, attempt, kind).await,
            LandOutcome::Superseded { .. } => {
                if let Some(row) = self.ctx.store.gate_attempt(attempt.id).await?
                    && self.hold_if_bounded(&entry, &task, &row.cause, Some(&row), &row.reason).await?
                {
                    return Err(End::With(Step::Done));
                }
                Ok(())
            }
            LandOutcome::Refused { reason } => Err(wait(reason)),
        }
    }

    async fn unmerged(&mut self, turn: &Turn, attempt: &GateAttemptRow, cause: UnmergedCause, why: &str) -> Stepped {
        let told = self.committer.unmerged(attempt, &turn.entry, &turn.task, cause, why, None);
        let out = Box::pin(told).await?;
        self.not_landed(turn, attempt, out).await
    }

    /// The committer decided what becomes of an attempt that does not land.
    async fn not_landed(&mut self, turn: &Turn, attempt: &GateAttemptRow, out: UnmergedOutcome) -> Stepped {
        match out {
            UnmergedOutcome::SentBack { .. } | UnmergedOutcome::Held { .. } => Err(End::With(Step::Done)),
            UnmergedOutcome::Stale { kind, .. } => self.moved(&turn.entry, &turn.task, attempt, kind).await,
            UnmergedOutcome::Superseded { .. } => Ok(()),
        }
    }

    /// Main moved while the attempt ran, and what it found there does not count any more.
    async fn main_moved(&mut self, Turn { entry, task, .. }: &Turn, attempt: &GateAttemptRow) -> Stepped {
        let new_main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
        let kind = self.committer.classify_main(&new_main).await?;
        let (cause, reason) = move_cause(kind, &task.id, &new_main);
        self.committer.supersede(attempt, cause, &reason, MoveDelta::of(kind), 0).await?;
        self.moved(entry, task, attempt, kind).await
    }

    /// The next try begins at once, unless main moved too often.
    async fn moved(&mut self, entry: &GateRow, task: &TaskRow, attempt: &GateAttemptRow, kind: MoveKind) -> Stepped {
        match self.after_move(entry, task, attempt.id, kind, true).await? {
            Some(step) => Err(End::With(step)),
            None => Ok(()),
        }
    }

    /// The gate could not check the task, which is not its fault.
    async fn not_checked(&self, turn: &Turn, attempt: &GateAttemptRow, e: &GateError) -> Stepped {
        let (task, why) = (&turn.task, e.to_string());
        let row = self.committer.supersede(attempt, "infra", &why, MoveDelta::NONE, 1).await?;
        let failures = row.as_ref().map_or(1, |r| r.failures);
        self.metrics.record_failure_class(FailureClass::WorkerInfra.as_str());
        self.event(Level::Warn, &task.id, format!("The gate could not check {}", task.id), why.clone()).await;
        if self.hold_after_fault(&turn.entry, task, "infra", Some(attempt.id), failures, &why).await? {
            return Err(End::With(Step::Done));
        }
        Err(wait(why))
    }

    /// The attempt ended itself for `cause`. If the next one would meet the same, it has to wait.
    async fn superseded(
        &mut self,
        turn: &Turn,
        attempt: &GateAttemptRow,
        cause: &'static str,
        reason: String,
    ) -> Stepped {
        let bounded = failure::bounds_retries(cause);
        let row = if let Some(a) = self.ctx.store.gate_attempt(attempt.id).await?
            && a.state.is_active()
        {
            self.committer.supersede(&a, cause, &reason, MoveDelta::NONE, u32::from(bounded)).await?
        } else {
            None
        };
        let class = class_of(cause);
        self.metrics.record_failure_class(class.as_str());
        // A baseline-red main or environment fault is not the task's: the entry stays
        // in the gate and retries after backoff, with one event/escalation per cause.
        if cause == "baseline_red_main" {
            let key = format!("baseline:{}", reason.split("): ").next().unwrap_or(&reason));
            self.tell_fault(&turn.task, &key, "gate.baseline_red_main", &reason).await;
            let base = row.as_ref().and_then(|r| r.base_sha.clone()).unwrap_or_default();
            let tries = self.baseline_tries(&turn.entry, &base).await?;
            self.tell_main_still_red(&turn.task.id, "entry", &base, tries, &reason).await;
            return Err(wait(reason));
        }
        if class == FailureClass::Environment {
            self.tell_fault(&turn.task, &format!("env:{reason}"), "gate.environment_fault", &reason).await;
        }
        // Non-task faults are bounded: the entry waits a short while between tries, and is held
        // for the overseer at `HOLD_AFTER` in a row without charging the task's send-backs.
        // State changes that clear on the next attempt (plan, branch) take a new attempt at once.
        if bounded {
            if self.hold_if_bounded(&turn.entry, &turn.task, cause, row.as_ref(), &reason).await? {
                return Err(End::With(Step::Done));
            }
            return Err(wait(reason));
        }
        Ok(())
    }

    /// Says once that the gate meets the fault `key`, and asks the overseer to see to it.
    async fn tell_fault(&self, task: &TaskRow, key: &str, title: &str, reason: &str) {
        if self.note_fault(key) {
            self.event(Level::Warn, &task.id, title.to_owned(), reason.to_owned()).await;
            self.escalate("gate", format!("{}: {reason}", task.id));
        }
    }
}
