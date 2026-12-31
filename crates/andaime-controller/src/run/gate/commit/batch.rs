//! A batch lands as a whole, or none of it does.

mod landing;
mod member;
mod merged;

use super::GateCommitter;
use super::outcome::{LandOutcome, MoveKind};
use crate::run::gate::GateError;
use crate::run::gate::attempt::record_gate_event;
use crate::run::gate::end::End;
use crate::run::repo::{gist, short_commit};
use crate::run::{RunEvent, repo};
use andaime_store::{GateBatchEntryRow, GateBatchRow, Level};

impl GateCommitter {
    async fn delete_batch_branches(&self, batch_id: i64) {
        let prefix = repo::batch_branch_prefix(batch_id);
        if let Err(e) = self.ctx.repos.delete_branches(self.project(), &prefix).await {
            tracing::warn!(%prefix, error = %e, "could not delete the step branches of a batch");
        }
    }

    /// Supersedes a batch (invalidated, stale or cancelled) and deletes its step branches. Member
    /// attempts are untouched here (they stay ready); the scheduler appends a bounded fault's
    /// failure streak to them and holds their entries at `HOLD_AFTER`. Returns whether the batch
    /// was still active.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn abort_batch(&self, batch: &GateBatchRow, reason: &str) -> Result<bool, GateError> {
        let superseded = self.ctx.store.gate_batch_supersede(batch.id, reason).await?;
        if superseded {
            self.delete_batch_branches(batch.id).await;
            self.metrics.record_batch_superseded();
            self.ctx.emit(RunEvent::Gate);
            tracing::info!(batch = batch.id, %reason, "the gate batch was superseded");
        }
        Ok(superseded)
    }

    /// Ends a batch whose main moved to `new_main`. Its members stay ready: they are checked
    /// together again on the new main.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub(in crate::run::gate) async fn batch_lost_main(
        &self,
        batch: &GateBatchRow,
        new_main: &str,
    ) -> Result<MoveKind, GateError> {
        let kind = self.classify_main(new_main).await?;
        let cause = match kind {
            MoveKind::Sibling => "main_moved_sibling",
            MoveKind::External => "main_moved_external",
        };
        let reason = format!("{cause}: main moved to {} while the batch was checked", short_commit(new_main));
        if self.abort_batch(batch, &reason).await? {
            self.metrics.record_cas_loss(kind == MoveKind::Sibling);
        }
        Ok(kind)
    }

    /// Fails an active batch: deletes its branches and records what failed. Its members stay
    /// ready; `next` says what becomes of them. Returns false when it was already terminal.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn fail_batch(
        &self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        reason: &str,
        cause: &str,
        next: &str,
    ) -> Result<bool, GateError> {
        let failed = self.ctx.store.gate_batch_fail(batch.id, reason).await?;
        if !failed {
            return Ok(false);
        }
        self.delete_batch_branches(batch.id).await;
        let members: Vec<&str> = entries.iter().map(|e| e.task_id.as_str()).collect();
        tracing::warn!(
            batch = batch.id,
            cause,
            reason = %gist(reason),
            members = ?members,
            "the gate batch failed: {next}"
        );
        let subject = entries.first().map_or("gate", |e| e.task_id.as_str());
        let title = format!("Checked together, {} did not pass", members.join(", "));
        let detail = format!("{reason}\n\nBatch {}, {cause}: {next}.", batch.id);
        record_gate_event(&self.ctx, Level::Note, subject, title, detail).await;
        self.ctx.emit(RunEvent::Gate);
        self.metrics.record_batch_failed();
        Ok(true)
    }

    /// Lands a ready (or recovered landing) batch: under the landing lock, re-verify every
    /// member (state, active attempt, plan, task branch, checked tree binding) and the combined
    /// merge chain, compare-and-swap main to the batch head, write all member books in one strict
    /// transaction, then emit events and delete the task, member gate and batch step branches. A
    /// batch head already on main finalizes books without moving main; a moved main supersedes the
    /// batch, and its members stay ready.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn land_batch(
        &self,
        batch: &GateBatchRow,
        _entries: &[GateBatchEntryRow],
    ) -> Result<LandOutcome, GateError> {
        let _guard = self.control.lock().await;
        self.land_batch_locked(batch.id).await.or_else(End::outcome)
    }
}
