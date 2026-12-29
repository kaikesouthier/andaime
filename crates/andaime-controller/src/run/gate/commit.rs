//! The gate committer: the only place main moves, terminal gate/task books are written and gate
//! branches are deleted. Everything happens under the run's landing lock.

mod batch;
mod landing;
mod outcome;
mod standing;
mod unmerged;

pub use outcome::{LandOutcome, MoveDelta, MoveKind, UnmergedCause, UnmergedOutcome};

use super::end::End;
use super::metrics::GateMetrics;
use super::{GateControl, GateError, GateExec};
use crate::git::MAIN;
use crate::run::{RunCtx, RunEvent};
use andaime_store::{GateAttemptRow, GateRow, TaskRow};
use standing::Standing;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What a step of a landing gives the next one, or how the landing ends there.
type Landed<T = LandOutcome> = Result<T, End<LandOutcome>>;

/// Lands `commit` on main if main is still at `expected`, for a commit that needs no attempt (one
/// that changes documentation only: the caller vouches for its content). Takes the run's landing
/// lock, so it never interleaves with an attempt's landing or a pause. Returns false, with nothing
/// moved, when main moved or the run is paused. `commit` must contain `expected`.
///
/// # Errors
/// The repository failed, or `commit` does not contain `expected`.
pub async fn land_if_main_at(
    ctx: &RunCtx,
    control: &GateControl,
    commit: &str,
    expected: &str,
) -> Result<bool, GateError> {
    let _guard = control.lock().await;
    if crate::run::run_paused(ctx).await {
        return Ok(false);
    }
    // Before main moves: a running attempt may see the new main at once.
    control.note_direct(commit);
    let moved = ctx.repos.move_main(&ctx.settings.project, commit, expected).await?;
    if moved {
        ctx.emit(RunEvent::Gate);
    }
    Ok(moved)
}

/// The committer of one run's gate.
pub struct GateCommitter {
    ctx: RunCtx,
    _exec: Arc<dyn GateExec>,
    control: Arc<GateControl>,
    metrics: Arc<GateMetrics>,
    /// The entries that came back while their checks still run, which need the merged commit.
    still_checked: Mutex<HashSet<i64>>,
}

impl GateCommitter {
    #[must_use]
    pub fn new(ctx: RunCtx, exec: Arc<dyn GateExec>, control: Arc<GateControl>, metrics: Arc<GateMetrics>) -> Self {
        Self { ctx, _exec: exec, control, metrics, still_checked: Mutex::default() }
    }

    fn project(&self) -> &str {
        &self.ctx.settings.project
    }

    /// Whether `commit` was moved to main by this run's gate (a sibling landing) rather than
    /// externally.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn classify_main(&self, new_main: &str) -> Result<MoveKind, GateError> {
        if self.control.is_direct(new_main) || self.ctx.store.gate_owned_commit(self.ctx.run_id, new_main).await? {
            Ok(MoveKind::Sibling)
        } else {
            Ok(MoveKind::External)
        }
    }

    /// Nothing lands while the run is paused.
    async fn not_paused(&self) -> Landed<()> {
        let run = self.ctx.store.run_by_id(self.ctx.run_id).await?;
        if run.is_some_and(|run| run.paused) { Err(End::With(LandOutcome::Paused)) } else { Ok(()) }
    }

    async fn delete_entry_branches(&self, task: &TaskRow, entry: &GateRow) {
        self.delete_entry_branches_by_id(&task.id, entry.id).await;
    }

    fn still_checked(&self) -> MutexGuard<'_, HashSet<i64>> {
        self.still_checked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn delete_entry_branches_by_id(&self, task: &str, gate_id: i64) {
        if self.still_checked().contains(&gate_id) {
            return;
        }
        let prefix = format!("gate/{task}.{gate_id}.");
        if let Err(e) = self.ctx.repos.delete_branches(self.project(), &prefix).await {
            tracing::warn!(%prefix, error = %e, "could not delete the gate branches of an entry");
        }
    }

    async fn delete_branch(&self, branch: &str) {
        if let Err(e) = self.ctx.repos.delete_branch(self.project(), branch).await {
            tracing::warn!(%branch, error = %e, "could not delete a branch after the gate");
        }
    }

    fn escalate(&self, agent: &str, reason: String) {
        self.ctx.emit(RunEvent::Escalation { agent: agent.to_owned(), reason });
    }

    /// Lands a ready (or recovered landing) attempt: verify everything under the landing lock,
    /// pause-check, compare-and-swap main, write all terminal books atomically, then emit events
    /// and delete branches. A candidate already on main finalizes books without moving main. One
    /// whose main moved is superseded: it has to be checked again.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn land(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        _task: &TaskRow,
    ) -> Result<LandOutcome, GateError> {
        self.land_as(attempt, entry, false).await
    }

    /// [`Self::land`] for the landing lane, where what passed stays passed: an attempt whose main
    /// moved stays ready ([`LandOutcome::Refused`]) and lands with a batch.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub(super) async fn land_or_keep(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
    ) -> Result<LandOutcome, GateError> {
        self.land_as(attempt, entry, true).await
    }

    /// Finalizes an attempt whose candidate is already on main, under the landing lock.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn finalize_on_main(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        _task: &TaskRow,
    ) -> Result<LandOutcome, GateError> {
        let _guard = self.control.lock().await;
        let Some(attempt) = self.ctx.store.gate_attempt(attempt.id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the attempt no longer exists".into() });
        };
        let Some(entry) = self.ctx.store.gate_row(entry.id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the gate entry no longer exists".into() });
        };
        let Some(task) = self.ctx.store.task(&entry.task_id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the task no longer exists".into() });
        };
        let main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
        self.finalize(&Standing { attempt, entry, task }, &main).await
    }
}
