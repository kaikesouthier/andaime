//! The merge gate: durable attempts, isolated checkouts, one committer that is the only main
//! mover.
//!
//! Every entry's try is a `gate_attempt` row with its own immutable checkout directory
//! (`gate-attempts/<project>/<entry>.<attempt>.<ulid>`), gate branch
//! (`gate/<task>.<entry>.<attempt>.<ulid>`) and exec ids (`gate.<task>.<entry>.<attempt>.<step>`).
//! A fresh entry's first attempt is number 0, so at `gate_parallelism = 1` (the default) exec ids,
//! branch shape, worker order and terminal books are identical to the serial gate.
//!
//! The runner ([`run_attempt`]) merges `task/<id>` into main on the attempt's checkout, validates
//! the merge in the controller's own repository, proves the checkout is the merge tree on guarded
//! workers, runs the project's checks and the task's done-test, the project's done-test and the
//! read-only audit (in a clean checkout at the exact merge commit on guarded workers), and marks
//! the attempt `ready`. It never writes terminal state and never moves main.
//!
//! The committer ([`GateCommitter`]) is the only main mover: under the run's landing lock it
//! re-verifies the attempt, task, plan, branch and candidate, compare-and-swaps main when main is
//! still the candidate's base, finalizes books without moving main when the candidate is already
//! on main, or supersedes the attempt when main moved (a sibling landing of this run vs an
//! external move). Terminal gate/task/test/sample books are one strict store transaction.
//! [`land_if_main_at`] moves main for a commit without an attempt, under the same lock.
//!
//! The scheduler ([`GateScheduler`]) resumes active attempts first, claims waiting entries up to
//! `gate_parallelism` pairwise-disjoint non-empty leases (empty/any-file runs alone, head-of-line
//! protection, age and sibling-loss promotion, worker admission with reserve and call width, at
//! most `gate_per_worker` attempts per worker), and settles only when nothing is open, active or running.
//! Ready attempts land by [`select::landing_order`]; one rule, [`select_batch`], says which land
//! together and whom a ready one waits for. What is urgent ([`crate::run::first`]) goes before all else at
//! every step.
//! `Parallelism = 1` keeps the serial behavior: one entry at a time, legacy priority order and
//! backoff. The kill switch (`gate.parallel_off.<run>`) makes new work serial without cancelling
//! active attempts or deleting branches/directories.
//!
//! While the run is paused (`runs.paused`) the gate starts no attempt, check, audit, CAS or
//! settle; stored attempts resume with the same dirs, branches and exec ids. Pause writes and
//! landings share the landing lock, so either pause is recorded first (no landing) or a landing
//! writes its books before pause returns.

pub(in crate::run) mod again;
pub(in crate::run) mod attempt;
pub mod audit;
pub(super) mod baseline;
mod batch;
mod below;
pub(in crate::run) mod chance;
mod claim;
mod clash;
mod commit;
mod control;
pub mod counts;
pub mod crowded;
mod end;
pub(crate) mod env;
mod exec;
pub mod failure;
mod fetches;
mod groups;
mod guess;
pub(in crate::run) mod job;
mod lately;
mod left_out;
mod metrics;
mod parting;
mod parts;
pub mod repair;
mod rest;
mod rounds;
mod scheduler;
mod sealed;
pub mod select;
mod sent_back;
mod serial;
pub mod settle;
mod sources;
mod waiting;

pub use attempt::{AttemptOutcome, AttemptPlan, run_attempt};
pub use batch::{BatchOutcome, run_batch};
pub(crate) use chance::reported;
pub use commit::{GateCommitter, LandOutcome, MoveDelta, MoveKind, UnmergedCause, UnmergedOutcome, land_if_main_at};
pub use control::{GateControl, set_paused_locked};
pub use exec::{CleanOutcome, ExecCall, GateError, GateExec, GateWorker, HubExec, WorkerCapacity};
pub(in crate::run) use fetches::RESERVED;
pub(crate) use groups::a_round;
pub(in crate::run) use groups::checked_before;
pub use metrics::{
    AttemptStats, GateMetrics, GateMetricsSnapshot, Percentiles, PhaseTotals, SendBackCause, SendBackCounts,
    SkipCounts, SlotTable, attempt_stats,
};
pub use parts::{Before, Rest};
pub use scheduler::GateScheduler;
pub use sealed::Sealed;
pub use select::{
    PickPlan, RankedEntry, ReadyEntry, SelectionInput, SelectionOutcome, SkipReason, WorkerView, call_width_for,
    choose_next, rank_waiting, reserve_for, select_batch, select_entries,
};
pub use serial::Step;

use super::repo::gist;
use super::{LiveSessions, ModelRole, RunCtx, RunEvent, Unavailable};
use crate::run::repo;
use andaime_store::{GateAttemptRow, GateRow, Level, TaskRow};
use sent_back::{held_for, send_back_detail, send_back_holds, unmerged_cause};
use settle::Settle;
use std::sync::Arc;
use std::time::Duration;
use waiting::{BranchCheck, Precheck};

/// After a failure that is not the task's, or main moving twice, the gate tries again after
/// this long.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(30);
/// Failures in a row that are not the task's, or rounds lost to main moving, before the entry
/// is held and the overseer hears of it.
pub const HOLD_AFTER: u32 = 5;
/// Audits of one entry that may end without a verdict before the entry is held.
pub const AUDIT_TRIES: u32 = 2;

/// Runs the merge gate of the run until shutdown.
pub async fn run_gate(ctx: RunCtx) {
    let exec: Arc<dyn GateExec> = Arc::new(HubExec::of_run(&ctx));
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    run_gate_with_control(ctx, exec, control, metrics, LiveSessions::none()).await;
}

/// [`run_gate`] with the workers reached through `exec`. Kept for tests and callers with no
/// shared control/metrics: a fresh control and metrics are created.
pub async fn run_gate_with(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    run_gate_with_control(ctx, exec, control, metrics, LiveSessions::none()).await;
}

/// Runs the scheduler with a run's shared landing control, metrics and live-session oracle.
pub async fn run_gate_with_control(
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    control: Arc<GateControl>,
    metrics: Arc<GateMetrics>,
    live: LiveSessions,
) {
    let gate = Gate::with_control(ctx, exec, control, metrics).with_live(live);
    Box::pin(GateScheduler::new(gate).run()).await;
}

/// Whether what passed the gate on a main of before stays passed: then ready attempts land
/// together, after one check of all of them on the main of that moment (`gate_batch_size` above 1).
/// With a size of 1, or while the run's parallel switch is off, an attempt lands only on the very
/// main it was checked on. A store that cannot be read counts as off, as everywhere in the gate.
pub(in crate::run) async fn pooled(ctx: &crate::run::RunCtx) -> bool {
    ctx.settings.gate_batch_size > 1 && !ctx.store.gate_parallel_off(ctx.run_id).await.unwrap_or(true)
}

/// The merge gate of one run: compatibility serial driver ([`Gate::step`]) and the shared state
/// of the scheduler, committer, control and metrics.
pub struct Gate {
    pub(super) ctx: RunCtx,
    pub(super) exec: Arc<dyn GateExec>,
    pub(super) control: Arc<GateControl>,
    pub(super) committer: Arc<GateCommitter>,
    pub(super) metrics: Arc<GateMetrics>,
    pub(super) live: LiveSessions,
    /// Settle-only: the preferred worker for a new check of main, updated by gate attempts.
    pub(super) last_worker: Option<String>,
    /// The main commit the overseer was last told the run cannot end on by itself, so it is
    /// told once per commit, not at every wake.
    pub(super) told: Option<String>,
    /// Checks of main in a row that could not run.
    pub(super) settle_failures: u32,
    /// Fault reasons already announced (baseline red main per main/check, environment per
    /// reason), so retries do not spam events or escalations.
    pub(super) faults_announced: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Whether the gate waits for an audit model now, so that it is said once each time it begins.
    audit_away: bool,
}

/// The exec-id prefix of every call of one attempt (with the trailing dot, for `abandon_prefix`).
pub(super) fn attempt_exec_prefix(task: &str, entry: i64, attempt_no: u32) -> String {
    format!("{}.", repo::gate_exec_prefix(task, entry, attempt_no))
}

impl Gate {
    #[must_use]
    pub fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Self {
        let control = Arc::new(GateControl::new());
        let metrics = Arc::new(GateMetrics::new());
        Self::with_control(ctx, exec, control, metrics)
    }

    #[must_use]
    pub fn with_control(
        ctx: RunCtx,
        exec: Arc<dyn GateExec>,
        control: Arc<GateControl>,
        metrics: Arc<GateMetrics>,
    ) -> Self {
        let committer =
            Arc::new(GateCommitter::new(ctx.clone(), Arc::clone(&exec), Arc::clone(&control), Arc::clone(&metrics)));
        Self {
            ctx,
            exec,
            control,
            committer,
            metrics,
            live: LiveSessions::none(),
            last_worker: None,
            told: None,
            settle_failures: 0,
            faults_announced: std::sync::Mutex::new(std::collections::HashSet::new()),
            audit_away: false,
        }
    }

    /// Sets the live-session oracle used by parallel selection.
    #[must_use]
    pub fn with_live(mut self, live: LiveSessions) -> Self {
        self.live = live;
        self
    }

    pub(super) fn project(&self) -> &str {
        &self.ctx.settings.project
    }

    /// The project's done-test, if it has one.
    pub(super) fn project_test(&self) -> Option<&str> {
        self.ctx.settings.done_test.as_deref().filter(|c| !c.trim().is_empty())
    }

    /// Whether the run is paused by the owner (`runs.paused`).
    pub(super) async fn run_paused(&self) -> Result<bool, GateError> {
        Ok(self.ctx.store.run_by_id(self.ctx.run_id).await?.is_some_and(|r| r.paused))
    }

    /// The workers that can host the gate now: connected, not draining, with the repo tool,
    /// minus those the run excludes.
    pub(super) fn eligible(&self) -> Vec<String> {
        self.exec.workers().into_iter().filter(|w| !self.ctx.settings.exclude_workers.contains(w)).collect()
    }

    /// Whether what `worker` has of the gate's goes on there: it can host the gate, or only went
    /// silent a moment ago and is waited for.
    pub(super) fn keeps(&self, worker: &str) -> bool {
        self.eligible().iter().any(|w| w == worker)
            || (self.exec.away(worker) && !self.ctx.settings.exclude_workers.iter().any(|w| w == worker))
    }

    pub(super) fn escalate(&self, agent: &str, reason: String) {
        self.ctx.emit(RunEvent::Escalation { agent: agent.to_owned(), reason });
    }

    pub(super) async fn event(&self, level: Level, task: &str, title: String, detail: String) {
        attempt::record_gate_event(&self.ctx, level, task, title, detail).await;
    }

    /// Why no attempt is worth starting now: its audit would find no model (the day's budget is
    /// spent), so it would take a worker through every check only to be given up. Said once each
    /// time it begins.
    pub(super) async fn audit_away(&mut self) -> Option<String> {
        let away = match self.ctx.models.routes(ModelRole::Audit) {
            // Without an audit model tasks merge on their checks alone.
            Ok(_) | Err(Unavailable::NotConfigured(_)) => None,
            Err(e) => Some(GateError::NoAudit(e.to_string()).to_string()),
        };
        if let Some(why) = away.as_ref().filter(|_| !self.audit_away) {
            tracing::warn!(%why, "the merge gate starts no attempt until an audit model is available");
            self.event(Level::Warn, self.project(), "The merge gate waits for an audit model".into(), why.clone())
                .await;
        }
        self.audit_away = away.is_some();
        away
    }

    /// Returns true the first time `key` is seen, so a persistent fault (red baseline, missing
    /// command) is announced/escalated once instead of on every retry.
    pub(super) fn note_fault(&self, key: &str) -> bool {
        self.faults_announced.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.to_owned())
    }

    /// Every attempt's gate branch of the entry (terminal cleanup).
    async fn delete_gate_branches(&self, task: &TaskRow, entry: &GateRow) {
        let prefix = format!("gate/{}.{}.", task.id, entry.id);
        if let Err(e) = self.ctx.repos.delete_branches(self.project(), &prefix).await {
            tracing::warn!(%prefix, error = %e, "could not delete the gate branches of an entry");
        }
    }

    async fn delete_branch(&self, branch: &str) {
        if let Err(e) = self.ctx.repos.delete_branch(self.project(), branch).await {
            tracing::warn!(%branch, error = %e, "could not delete a branch after the gate");
        }
    }

    /// Ends an attempt whose task went back before its checks ended. What they found `late` is added to
    /// why it came back, and told the agent that is at work on it.
    pub(super) async fn told_late(&self, attempt: &GateAttemptRow, late: Option<&str>) -> Result<(), GateError> {
        self.committer.checks_ended(attempt).await;
        if let Some(found) = late
            && self.ctx.store.gate_reason_add(attempt.id, &rounds::late(found)).await?
        {
            let title = format!("A check of {} failed too after the audit sent it back", attempt.task_id);
            self.event(Level::Note, &attempt.task_id, title, gist(found)).await;
            self.live.tell(&attempt.task_id, found);
        }
        self.ctx.emit(RunEvent::Gate);
        Ok(())
    }

    /// Applies move accounting after a supersession: holds at `HOLD_AFTER` external moves, backs
    /// off after a second move in serial mode, and retries a sibling loss immediately (a one-shot
    /// promotion is set by the scheduler).
    pub(super) async fn after_move(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt_id: i64,
        kind: MoveKind,
        serial: bool,
    ) -> Result<Option<Step>, GateError> {
        let row = self.ctx.store.gate_attempt(attempt_id).await?;
        let (moves, external) =
            row.as_ref().map_or((1, u32::from(kind == MoveKind::External)), |r| (r.moves, r.external_moves));
        tracing::info!(task = %task.id, moves, external, "main moved during the gate");
        if external >= HOLD_AFTER {
            let reason = format!(
                "Main moved under the merge gate {external} times while it checked {}: something besides the gate \
                 moves main.",
                task.id
            );
            self.committer.hold_entry(entry, task, &reason).await?;
            return Ok(Some(Step::Done));
        }
        if moves > 1 && (kind == MoveKind::External || serial) {
            return Ok(Some(Step::Wait(format!("main moved {moves} times while the gate checked {}", task.id))));
        }
        Ok(None)
    }

    /// Holds an entry the gate could not check `failures` times in a row for a fault that is not
    /// its task's, once that is [`HOLD_AFTER`]: each try costs a worker a whole round, and what
    /// failed so often needs repair, not one more try. Its send-back budget is not charged.
    /// Returns whether it did.
    pub(super) async fn hold_after_infra(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        failures: u32,
        why: &str,
    ) -> Result<bool, GateError> {
        if failures < HOLD_AFTER {
            return Ok(false);
        }
        let reason = format!(
            "The merge gate could not check {} {failures} times in a row, which is not the task's fault: its work is \
             finished and only has to pass the gate once the cause is repaired. The last time: {why}",
            task.id
        );
        self.committer.hold_entry(entry, task, &reason).await?;
        Ok(true)
    }

    /// Runs settle while nothing is open, active or running (used by the scheduler and tests).
    pub async fn settle(&mut self) -> Result<Settle, GateError> {
        settle::settle(self).await
    }
}

/// The cause and reason recorded on a superseded attempt whose main moved.
pub(super) fn move_cause(kind: MoveKind, task_id: &str, new_main: &str) -> (&'static str, String) {
    match kind {
        MoveKind::Sibling => (
            "main_moved_sibling",
            format!("main moved to {} while the gate checked {task_id}", repo::short_commit(new_main)),
        ),
        MoveKind::External => (
            "main_moved_external",
            format!("main moved to {} while the gate checked {task_id}", repo::short_commit(new_main)),
        ),
    }
}

#[cfg(test)]
mod alone_tests;
#[cfg(test)]
mod exec_tests;
#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod overlap_tests;
#[cfg(test)]
mod tests;
