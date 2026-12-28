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
mod clash;
mod commit;
mod control;
pub mod counts;
pub mod crowded;
pub(crate) mod env;
mod exec;
pub mod failure;
mod fetches;
mod groups;
mod guess;
mod lately;
mod left_out;
mod metrics;
mod parting;
mod parts;
pub mod repair;
mod rest;
mod rounds;
mod scheduler;
pub mod select;
pub mod settle;
mod sources;

pub use attempt::{AttemptOutcome, AttemptPlan, run_attempt};
pub use batch::{BatchOutcome, run_batch};
pub(crate) use chance::reported;
pub use commit::{
    BatchLandOutcome, GateCommitter, LandOutcome, MoveDelta, MoveKind, UnmergedCause, UnmergedOutcome, land_if_main_at,
};
pub use control::{GateControl, set_paused_locked};
pub use exec::{CleanOutcome, ExecCall, GateError, GateExec, GateWorker, HubExec, WorkerCapacity};
pub(crate) use groups::a_round;
pub(in crate::run) use groups::checked_before;
pub use metrics::{
    AttemptStats, GateMetrics, GateMetricsSnapshot, Percentiles, PhaseTotals, SendBackCause, SendBackCounts,
    SkipCounts, SlotTable, attempt_stats,
};
pub use parts::{Before, Rest};
pub use scheduler::GateScheduler;
pub use select::{
    PickPlan, RankedEntry, ReadyEntry, SelectionInput, SelectionOutcome, SkipReason, WorkerView, call_width_for,
    choose_next, rank_waiting, reserve_for, select_batch, select_entries,
};

use super::repo::gist;
use super::{LiveSessions, ModelRole, RunCtx, RunEvent, Unavailable};
use crate::git::{MAIN, full_sha};
use crate::run::repo;
use andaime_store::{
    AttemptState, FailureClass, FailureInfo, GateAttemptRow, GateCheck, GateProgress, GateRow, GateState, Level,
    TaskRow, now_ms,
};
use settle::Settle;
use std::sync::Arc;
use std::time::Duration;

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

/// What one step of the gate did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The queue is empty.
    Idle,
    /// An entry ended: merged, sent back or held.
    Done,
    /// The entry could not be worked on now; try again later.
    Wait(String),
    /// The run is paused: the gate waits for it to resume.
    Paused,
    /// The controller is stopping; the entry is picked up after the restart.
    Stopped,
}

/// The limit on merge-conflict send-backs: `max_conflict_send_backs`, or `max_send_backs` when 0.
pub(super) fn conflict_send_back_limit(settings: &crate::run::RunSettings) -> u32 {
    if settings.max_conflict_send_backs == 0 { settings.max_send_backs } else { settings.max_conflict_send_backs }
}

/// Whether what passed the gate on a main of before stays passed: then ready attempts land
/// together, after one check of all of them on the main of that moment (`gate_batch_size` above 1).
/// With a size of 1, or while the run's parallel switch is off, an attempt lands only on the very
/// main it was checked on. A store that cannot be read counts as off, as everywhere in the gate.
pub(in crate::run) async fn pooled(ctx: &crate::run::RunCtx) -> bool {
    ctx.settings.gate_batch_size > 1 && !ctx.store.gate_parallel_off(ctx.run_id).await.unwrap_or(true)
}

/// What a held task's record says of the send-back that was one too many.
pub(super) fn held_for(cause: &str, reason: &str, attempt: Option<i64>) -> FailureInfo {
    let class = if cause == "conflict" { FailureClass::Conflict } else { FailureClass::TaskCode };
    FailureInfo::now(cause, reason, now_ms(), attempt, Some(class))
}

/// Whether a task's send-back history holds it for the overseer. Under the legacy policy and
/// the default `max_conflict_send_backs = 0` every send-back counts alike (the existing
/// behavior); under the optimistic policy or an explicit conflict limit, merge conflicts and
/// other causes hold separately: `max_send_backs` for the others and the conflict limit for
/// conflicts.
pub(super) fn send_back_holds(settings: &crate::run::RunSettings, data: &andaime_store::TaskData) -> bool {
    let separated =
        settings.lease_policy == andaime_store::LeasePolicy::Optimistic || settings.max_conflict_send_backs > 0;
    if !separated {
        return data.send_backs >= settings.max_send_backs;
    }
    let conflicts = data.conflict_send_backs.min(data.send_backs);
    let others = data.send_backs.saturating_sub(conflicts);
    others >= settings.max_send_backs || conflicts >= conflict_send_back_limit(settings)
}

/// The persisted gate event detail: conflict-caused send-backs start with `merge conflict: `.
pub(super) fn send_back_detail(reason: &str, conflict: bool) -> String {
    let line = gist(reason);
    if conflict { format!("merge conflict: {line}") } else { line }
}

/// Maps an attempt's typed send-back cause to the committer's cause.
pub(super) fn unmerged_cause(cause: &str) -> UnmergedCause {
    match cause {
        "done_test" => UnmergedCause::DoneTestFailed,
        "audit" => UnmergedCause::AuditSendBack,
        "env_command_not_found" => UnmergedCause::EnvCommandNotFound,
        "env_missing_module" => UnmergedCause::EnvMissingModule,
        "env_toolchain" => UnmergedCause::EnvToolchain,
        "packet_noop_done_test" => UnmergedCause::PacketInvalid,
        "packet_done_test_syntax" => UnmergedCause::PacketSyntax,
        _ => UnmergedCause::CheckFailed,
    }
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

/// What the look at a waiting entry's branch found.
pub(super) enum Precheck {
    /// The entry was ended without an attempt.
    Ended(Step),
    /// There may be something to merge; `None` when main or the branch has no commit to compare.
    Open(Option<BranchCheck>),
}

/// The two commits a waiting entry's branch was checked with. While neither moves, the check says
/// the same again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BranchCheck {
    pub head: String,
    pub main: String,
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

    /// Sends a task back without creating an attempt (the task, or its branch, is gone): the old
    /// wrapper transaction, events, branch cleanup and the `max_send_backs` hold.
    pub(super) async fn sent_back_without_attempt(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        checks: &[GateCheck],
        reason: &str,
        cause: SendBackCause,
    ) -> Result<(), GateError> {
        let mut data = task.data.clone();
        let conflict = cause == SendBackCause::Conflict;
        data.send_backs = data.send_backs.saturating_add(1);
        if conflict {
            data.conflict_send_backs = data.conflict_send_backs.saturating_add(1);
        }
        let maxed = send_back_holds(&self.ctx.settings, &data);
        let detail = send_back_detail(reason, conflict);
        if maxed {
            data.held_for.push(held_for(cause.as_str(), reason, None));
            self.ctx.store.gate_held(entry.id, &task.id, Some(checks), reason, &data).await?;
            tracing::warn!(
                task = %task.id,
                send_backs = data.send_backs,
                conflict_send_backs = data.conflict_send_backs,
                reason = %gist(reason),
                "the gate held a task for the overseer"
            );
            let title = format!("{} held by the gate for the overseer", task.id);
            self.event(Level::Warn, &task.id, title, detail).await;
            self.ctx.emit(RunEvent::Task { id: task.id.clone() });
            self.ctx.emit(RunEvent::Gate);
            self.delete_gate_branches(task, entry).await;
            let agent = task.owner.clone().unwrap_or_else(|| "gate".to_owned());
            let why = format!(
                "{} was sent back {} times and is paused; the last time: {}",
                task.id,
                data.send_backs,
                gist(reason)
            );
            self.escalate(&agent, why);
            self.metrics.record_send_back(SendBackCause::MaxSendBacks);
            self.metrics.record_hold();
        } else {
            self.ctx.store.gate_sent_back(entry.id, &task.id, checks, reason, &data).await?;
            tracing::info!(
                task = %task.id,
                send_backs = data.send_backs,
                conflict_send_backs = data.conflict_send_backs,
                reason = %gist(reason),
                "the gate sent a task back"
            );
            let title = format!("{} sent back by the gate", task.id);
            self.event(Level::Note, &task.id, title, detail).await;
            self.ctx.emit(RunEvent::Task { id: task.id.clone() });
            self.ctx.emit(RunEvent::Gate);
            self.delete_gate_branches(task, entry).await;
            self.metrics.record_send_back(cause);
        }
        Ok(())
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

    /// Whether `commit` is on main already. A commit the repository does not have is not.
    async fn on_main(&self, commit: &str) -> Result<bool, GateError> {
        let (repos, project) = (&self.ctx.repos, self.project());
        if !full_sha(commit) || !repos.has_commit(project, commit).await? {
            return Ok(false);
        }
        match repos.rev(project, MAIN).await? {
            Some(main) => Ok(repos.is_ancestor(project, commit, &main).await?),
            None => Ok(false),
        }
    }

    /// Classifies a waiting entry's task branch before an attempt is claimed: a missing branch
    /// is sent back as before, a branch still at main is sent back once with a clear reason
    /// (nothing to merge, not an infrastructure failure), and a branch whose head is already
    /// contained in main is finalized books-only without claiming an attempt or moving main.
    pub(super) async fn precheck_waiting_branch(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        branch: &str,
    ) -> Result<Precheck, GateError> {
        let Some(head) = self.ctx.repos.rev(self.project(), branch).await? else {
            let reason = format!("The branch {branch} was never pushed: finish the task again.");
            self.sent_back_without_attempt(entry, task, &[], &reason, SendBackCause::Check).await?;
            return Ok(Precheck::Ended(Step::Done));
        };
        let Some(main) = self.ctx.repos.rev(self.project(), MAIN).await? else {
            return Ok(Precheck::Open(None));
        };
        if !full_sha(&head) || !full_sha(&main) {
            return Ok(Precheck::Open(None));
        }
        if head == main {
            let reason = format!(
                "The branch {branch} has no commits beyond main: nothing to merge. Make and commit the task's \
                 change, then finish again."
            );
            self.sent_back_without_attempt(entry, task, &[], &reason, SendBackCause::Check).await?;
            return Ok(Precheck::Ended(Step::Done));
        }
        if self.ctx.repos.has_commit(self.project(), &head).await?
            && self.ctx.repos.is_ancestor(self.project(), &head, &main).await?
        {
            let progress = self.ctx.store.gate_progress(entry.id).await?.unwrap_or_default();
            self.legacy_merged(entry, task, &head, &progress).await?;
            return Ok(Precheck::Ended(Step::Done));
        }
        Ok(Precheck::Open(Some(BranchCheck { head, main })))
    }

    /// Sends a waiting entry back whose done-test cannot be read by the shell, or by Python: no attempt of it could ever
    /// pass, so none is spent. Like every fault of the packet it is not charged to the task.
    /// Returns whether it did.
    pub(super) async fn refuse_bad_done_test(&self, entry: &GateRow, task: &TaskRow) -> Result<bool, GateError> {
        let Some(why) = failure::unreadable_done_test(&task.data.done_test) else { return Ok(false) };
        let reason = attempt::unreadable_reason(&task.data.done_test, &why);
        let cause = UnmergedCause::PacketSyntax.cause_str();
        self.ctx.store.gate_sent_back_for(entry.id, &task.id, cause, &reason, &task.data).await?;
        tracing::warn!(task = %task.id, %cause, %why, "the gate sent a task back whose done-test cannot be read");
        let title = format!("{} sent back by the gate (invalid task packet)", task.id);
        self.event(Level::Note, &task.id, title, format!("invalid task packet: {}", gist(&reason))).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        self.ctx.emit(RunEvent::Gate);
        self.delete_gate_branches(task, entry).await;
        self.metrics.record_failure_class(failure::class_of(cause).as_str());
        self.metrics.record_send_back(SendBackCause::PacketInvalid);
        Ok(true)
    }

    /// Recovers a legacy post-CAS entry (an older controller moved main and stopped before the
    /// books): a `checking` row with no active attempt, `commit_sha` already on main. Books only.
    pub(super) async fn recover_legacy_post_cas(&self, entry: &GateRow, task: &TaskRow) -> Result<bool, GateError> {
        if entry.state != GateState::Checking {
            return Ok(false);
        }
        let Some(commit) = entry.commit_sha.clone() else {
            return Ok(false);
        };
        if self.ctx.store.active_gate_attempt_for(entry.id).await?.is_some() || !self.on_main(&commit).await? {
            return Ok(false);
        }
        let progress = self.ctx.store.gate_progress(entry.id).await?.unwrap_or_default();
        self.legacy_merged(entry, task, &commit, &progress).await?;
        Ok(true)
    }

    /// Finalizes books for a legacy entry (an older controller moved main and stopped before the
    /// books): records a synthetic merged attempt and writes books only, never moving main.
    async fn legacy_merged(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        commit: &str,
        progress: &GateProgress,
    ) -> Result<(), GateError> {
        let attempt_no = self.ctx.store.gate_attempt_next_no(entry.id).await?;
        let dir = repo::gate_dir(self.project());
        let branch = progress.branch.clone().unwrap_or_default();
        let main = progress.main.as_ref().filter(|m| m.commit == commit);
        let Some(ready) = self
            .ctx
            .store
            .gate_attempt_legacy_merged(
                entry.id,
                &task.id,
                attempt_no,
                &dir,
                &branch,
                commit,
                &entry.checks,
                &task.data,
                progress.sample,
                main,
            )
            .await?
        else {
            return Err(GateError::Store(andaime_store::StoreError::Refused("legacy gate merge was refused")));
        };
        tracing::info!(task = %task.id, %commit, unblocked = ready.len(), "the gate recovered a legacy merge: main moved");
        let title = format!("{} merged", task.id);
        self.event(Level::Info, &task.id, title, task.title.clone()).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        for id in ready {
            self.ctx.emit(RunEvent::Task { id });
        }
        self.ctx.emit(RunEvent::Gate);
        self.delete_branch(&repo::task_branch(task)).await;
        self.delete_gate_branches(task, entry).await;
        self.metrics.record_attempt_merged();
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

    /// Works the next entry to its end, if it can (the serial one-entry driver; fresh entries use
    /// attempt number 0 and the same exec ids and branch shape as before).
    ///
    /// # Errors
    /// The store or the repository failed before the entry could be worked on.
    pub async fn step(&mut self) -> Result<Step, GateError> {
        if self.run_paused().await? {
            return Ok(Step::Paused);
        }
        let open = self.ctx.store.gate_open_entries(self.ctx.run_id).await?;
        let tasks = self.ctx.store.open_tasks(self.ctx.run_id).await?;
        let Some(entry) = choose_next(open, &tasks, self.ctx.settings.lease_policy) else {
            return Ok(Step::Idle);
        };
        let Some(task) = self.ctx.store.task(&entry.task_id).await? else {
            self.ctx.store.gate_update(entry.id, GateState::SentBack, &[], "the task no longer exists", None).await?;
            self.ctx.emit(RunEvent::Gate);
            return Ok(Step::Done);
        };
        let active = self.ctx.store.active_gate_attempt_for(entry.id).await?;
        // Stopped after main moved but before the books were written (legacy store): books only.
        if active.is_none() && self.recover_legacy_post_cas(&entry, &task).await? {
            return Ok(Step::Done);
        }
        let branch = repo::task_branch(&task);
        if active.is_none() {
            if let Precheck::Ended(step) = self.precheck_waiting_branch(&entry, &task, &branch).await? {
                return Ok(step);
            }
            if self.refuse_bad_done_test(&entry, &task).await? {
                return Ok(Step::Done);
            }
        }
        loop {
            if self.run_paused().await? {
                return Ok(Step::Paused);
            }
            let mut attempt = self.ctx.store.active_gate_attempt_for(entry.id).await?;
            if let Some(a) = attempt.clone() {
                let plan_fp = repo::plan_fingerprint(&self.ctx.settings, &task);
                let worker = a.worker_id.clone().unwrap_or_default();
                let env_tag = self
                    .exec
                    .worker_info(&worker)
                    .map(|w| env::env_from_worker(self.project(), &w).tag())
                    .unwrap_or_default();
                let branch_head = self.ctx.repos.rev(self.project(), &branch).await?;
                let invalid = if a.plan_fp != plan_fp {
                    Some(("plan_changed", "the check plan changed while the attempt ran".to_owned()))
                } else if !self.keeps(&worker) {
                    Some(("worker_gone", format!("the gate worker {worker} cannot host the gate now")))
                } else if env_tag != a.env_tag && !self.exec.away(&worker) {
                    Some(("env_changed", "the gate worker's environment changed while the attempt ran".to_owned()))
                } else if a.task_head_sha.as_deref().is_some_and(|head| branch_head.as_deref() != Some(head)) {
                    Some(("task_branch_changed", format!("the task branch {branch} moved while the attempt ran")))
                } else {
                    None
                };
                if let Some((cause, reason)) = invalid {
                    let prefix = attempt_exec_prefix(&task.id, entry.id, a.attempt_no);
                    let _ = self.exec.abandon_prefix(&worker, &prefix, &reason).await;
                    self.committer.supersede(&a, cause, &reason, MoveDelta::NONE, 0).await?;
                    attempt = None;
                }
            }
            let attempt = if let Some(a) = attempt {
                a
            } else {
                if let Precheck::Ended(step) = self.precheck_waiting_branch(&entry, &task, &branch).await? {
                    return Ok(step);
                }
                if let Some(why) = self.audit_away().await {
                    return Ok(Step::Wait(why));
                }
                let online = self.eligible();
                if online.is_empty() {
                    return Ok(Step::Wait("no gate worker is online".into()));
                }
                // The same worker admission as selection: a free worker with room for the
                // reserved agent-work slot plus the attempt's call width (P1-2 parity).
                let agents = self.ctx.store.agents(self.ctx.run_id).await?;
                let working = self.live.working_on();
                let online_set: std::collections::HashSet<String> = online.iter().cloned().collect();
                let reserve = reserve_for(&tasks, &agents, &working, &online_set, self.ctx.settings.lease_policy);
                let width = call_width_for(self.project_test(), &task);
                let needed = reserve.saturating_add(width);
                let active = self.ctx.store.active_gate_attempts(self.ctx.run_id).await?;
                let mut wait_reason: Option<String> = None;
                let mut chosen: Option<String> = None;
                for candidate in &online {
                    if !self.exec.stays(candidate) {
                        wait_reason.get_or_insert_with(|| format!("gate worker {candidate} is about to be updated"));
                        continue;
                    }
                    if active.iter().any(|a| a.worker_id.as_deref() == Some(candidate.as_str())) {
                        wait_reason.get_or_insert_with(|| {
                            format!("gate worker {candidate} already runs an attempt for this project")
                        });
                        continue;
                    }
                    let cap = self.exec.worker_capacity(candidate);
                    let capacity = cap.map_or(u32::MAX, |c| c.capacity.max(1));
                    let reported = cap.map_or(0, |c| c.running);
                    let open = u32::try_from(self.ctx.store.open_execs(candidate).await?.len()).unwrap_or(u32::MAX);
                    let available = capacity.saturating_sub(reported.max(open));
                    if available >= needed {
                        chosen = Some(candidate.clone());
                        break;
                    }
                    let why = if available < width {
                        format!(
                            "gate worker {candidate} has {available} free slot(s), less than the call width {width}"
                        )
                    } else {
                        format!(
                            "gate worker {candidate} has {available} free slot(s); {reserve} reserved for ready work and \
                             call width {width} need {needed}"
                        )
                    };
                    wait_reason.get_or_insert(why);
                }
                // `last_worker` is settle-only: a new attempt takes the first eligible worker that
                // fits (the same order the scheduler's serial selection makes).
                let Some(worker) = chosen else {
                    return Ok(Step::Wait(
                        wait_reason.unwrap_or_else(|| "no gate worker has headroom for the attempt".into()),
                    ));
                };
                let attempt_no = self.ctx.store.gate_attempt_next_no(entry.id).await?;
                let ulid = repo::new_ulid();
                let dir = repo::attempt_dir(self.project(), entry.id, attempt_no, &ulid);
                let gate_branch_name = repo::gate_branch(&task, &entry, attempt_no);
                let plan_fp = repo::plan_fingerprint(&self.ctx.settings, &task);
                let env_tag = self
                    .exec
                    .worker_info(&worker)
                    .map(|w| env::env_from_worker(self.project(), &w).tag())
                    .unwrap_or_default();
                let carry = select::carry_for_next(self.ctx.store.latest_gate_attempt(entry.id).await?.as_ref());
                if let Some(a) = self
                    .ctx
                    .store
                    .claim_gate_attempt(
                        entry.id,
                        attempt_no,
                        0,
                        &worker,
                        &dir,
                        &gate_branch_name,
                        &plan_fp,
                        &env_tag,
                        carry,
                    )
                    .await?
                {
                    self.last_worker = Some(worker);
                    self.metrics.record_attempt_started();
                    self.ctx.emit(RunEvent::Gate);
                    a
                } else {
                    let now_entry = self.ctx.store.gate_row(entry.id).await?;
                    if now_entry.is_none_or(|g| !matches!(g.state, GateState::Queued | GateState::Checking)) {
                        return Ok(Step::Done);
                    }
                    return Ok(Step::Wait("the gate entry could not be claimed".into()));
                }
            };
            if matches!(attempt.state, AttemptState::Ready | AttemptState::Landing) {
                let fresh_entry = self.ctx.store.gate_row(entry.id).await?.unwrap_or_else(|| entry.clone());
                let fresh_task = self.ctx.store.task(&task.id).await?.unwrap_or_else(|| task.clone());
                let out = Box::pin(self.committer.land(&attempt, &fresh_entry, &fresh_task)).await?;
                match out {
                    LandOutcome::Merged { .. } => return Ok(Step::Done),
                    LandOutcome::Paused => return Ok(Step::Paused),
                    LandOutcome::Stale { kind, .. } => {
                        if let Some(step) = self.after_move(&fresh_entry, &fresh_task, attempt.id, kind, true).await? {
                            return Ok(step);
                        }
                    }
                    LandOutcome::Superseded { .. } => {}
                    LandOutcome::Refused { reason } => return Ok(Step::Wait(reason)),
                }
                continue;
            }
            let outcome = Box::pin(run_attempt(
                &self.ctx,
                &self.exec,
                &self.metrics,
                &self.committer,
                attempt.clone(),
                entry.clone(),
                task.clone(),
            ))
            .await;
            match outcome {
                AttemptOutcome::Ready { .. } => {
                    let fresh_entry = self.ctx.store.gate_row(entry.id).await?.unwrap_or_else(|| entry.clone());
                    let fresh_task = self.ctx.store.task(&task.id).await?.unwrap_or_else(|| task.clone());
                    let out = Box::pin(self.committer.land(&attempt, &fresh_entry, &fresh_task)).await?;
                    match out {
                        LandOutcome::Merged { .. } => return Ok(Step::Done),
                        LandOutcome::Paused => return Ok(Step::Paused),
                        LandOutcome::Stale { kind, .. } => {
                            if let Some(step) =
                                self.after_move(&fresh_entry, &fresh_task, attempt.id, kind, true).await?
                            {
                                return Ok(step);
                            }
                        }
                        LandOutcome::Superseded { .. } => {}
                        LandOutcome::Refused { reason } => return Ok(Step::Wait(reason)),
                    }
                }
                AttemptOutcome::Conflict { base, onto, files } => {
                    let told = self.committer.conflict((&attempt, &entry, &task), (&onto, &base), &files);
                    let out = Box::pin(told).await?;
                    if let Some(step) = self.unmerged_step(&entry, &task, &attempt, out).await? {
                        return Ok(step);
                    }
                }
                AttemptOutcome::SentBack { reason, cause, .. } => {
                    let cause = unmerged_cause(cause);
                    let told = self.committer.unmerged(&attempt, &entry, &task, cause, &reason, None);
                    let out = Box::pin(told).await?;
                    if let Some(step) = self.unmerged_step(&entry, &task, &attempt, out).await? {
                        return Ok(step);
                    }
                }
                AttemptOutcome::Held { reason, .. } => {
                    let cause = UnmergedCause::AuditNoVerdict;
                    let told = self.committer.unmerged(&attempt, &entry, &task, cause, &reason, None);
                    let out = Box::pin(told).await?;
                    if let Some(step) = self.unmerged_step(&entry, &task, &attempt, out).await? {
                        return Ok(step);
                    }
                }
                AttemptOutcome::Stale { .. } => {
                    let new_main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
                    let kind = self.committer.classify_main(&new_main).await?;
                    let (cause, reason) = move_cause(kind, &task.id, &new_main);
                    self.committer.supersede(&attempt, cause, &reason, MoveDelta::of(kind), 0).await?;
                    if let Some(step) = self.after_move(&entry, &task, attempt.id, kind, true).await? {
                        return Ok(step);
                    }
                }
                AttemptOutcome::WorkerGone(why) => {
                    let worker = attempt.worker_id.clone().unwrap_or_default();
                    let prefix = attempt_exec_prefix(&task.id, entry.id, attempt.attempt_no);
                    let _ = self.exec.abandon_prefix(&worker, &prefix, &why).await;
                    self.committer.supersede(&attempt, "worker_gone", &why, MoveDelta::NONE, 0).await?;
                    if self.eligible().is_empty() {
                        return Ok(Step::Wait(why));
                    }
                }
                AttemptOutcome::Infra(e) => {
                    let why = e.to_string();
                    let row = self.committer.supersede(&attempt, "infra", &why, MoveDelta::NONE, 1).await?;
                    let failures = row.as_ref().map_or(1, |r| r.failures);
                    self.metrics.record_failure_class(failure::FailureClass::WorkerInfra.as_str());
                    self.event(Level::Warn, &task.id, format!("The gate could not check {}", task.id), why.clone())
                        .await;
                    if self.hold_after_infra(&entry, &task, failures, &why).await? {
                        return Ok(Step::Done);
                    }
                    return Ok(Step::Wait(why));
                }
                AttemptOutcome::Wait(why) => return Ok(Step::Wait(why)),
                AttemptOutcome::Paused => return Ok(Step::Paused),
                AttemptOutcome::Stopped => return Ok(Step::Stopped),
                AttemptOutcome::Told { late } => {
                    Box::pin(self.told_late(&attempt, late.as_deref())).await?;
                    return Ok(Step::Done);
                }
                AttemptOutcome::Superseded { cause, reason } => {
                    if let Some(a) = self.ctx.store.gate_attempt(attempt.id).await?
                        && a.state.is_active()
                    {
                        self.committer
                            .supersede(&a, cause, &reason, MoveDelta::NONE, u32::from(cause == "infra"))
                            .await?;
                    }
                    let class = failure::class_of(cause);
                    self.metrics.record_failure_class(class.as_str());
                    // A baseline-red main or environment fault is not the task's: the entry stays
                    // in the gate and retries after backoff, with one event/escalation per cause.
                    if cause == "baseline_red_main" {
                        let key = format!("baseline:{}", reason.split("): ").next().unwrap_or(&reason));
                        if self.note_fault(&key) {
                            self.event(Level::Warn, &task.id, "gate.baseline_red_main".into(), reason.clone()).await;
                            self.escalate("gate", format!("{}: {reason}", task.id));
                        }
                        return Ok(Step::Wait(reason));
                    }
                    if class == failure::FailureClass::Environment {
                        if self.note_fault(&format!("env:{reason}")) {
                            self.event(Level::Warn, &task.id, "gate.environment_fault".into(), reason.clone()).await;
                            self.escalate("gate", format!("{}: {reason}", task.id));
                        }
                        return Ok(Step::Wait(reason));
                    }
                    // A worker fault does not count toward the entry's hold budget; back off
                    // before the next round instead of re-merging immediately in this step. The
                    // same goes for an audit model that went away during the attempt, and for tests
                    // that fail with everybody's work.
                    if matches!(
                        cause,
                        "worker_fault" | "worker_lost_checkout" | "audit_unavailable" | chance::EVERYBODYS
                    ) {
                        return Ok(Step::Wait(reason));
                    }
                }
            }
        }
    }

    async fn unmerged_step(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt: &andaime_store::GateAttemptRow,
        out: UnmergedOutcome,
    ) -> Result<Option<Step>, GateError> {
        match out {
            UnmergedOutcome::SentBack { .. } | UnmergedOutcome::Held { .. } => Ok(Some(Step::Done)),
            UnmergedOutcome::Stale { kind, .. } => self.after_move(entry, task, attempt.id, kind, true).await,
            UnmergedOutcome::Superseded { .. } => Ok(None),
        }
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
mod tests;
