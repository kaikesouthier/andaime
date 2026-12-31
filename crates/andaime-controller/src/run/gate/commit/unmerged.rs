//! What did not land: who it goes back to, with which words, and who it is charged to.

mod ending;

use super::GateCommitter;
use super::outcome::{MoveDelta, MoveKind, UnmergedCause, UnmergedOutcome};
use super::standing::{Standing, TO_END};
use crate::git::MAIN;
use crate::run::RunEvent;
use crate::run::gate::attempt::record_gate_event;
use crate::run::gate::below::{self, Ground};
use crate::run::gate::end::End;
use crate::run::gate::select::sibling_losses;
use crate::run::gate::{GateError, HOLD_AFTER, crowded};
use crate::run::repo::{gist, short_commit, task_branch};
use andaime_store::{GateAttemptRow, GateRow, Level, TaskRow, now_ms};
use ending::Ending;

/// What a step of a verdict gives the next one, or how the verdict ends there.
type Unmerged<T = UnmergedOutcome> = Result<T, End<UnmergedOutcome>>;

impl GateCommitter {
    /// Supersedes one attempt (never moves main or writes task/gate rows): conditional on it
    /// still being active, accumulates move/failure counters, deletes only its exact gate branch.
    /// Returns the superseded row (with cumulative counters) when it did.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn supersede(
        &self,
        attempt: &GateAttemptRow,
        cause: &str,
        reason: &str,
        moves: MoveDelta,
        failures_delta: u32,
    ) -> Result<Option<GateAttemptRow>, GateError> {
        let Some(row) = self
            .ctx
            .store
            .attempt_supersede(attempt.id, cause, reason, moves.total, moves.external, failures_delta)
            .await?
        else {
            return Ok(None);
        };
        let branch = if row.gate_branch.is_empty() { attempt.gate_branch.as_str() } else { row.gate_branch.as_str() };
        if !branch.is_empty() {
            self.delete_branch(branch).await;
        }
        self.metrics.record_superseded(false);
        if moves.total > 0 {
            self.metrics.record_cas_loss(moves.external == 0);
            // Ready attempts land by how often they lost, so this should not happen: if it does,
            // the entry is starving and somebody should know.
            let losses = sibling_losses(&row);
            if moves.external == 0 && losses == HOLD_AFTER {
                tracing::warn!(task = %row.task_id, losses, "other landings keep moving main before a task can merge");
            }
        }
        self.ctx.emit(RunEvent::Gate);
        Ok(Some(row))
    }

    /// Ends a gate entry held with no active attempt left (move/failure threshold reached): the
    /// entry ends `sent_back`, the task pauses with the true `cause`, `reason` and `attempt_id`
    /// recorded for lifecycle recovery and history, the overseer hears of it and the entry's
    /// gate branches are deleted. The task's send-back budget is never charged.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn hold_entry(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        cause: &str,
        reason: &str,
        attempt_id: Option<i64>,
    ) -> Result<(), GateError> {
        let wrote = self.ctx.store.gate_hold_entry(entry.id, &task.id, cause, reason, attempt_id, &task.data).await?;
        if !wrote {
            return Ok(());
        }
        tracing::warn!(task = %task.id, cause, reason = %gist(reason), "the gate held a task for the overseer");
        let title = format!("{} held by the gate for the overseer", task.id);
        record_gate_event(&self.ctx, Level::Warn, &task.id, title, gist(reason)).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        self.ctx.emit(RunEvent::Gate);
        self.escalate("gate", format!("{} is paused: {reason}", task.id));
        self.delete_entry_branches(task, entry).await;
        self.metrics.record_hold();
        Ok(())
    }

    /// [`Self::unmerged`] for a change that does not merge with `onto`, at `base`: they conflict in
    /// `files`. When that is final, it counts for each of them ([`super::crowded`]).
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn conflict(
        &self,
        (attempt, entry, task): (&GateAttemptRow, &GateRow, &TaskRow),
        (onto, base): (&str, &str),
        files: &[String],
    ) -> Result<UnmergedOutcome, GateError> {
        let reason = conflict_reason(task, onto, files);
        let out = self.unmerged(attempt, entry, task, UnmergedCause::Conflict, &reason, Some(base)).await?;
        if matches!(out, UnmergedOutcome::SentBack { .. } | UnmergedOutcome::Held { .. }) {
            crowded::note(&self.ctx, &task.id, files, now_ms()).await;
        }
        Ok(out)
    }

    /// [`Self::unmerged`] for what an audit asks for while the checks still run. Returns whether the
    /// task went back. Its gate branches stay until [`Self::checks_ended`].
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn told_early(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        task: &TaskRow,
        reason: &str,
    ) -> Result<bool, GateError> {
        self.still_checked().insert(entry.id);
        let out = self.unmerged(attempt, entry, task, UnmergedCause::AuditSendBack, reason, None).await;
        let told = matches!(out, Ok(UnmergedOutcome::SentBack { .. } | UnmergedOutcome::Held { .. }));
        if !told {
            self.still_checked().remove(&entry.id);
        }
        out.map(|_| told)
    }

    /// The checks of an entry that was [told early](Self::told_early) ended.
    pub async fn checks_ended(&self, attempt: &GateAttemptRow) {
        self.still_checked().remove(&attempt.gate_id);
        self.delete_entry_branches_by_id(&attempt.task_id, attempt.gate_id).await;
    }

    /// Writes an unmerged verdict under the landing lock. A conflict is conclusive only when its
    /// base is still main, or still the work this one builds on; otherwise the attempt is superseded
    /// and re-merged. A send-back past `max_send_backs` holds the task for the overseer instead.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn unmerged(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        _task: &TaskRow,
        outcome: UnmergedCause,
        reason: &str,
        conflict_base: Option<&str>,
    ) -> Result<UnmergedOutcome, GateError> {
        let _guard = self.control.lock().await;
        let about = (attempt.id, entry.id, conflict_base.unwrap_or_default());
        self.unmerged_locked(about, outcome, reason).await.or_else(End::outcome)
    }

    async fn unmerged_locked(
        &self,
        (attempt, entry, conflict_base): (i64, i64, &str),
        cause: UnmergedCause,
        reason: &str,
    ) -> Unmerged {
        let at = self.standing(attempt, entry, &TO_END).await?;
        if cause == UnmergedCause::Conflict {
            self.conflict_counts(&at, conflict_base).await?;
        }
        let ending = Ending { committer: self, at, cause, reason };
        if cause.charges_task() {
            ending.charged().await
        } else if matches!(cause, UnmergedCause::AuditNoVerdict | UnmergedCause::Hold) {
            ending.held().await
        } else {
            ending.for_repair().await
        }
    }

    /// Whether a conflict with `base` is one with what the task would land on now. If not, the attempt is superseded,
    /// and the next one merges anew.
    async fn conflict_counts(&self, Standing { attempt, task, .. }: &Standing, base: &str) -> Unmerged<()> {
        let main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
        let ground = below::ground(&self.ctx, task, base).await?;
        if ground == Ground::Gone
            && let Some((cause, reason)) = below::moved(task)
        {
            return Err(self.gives_up(attempt, cause, &reason, &reason).await);
        }
        if base == main || matches!(ground, Ground::Lower(_)) {
            return Ok(());
        }
        let kind = self.classify_main(&main).await?;
        let cause = match kind {
            MoveKind::Sibling => "conflict_stale_base_sibling",
            MoveKind::External => "conflict_stale_base_external",
        };
        let reason = format!("main moved to {} while the conflict was reported", short_commit(&main));
        self.supersede(attempt, cause, &reason, MoveDelta::of(kind), 0).await?;
        Err(End::With(UnmergedOutcome::Stale { new_main: main, kind }))
    }
}

/// What an agent reads whose work is in conflict with `onto`.
fn conflict_reason(task: &TaskRow, onto: &str, files: &[String]) -> String {
    let branch = task_branch(task);
    format!(
        "Merging {branch} into {onto} conflicts in: {}. Merge {onto} into your branch, resolve the conflicts, and finish again.",
        files.join(", ")
    )
}
