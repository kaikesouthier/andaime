//! The gate committer: the only place main moves, terminal gate/task books are written and gate
//! branches are deleted. Everything happens under the run's landing lock.

use super::below::{self, Ground};
use super::metrics::{GateMetrics, SendBackCause};
use super::select::sibling_losses;
use super::{GateControl, GateError, GateExec, groups};
use crate::git::{MAIN, full_sha};
use crate::run::repo::{self, batch_plan_fingerprint, gist, plan_fingerprint, short_commit, task_branch};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{
    AttemptEnd, AttemptState, BatchState, GateAttemptRow, GateBatchEntryRow, GateBatchRow, GateRow, GateState, Level,
    TaskRow, TaskState, now_ms,
};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Whether a main move came from a sibling gate landing of this run or from something external.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveKind {
    Sibling,
    External,
}

/// What the committer did with a ready attempt.
#[derive(Debug)]
pub enum LandOutcome {
    Merged {
        commit: String,
        ready: Vec<String>,
    },
    Stale {
        new_main: String,
        kind: MoveKind,
    },
    /// The run is paused: the attempt stays ready, nothing moved.
    Paused,
    /// The attempt/task/plan/branch changed under the committer; the caller retries.
    Superseded {
        reason: String,
    },
    /// The CAS raced or the conditional books refused; the caller retries on the next tick.
    Refused {
        reason: String,
    },
}

/// What the committer did with a ready batch.
#[derive(Debug)]
pub enum BatchLandOutcome {
    Merged {
        commit: String,
        ready: Vec<String>,
    },
    Stale {
        new_main: String,
        kind: MoveKind,
    },
    /// The run is paused: the batch stays ready, nothing moved.
    Paused,
    /// The batch or a member changed under the committer; the caller retries.
    Superseded {
        reason: String,
    },
    /// The CAS raced or the conditional books refused; retry on the next tick.
    Refused {
        reason: String,
    },
}

/// Why an attempt ended unmerged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmergedCause {
    CheckFailed,
    DoneTestFailed,
    AuditSendBack,
    Conflict,
    AuditNoVerdict,
    Hold,
    /// The task's done-test (or a configured check) could not run: command/interpreter missing.
    EnvCommandNotFound,
    /// A Python `-m <module>` runner (pytest, ...) is missing from the worker.
    EnvMissingModule,
    /// Another interpreter/toolchain-level environment fault.
    EnvToolchain,
    /// The task packet itself is invalid (e.g. a placeholder/no-op done-test).
    PacketInvalid,
    /// The task's done-test is not valid shell, so it can never pass.
    PacketSyntax,
}

impl UnmergedCause {
    /// Whether a failure of this cause is the task's and consumes its send-back budget.
    #[must_use]
    pub fn charges_task(self) -> bool {
        matches!(self, Self::CheckFailed | Self::DoneTestFailed | Self::AuditSendBack | Self::Conflict)
    }

    /// The stable cause string stored on the attempt and in task data.
    #[must_use]
    pub fn cause_str(self) -> &'static str {
        match self {
            Self::CheckFailed => "check",
            Self::DoneTestFailed => "done_test",
            Self::AuditSendBack => "audit",
            Self::Conflict => "conflict",
            Self::AuditNoVerdict => "audit_no_verdict",
            Self::Hold => "hold",
            Self::EnvCommandNotFound => "env_command_not_found",
            Self::EnvMissingModule => "env_missing_module",
            Self::EnvToolchain => "env_toolchain",
            Self::PacketInvalid => "packet_invalid_noop_done_test",
            Self::PacketSyntax => "packet_invalid_done_test_syntax",
        }
    }
}

/// Move accounting for one supersession.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MoveDelta {
    pub total: u32,
    pub external: u32,
}

impl MoveDelta {
    pub const NONE: Self = Self { total: 0, external: 0 };

    #[must_use]
    pub fn of(kind: MoveKind) -> Self {
        match kind {
            MoveKind::Sibling => Self { total: 1, external: 0 },
            MoveKind::External => Self { total: 1, external: 1 },
        }
    }
}

/// What `unmerged` wrote.
#[derive(Debug)]
pub enum UnmergedOutcome {
    SentBack { escalated_to: Option<String> },
    Held { escalated: bool },
    Stale { new_main: String, kind: MoveKind },
    Superseded { reason: String },
}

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

    async fn emit_merged(&self, entry: &GateRow, task: &TaskRow, commit: &str, ready: Vec<String>, cas_win: bool) {
        tracing::info!(task = %task.id, %commit, unblocked = ready.len(), "the gate merged a task: main moved");
        let title = format!("{} merged", task.id);
        super::attempt::record_gate_event(&self.ctx, Level::Info, &task.id, title, task.title.clone()).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        for id in ready {
            self.ctx.emit(RunEvent::Task { id });
        }
        self.ctx.emit(RunEvent::Gate);
        self.delete_branch(&task_branch(task)).await;
        self.delete_entry_branches(task, entry).await;
        self.metrics.record_attempt_merged();
        if cas_win {
            self.metrics.record_cas_win();
        }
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

    async fn delete_batch_branches(&self, batch_id: i64) {
        let prefix = repo::batch_branch_prefix(batch_id);
        if let Err(e) = self.ctx.repos.delete_branches(self.project(), &prefix).await {
            tracing::warn!(%prefix, error = %e, "could not delete the step branches of a batch");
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

    async fn bad(&self, task: &TaskRow, title: String, detail: String) {
        super::attempt::record_gate_event(&self.ctx, Level::Bad, &task.id, title, detail).await;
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

    async fn land_as(&self, attempt: &GateAttemptRow, entry: &GateRow, keep: bool) -> Result<LandOutcome, GateError> {
        let _guard = self.control.lock().await;
        let run_paused = self.ctx.store.run_by_id(self.ctx.run_id).await?.is_some_and(|r| r.paused);
        if run_paused {
            return Ok(LandOutcome::Paused);
        }
        let Some(current) = self.ctx.store.gate_attempt(attempt.id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the attempt no longer exists".into() });
        };
        if !matches!(current.state, AttemptState::Ready | AttemptState::Landing) {
            return Ok(LandOutcome::Superseded {
                reason: format!("the attempt is {} not ready to land", current.state),
            });
        }
        let active = self.ctx.store.active_gate_attempt_for(entry.id).await?;
        if active.as_ref().map(|a| a.id) != Some(current.id) {
            return Ok(LandOutcome::Superseded {
                reason: "the attempt is no longer the entry's active attempt".into(),
            });
        }
        let Some(row) = self.ctx.store.gate_row(entry.id).await? else {
            self.supersede(&current, "orphaned", "the gate entry no longer exists", MoveDelta::NONE, 0).await?;
            return Ok(LandOutcome::Superseded { reason: "the gate entry no longer exists".into() });
        };
        let Some(task_now) = self.ctx.store.task(&row.task_id).await? else {
            self.supersede(&current, "orphaned", "the task no longer exists", MoveDelta::NONE, 0).await?;
            return Ok(LandOutcome::Superseded { reason: "the task no longer exists".into() });
        };
        if row.state != GateState::Checking || task_now.state != TaskState::Gate {
            self.supersede(&current, "invalid_state", "the gate entry or task moved", MoveDelta::NONE, 0).await?;
            return Ok(LandOutcome::Superseded {
                reason: "the gate entry or task is no longer waiting to land".into(),
            });
        }
        let branch = task_branch(&task_now);
        let current_main = self.ctx.repos.rev(self.project(), MAIN).await?;
        // A recovered landing (or a ready attempt whose CAS already moved main) is finalized
        // books-only as soon as the candidate is on main, before the plan, task branch and
        // candidate re-verification of a not-yet-landed attempt: those may have changed while
        // the attempt was landing and must not supersede a commit main already holds.
        if let Some(commit) = current.merged_sha.as_deref()
            && let Some(main) = current_main.as_deref()
            && (main == commit || self.ctx.repos.is_ancestor(self.project(), commit, main).await?)
        {
            // A no-op candidate (`merged_sha == base_sha`) never moved main: only finalize it
            // when the controller's own repository proves the task head is already contained in
            // base and the task branch has not advanced past that head since.
            if current.base_sha.as_deref() == Some(commit) {
                let head = current.task_head_sha.clone().unwrap_or_default();
                let tree = current.tree_sha.clone().unwrap_or_default();
                let branch_now = self.ctx.repos.rev(self.project(), &branch).await?;
                if branch_now.as_deref() != Some(head.as_str()) {
                    self.supersede(
                        &current,
                        "task_branch_changed",
                        &format!("the task branch {branch} moved while the attempt ran"),
                        MoveDelta::NONE,
                        0,
                    )
                    .await?;
                    return Ok(LandOutcome::Superseded { reason: "the task branch moved".into() });
                }
                let valid = full_sha(&head)
                    && self.ctx.repos.has_commit(self.project(), &head).await?
                    && self.ctx.repos.is_ancestor(self.project(), &head, commit).await?
                    && self.ctx.repos.has_commit(self.project(), commit).await?
                    && self.ctx.repos.tree(self.project(), commit).await? == tree;
                if !valid {
                    let reason =
                        format!("the recorded no-op merge of {commit} with {branch} at {head} does not verify");
                    self.supersede(&current, "worker_fault", &reason, MoveDelta::NONE, 0).await?;
                    return Ok(LandOutcome::Superseded { reason });
                }
            } else if let Some(base) = current.base_sha.as_deref()
                && !super::attempt::base_on_main(&self.ctx.repos, self.project(), Some(main), base).await?
            {
                let reason =
                    format!("the recorded merge base {base} is not on main's history; the merge is not trusted");
                self.supersede(&current, "worker_fault", &reason, MoveDelta::NONE, 0).await?;
                return Ok(LandOutcome::Superseded { reason });
            }
            return self.finalize_locked(&current, &row, &task_now, main).await;
        }
        if groups::left(&current) {
            let reason = "what it left to its group was checked by nobody".to_owned();
            if !keep {
                self.supersede(&current, "checks_left", &reason, MoveDelta::NONE, 0).await?;
                return Ok(LandOutcome::Superseded { reason });
            }
            return Ok(LandOutcome::Refused { reason });
        }
        let (Some(base), Some(head), Some(commit), Some(tree)) = (
            current.base_sha.clone(),
            current.task_head_sha.clone(),
            current.merged_sha.clone(),
            current.tree_sha.clone(),
        ) else {
            return Ok(LandOutcome::Superseded { reason: "the attempt has no recorded candidate".into() });
        };
        if plan_fingerprint(&self.ctx.settings, &task_now) != current.plan_fp {
            self.supersede(
                &current,
                "plan_changed",
                "the check plan changed while the attempt ran",
                MoveDelta::NONE,
                0,
            )
            .await?;
            return Ok(LandOutcome::Superseded { reason: "the check plan changed".into() });
        }
        let branch_head = self.ctx.repos.rev(self.project(), &branch).await?;
        if branch_head.as_deref() != Some(head.as_str()) {
            self.supersede(
                &current,
                "task_branch_changed",
                &format!("the task branch {branch} moved while the attempt ran"),
                MoveDelta::NONE,
                0,
            )
            .await?;
            return Ok(LandOutcome::Superseded { reason: "the task branch moved".into() });
        }
        let candidate_ok = self.verify_candidate(&base, &head, &commit, &tree).await?;
        if !candidate_ok {
            self.supersede(
                &current,
                "worker_fault",
                "the attempt's merge candidate is no longer the repository's merge of its base and task head",
                MoveDelta::NONE,
                0,
            )
            .await?;
            return Ok(LandOutcome::Superseded { reason: "the merge candidate is gone".into() });
        }
        let Some(main) = current_main else {
            return Ok(LandOutcome::Refused { reason: "main has no commit".into() });
        };
        if !super::attempt::base_on_main(&self.ctx.repos, self.project(), Some(&main), &base).await? {
            let (cause, reason) = below::moved(&task_now).unwrap_or_else(|| {
                let why = "is not on main's history; the worker's merge is not trusted";
                ("worker_fault", format!("the attempt's merge base {base} {why}"))
            });
            self.supersede(&current, cause, &reason, MoveDelta::NONE, 0).await?;
            return Ok(LandOutcome::Superseded { reason });
        }
        if main == base {
            if current.state == AttemptState::Ready && !self.ctx.store.attempt_landing(current.id).await? {
                return Ok(LandOutcome::Superseded { reason: "the attempt changed before landing".into() });
            }
            let started = Instant::now();
            match self.ctx.repos.move_main(self.project(), &commit, &base).await {
                Ok(true) => {
                    let mut timings = current.timings;
                    timings.landing_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let _ = self.ctx.store.attempt_timings(current.id, &timings).await;
                    let mut data = task_now.data.clone();
                    if current.task_tests.is_some() {
                        data.tests = current.task_tests;
                    }
                    let main_verdict = current.main_test.clone().filter(|m| m.commit == commit);
                    let Some(ready) = self
                        .ctx
                        .store
                        .gate_attempt_merged(
                            current.id,
                            row.id,
                            &task_now.id,
                            &current.checks,
                            &commit,
                            &data,
                            current.sample,
                            main_verdict.as_ref(),
                        )
                        .await?
                    else {
                        self.bad(
                            &task_now,
                            format!("The gate could not write the merge books for {}", task_now.id),
                            "the compare-and-swap moved main, but the conditional gate/task rows refused".into(),
                        )
                        .await;
                        return Ok(LandOutcome::Refused { reason: "the terminal store write was refused".into() });
                    };
                    self.emit_merged(&row, &task_now, &commit, ready.clone(), true).await;
                    Ok(LandOutcome::Merged { commit, ready })
                }
                Ok(false) => {
                    let new_main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
                    self.decide_moved(&current, &row, &task_now, &new_main, keep).await
                }
                Err(e) => {
                    if current.state == AttemptState::Landing {
                        let _ = self.ctx.store.attempt_back_to_ready(current.id).await;
                    }
                    Err(e.into())
                }
            }
        } else {
            self.decide_moved(&current, &row, &task_now, &main, keep).await
        }
    }

    async fn verify_candidate(&self, base: &str, head: &str, commit: &str, tree: &str) -> Result<bool, GateError> {
        if !full_sha(commit) || !self.ctx.repos.has_commit(self.project(), commit).await? {
            return Ok(false);
        }
        if commit == base {
            return Ok(full_sha(head)
                && self.ctx.repos.has_commit(self.project(), head).await?
                && self.ctx.repos.is_ancestor(self.project(), head, base).await?
                && self.ctx.repos.tree(self.project(), base).await? == tree);
        }
        if self.ctx.repos.parents(self.project(), commit).await? != [base, head] {
            return Ok(false);
        }
        Ok(self.ctx.repos.tree(self.project(), commit).await? == tree)
    }

    /// Handles a main that moved between reading it and the CAS, or was already ahead. `keep` as
    /// in [`Self::land_or_keep`].
    async fn decide_moved(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        task: &TaskRow,
        main: &str,
        keep: bool,
    ) -> Result<LandOutcome, GateError> {
        let Some(commit) = attempt.merged_sha.as_deref() else {
            return Ok(LandOutcome::Superseded { reason: "the attempt has no merged commit".into() });
        };
        if main == commit || self.ctx.repos.is_ancestor(self.project(), commit, main).await? {
            return self.finalize_locked(attempt, entry, task, main).await;
        }
        if keep {
            // Marked as landing by now, or never: `false` says that it is ready already.
            self.ctx.store.attempt_back_to_ready(attempt.id).await?;
            return Ok(LandOutcome::Refused { reason: "main moved on; it lands with a batch".into() });
        }
        let kind = self.classify_main(main).await?;
        let (cause, reason) = match kind {
            MoveKind::Sibling => (
                "main_moved_sibling",
                format!("main moved to {} while the gate checked {}", short_commit(main), task.id),
            ),
            MoveKind::External => (
                "main_moved_external",
                format!("main moved to {} while the gate checked {}", short_commit(main), task.id),
            ),
        };
        self.supersede(attempt, cause, &reason, MoveDelta::of(kind), 0).await?;
        Ok(LandOutcome::Stale { new_main: main.to_owned(), kind })
    }

    /// Finalizes books for a candidate already on main (crash after CAS, or recovered landing):
    /// never moves main, writes the verdict for `current_main` only when it matches the
    /// candidate's recorded verdict, emits events and deletes branches.
    async fn finalize_locked(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        task: &TaskRow,
        current_main: &str,
    ) -> Result<LandOutcome, GateError> {
        let (Some(commit), Some(_tree)) = (attempt.merged_sha.clone(), attempt.tree_sha.clone()) else {
            return Ok(LandOutcome::Superseded { reason: "the attempt has no recorded candidate".into() });
        };
        let mut data = task.data.clone();
        if attempt.task_tests.is_some() {
            data.tests = attempt.task_tests;
        }
        let main_verdict = attempt.main_test.clone().filter(|m| m.commit == current_main);
        let Some(ready) = self
            .ctx
            .store
            .gate_attempt_merged(
                attempt.id,
                entry.id,
                &task.id,
                &attempt.checks,
                &commit,
                &data,
                attempt.sample,
                main_verdict.as_ref(),
            )
            .await?
        else {
            self.bad(
                task,
                format!("The gate could not write the merge books for {}", task.id),
                "the candidate was on main, but the conditional gate/task rows refused".into(),
            )
            .await;
            return Ok(LandOutcome::Refused { reason: "the terminal store write was refused".into() });
        };
        self.emit_merged(entry, task, &commit, ready.clone(), false).await;
        Ok(LandOutcome::Merged { commit, ready })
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
        let Some(current) = self.ctx.store.gate_attempt(attempt.id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the attempt no longer exists".into() });
        };
        let Some(row) = self.ctx.store.gate_row(entry.id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the gate entry no longer exists".into() });
        };
        let Some(task_now) = self.ctx.store.task(&row.task_id).await? else {
            return Ok(LandOutcome::Superseded { reason: "the task no longer exists".into() });
        };
        let main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
        self.finalize_locked(&current, &row, &task_now, &main).await
    }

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
            if moves.external == 0 && losses == super::HOLD_AFTER {
                tracing::warn!(task = %row.task_id, losses, "other landings keep moving main before a task can merge");
            }
        }
        self.ctx.emit(RunEvent::Gate);
        Ok(Some(row))
    }

    /// Ends a gate entry held with no active attempt left (move/failure threshold reached): the
    /// entry ends `sent_back`, the task pauses with the reason, the overseer hears of it and the
    /// entry's gate branches are deleted.
    ///
    /// # Errors
    /// The store or the repository failed.
    pub async fn hold_entry(&self, entry: &GateRow, task: &TaskRow, reason: &str) -> Result<(), GateError> {
        let wrote = self.ctx.store.gate_hold_entry(entry.id, &task.id, reason, &task.data).await?;
        if !wrote {
            return Ok(());
        }
        tracing::warn!(task = %task.id, reason = %gist(reason), "the gate held a task for the overseer");
        let title = format!("{} held by the gate for the overseer", task.id);
        super::attempt::record_gate_event(&self.ctx, Level::Warn, &task.id, title, gist(reason)).await;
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
            super::crowded::note(&self.ctx, &task.id, files, now_ms()).await;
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
        let Some(current) = self.ctx.store.gate_attempt(attempt.id).await? else {
            return Ok(UnmergedOutcome::Superseded { reason: "the attempt no longer exists".into() });
        };
        if !matches!(current.state, AttemptState::Running | AttemptState::Ready) {
            return Ok(UnmergedOutcome::Superseded {
                reason: format!("the attempt is {} no longer active", current.state),
            });
        }
        let active = self.ctx.store.active_gate_attempt_for(entry.id).await?;
        if active.as_ref().map(|a| a.id) != Some(current.id) {
            return Ok(UnmergedOutcome::Superseded { reason: "the attempt is no longer active".into() });
        }
        let Some(row) = self.ctx.store.gate_row(entry.id).await? else {
            self.supersede(&current, "orphaned", "the gate entry no longer exists", MoveDelta::NONE, 0).await?;
            return Ok(UnmergedOutcome::Superseded { reason: "the gate entry no longer exists".into() });
        };
        let Some(task_now) = self.ctx.store.task(&row.task_id).await? else {
            self.supersede(&current, "orphaned", "the task no longer exists", MoveDelta::NONE, 0).await?;
            return Ok(UnmergedOutcome::Superseded { reason: "the task no longer exists".into() });
        };
        if row.state != GateState::Checking || task_now.state != TaskState::Gate {
            self.supersede(&current, "invalid_state", "the gate entry or task moved", MoveDelta::NONE, 0).await?;
            return Ok(UnmergedOutcome::Superseded { reason: "the gate entry or task moved".into() });
        }
        if outcome == UnmergedCause::Conflict {
            let main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
            let base = conflict_base.unwrap_or_default();
            let ground = below::ground(&self.ctx, &task_now, base).await?;
            if ground == Ground::Gone
                && let Some((cause, reason)) = below::moved(&task_now)
            {
                self.supersede(&current, cause, &reason, MoveDelta::NONE, 0).await?;
                return Ok(UnmergedOutcome::Superseded { reason });
            }
            if base != main && !matches!(ground, Ground::Lower(_)) {
                let kind = self.classify_main(&main).await?;
                let cause = if kind == MoveKind::Sibling {
                    "conflict_stale_base_sibling"
                } else {
                    "conflict_stale_base_external"
                };
                self.supersede(
                    &current,
                    cause,
                    &format!("main moved to {} while the conflict was reported", short_commit(&main)),
                    MoveDelta::of(kind),
                    0,
                )
                .await?;
                return Ok(UnmergedOutcome::Stale { new_main: main, kind });
            }
        }
        let send_back = matches!(
            outcome,
            UnmergedCause::CheckFailed
                | UnmergedCause::DoneTestFailed
                | UnmergedCause::AuditSendBack
                | UnmergedCause::Conflict
        );
        // Environment/toolchain and invalid-packet failures are handed back for repair without
        // charging the task's send-back budget, and never hold/pause the task.
        let non_charging = matches!(
            outcome,
            UnmergedCause::EnvCommandNotFound
                | UnmergedCause::EnvMissingModule
                | UnmergedCause::EnvToolchain
                | UnmergedCause::PacketInvalid
                | UnmergedCause::PacketSyntax
        );
        if non_charging {
            let cause_str = outcome.cause_str();
            let class = super::failure::class_of(cause_str);
            let data = task_now.data.clone();
            let wrote = self
                .ctx
                .store
                .gate_attempt_unmerged(
                    current.id,
                    row.id,
                    &task_now.id,
                    AttemptEnd::SentBack,
                    None,
                    cause_str,
                    reason,
                    &data,
                )
                .await?;
            if !wrote {
                return Ok(UnmergedOutcome::Superseded {
                    reason: "the attempt was superseded before its books were written".into(),
                });
            }
            let label = match class {
                super::failure::FailureClass::Environment => "environment fault",
                super::failure::FailureClass::PacketInvalid => "invalid task packet",
                _ => "non-task fault",
            };
            tracing::warn!(
                task = %task_now.id,
                class = class.as_str(),
                cause = cause_str,
                reason = %gist(reason),
                "the gate sent a task back for repair without charging its send-back budget"
            );
            let title = format!("{} sent back by the gate ({label})", task_now.id);
            let detail = format!("{label}: {}", gist(reason));
            super::attempt::record_gate_event(&self.ctx, Level::Note, &task_now.id, title, detail).await;
            self.ctx.emit(RunEvent::Task { id: task_now.id.clone() });
            self.ctx.emit(RunEvent::Gate);
            self.delete_entry_branches(&task_now, &row).await;
            self.metrics.record_failure_class(class.as_str());
            let metric_cause = match class {
                super::failure::FailureClass::Environment => SendBackCause::Environment,
                super::failure::FailureClass::PacketInvalid => SendBackCause::PacketInvalid,
                _ => SendBackCause::Check,
            };
            self.metrics.record_send_back(metric_cause);
            return Ok(UnmergedOutcome::SentBack { escalated_to: None });
        }
        if send_back {
            let conflict = outcome == UnmergedCause::Conflict;
            let mut data = task_now.data.clone();
            data.send_backs = data.send_backs.saturating_add(1);
            if conflict {
                data.conflict_send_backs = data.conflict_send_backs.saturating_add(1);
            }
            let maxed = super::send_back_holds(&self.ctx.settings, &data);
            let detail = super::send_back_detail(reason, conflict);
            let cause_short = match outcome {
                UnmergedCause::CheckFailed => "check",
                UnmergedCause::DoneTestFailed => "done_test",
                UnmergedCause::AuditSendBack => "audit",
                UnmergedCause::Conflict => "conflict",
                _ => "hold",
            };
            let end = if maxed { AttemptEnd::Held } else { AttemptEnd::SentBack };
            if maxed {
                data.held_for.push(super::held_for(cause_short, reason, Some(current.id)));
            }
            let wrote = self
                .ctx
                .store
                .gate_attempt_unmerged(current.id, row.id, &task_now.id, end, None, cause_short, reason, &data)
                .await?;
            if !wrote {
                return Ok(UnmergedOutcome::Superseded {
                    reason: "the attempt was superseded before its books were written".into(),
                });
            }
            self.metrics.record_failure_class(super::failure::class_of(cause_short).as_str());
            if maxed {
                tracing::warn!(
                    task = %task_now.id,
                    send_backs = data.send_backs,
                    conflict_send_backs = data.conflict_send_backs,
                    reason = %gist(reason),
                    "the gate held a task for the overseer"
                );
                let title = format!("{} held by the gate for the overseer", task_now.id);
                super::attempt::record_gate_event(&self.ctx, Level::Warn, &task_now.id, title, detail).await;
                self.ctx.emit(RunEvent::Task { id: task_now.id.clone() });
                self.ctx.emit(RunEvent::Gate);
                self.delete_entry_branches(&task_now, &row).await;
                self.metrics.record_send_back(SendBackCause::MaxSendBacks);
                self.metrics.record_hold();
                let agent = task_now.owner.clone().unwrap_or_else(|| "gate".to_owned());
                let why = format!(
                    "{} was sent back {} times and is paused; the last time: {}",
                    task_now.id,
                    data.send_backs,
                    gist(reason)
                );
                self.escalate(&agent, why);
                Ok(UnmergedOutcome::SentBack { escalated_to: Some(agent) })
            } else {
                tracing::info!(
                    task = %task_now.id,
                    send_backs = data.send_backs,
                    conflict_send_backs = data.conflict_send_backs,
                    reason = %gist(reason),
                    "the gate sent a task back"
                );
                let title = format!("{} sent back by the gate", task_now.id);
                super::attempt::record_gate_event(&self.ctx, Level::Note, &task_now.id, title, detail).await;
                self.ctx.emit(RunEvent::Task { id: task_now.id.clone() });
                self.ctx.emit(RunEvent::Gate);
                self.delete_entry_branches(&task_now, &row).await;
                let metric_cause = match outcome {
                    UnmergedCause::CheckFailed => SendBackCause::Check,
                    UnmergedCause::DoneTestFailed => SendBackCause::DoneTest,
                    UnmergedCause::AuditSendBack => SendBackCause::Audit,
                    UnmergedCause::Conflict => SendBackCause::Conflict,
                    _ => SendBackCause::Check,
                };
                self.metrics.record_send_back(metric_cause);
                if outcome == UnmergedCause::Conflict {
                    self.metrics.record_conflict_sent_back();
                }
                Ok(UnmergedOutcome::SentBack { escalated_to: None })
            }
        } else {
            let cause_str = match outcome {
                UnmergedCause::AuditNoVerdict => "audit_no_verdict",
                _ => "hold",
            };
            let wrote = self
                .ctx
                .store
                .gate_attempt_unmerged(
                    current.id,
                    row.id,
                    &task_now.id,
                    AttemptEnd::Held,
                    None,
                    cause_str,
                    reason,
                    &task_now.data,
                )
                .await?;
            if !wrote {
                return Ok(UnmergedOutcome::Superseded {
                    reason: "the attempt was superseded before its books were written".into(),
                });
            }
            tracing::warn!(task = %task_now.id, reason = %gist(reason), "the gate held a task for the overseer");
            let title = format!("{} held by the gate for the overseer", task_now.id);
            super::attempt::record_gate_event(&self.ctx, Level::Warn, &task_now.id, title, gist(reason)).await;
            self.ctx.emit(RunEvent::Task { id: task_now.id.clone() });
            self.ctx.emit(RunEvent::Gate);
            self.delete_entry_branches(&task_now, &row).await;
            if outcome == UnmergedCause::AuditNoVerdict {
                self.metrics.record_send_back(SendBackCause::AuditNoVerdict);
            }
            self.metrics.record_failure_class(super::failure::class_of(outcome.cause_str()).as_str());
            self.metrics.record_hold();
            self.escalate("gate", format!("{} is paused: {reason}", task_now.id));
            Ok(UnmergedOutcome::Held { escalated: true })
        }
    }

    /// Supersedes a batch (invalidated, stale or cancelled) and deletes its step branches. Member
    /// attempts are untouched (they stay ready). Returns whether the batch was still active.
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
    pub(super) async fn batch_lost_main(&self, batch: &GateBatchRow, new_main: &str) -> Result<MoveKind, GateError> {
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
        super::attempt::record_gate_event(&self.ctx, Level::Note, subject, title, detail).await;
        self.ctx.emit(RunEvent::Gate);
        self.metrics.record_batch_failed();
        Ok(true)
    }

    async fn finish_batch_merged(
        &self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        commit: &str,
        current_main: &str,
        cas_win: bool,
        started: Option<Instant>,
    ) -> Result<BatchLandOutcome, GateError> {
        let verdict = batch.main_test.clone().filter(|m| m.commit == commit && current_main == commit);
        let Some(ready) = self.ctx.store.gate_batch_merged(batch.id, commit, batch.sample, verdict.as_ref()).await?
        else {
            let subject = entries.first().map_or("gate", |e| e.task_id.as_str());
            super::attempt::record_gate_event(
                &self.ctx,
                Level::Bad,
                subject,
                format!("The gate could not write the batch merge books for batch {}", batch.id),
                "the compare-and-swap moved main, but the conditional gate/task rows refused".into(),
            )
            .await;
            return Ok(BatchLandOutcome::Refused { reason: "the batch terminal store write was refused".into() });
        };
        if let Some(started) = started {
            let mut timings = batch.timings;
            timings.landing_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let _ = self.ctx.store.gate_batch_timings(batch.id, &timings).await;
        }
        self.metrics.record_batch_landed(entries.len());
        if cas_win {
            self.metrics.record_cas_win();
        }
        // Explicit separate tree binding (audit P0-08): per-entry verdicts stay bound to each
        // member's individually checked attempt commit/tree; only the batch integration checks
        // and project done-test bind to the combined tree. Recorded here and in gate_batch.binding.
        let binding_detail = format!(
            "batch {} landed {commit}: per-entry checks, task done-test and audit remain bound to each member's check tree (gate_batch_entry.attempt_tree_sha); batch integration checks and project done-test bind to the combined tree {}",
            batch.id,
            batch.tree_sha.as_deref().unwrap_or("")
        );
        super::attempt::record_gate_event(
            &self.ctx,
            Level::Note,
            &format!("batch-{}", batch.id),
            "gate.batch_separate_binding".to_owned(),
            binding_detail,
        )
        .await;
        for entry in entries {
            let Some(task) = self.ctx.store.task(&entry.task_id).await? else { continue };
            tracing::info!(task = %task.id, %commit, batch = batch.id, "the gate merged a task: main moved");
            let title = format!("{} merged", task.id);
            super::attempt::record_gate_event(&self.ctx, Level::Info, &task.id, title, task.title.clone()).await;
            self.ctx.emit(RunEvent::Task { id: task.id.clone() });
            self.metrics.record_attempt_merged();
            self.delete_branch(&task_branch(&task)).await;
            self.delete_entry_branches_by_id(&task.id, entry.gate_id).await;
        }
        for id in &ready {
            self.ctx.emit(RunEvent::Task { id: id.clone() });
        }
        self.ctx.emit(RunEvent::Gate);
        self.delete_batch_branches(batch.id).await;
        Ok(BatchLandOutcome::Merged { commit: commit.to_owned(), ready })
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
    ) -> Result<BatchLandOutcome, GateError> {
        let _guard = self.control.lock().await;
        let run_paused = self.ctx.store.run_by_id(self.ctx.run_id).await?.is_some_and(|r| r.paused);
        if run_paused {
            return Ok(BatchLandOutcome::Paused);
        }
        let Some(mut fresh) = self.ctx.store.gate_batch(batch.id).await? else {
            return Ok(BatchLandOutcome::Superseded { reason: "the batch no longer exists".into() });
        };
        if fresh.state == BatchState::Merged {
            return Ok(BatchLandOutcome::Superseded { reason: "the batch is already merged".into() });
        }
        if !matches!(fresh.state, BatchState::Ready | BatchState::Landing) {
            return Ok(BatchLandOutcome::Superseded {
                reason: format!("the batch is {} not ready to land", fresh.state),
            });
        }
        let entries = self.ctx.store.gate_batch_entries(fresh.id).await?;
        if entries.is_empty() {
            self.abort_batch(&fresh, "the batch has no entries").await?;
            return Ok(BatchLandOutcome::Superseded { reason: "the batch has no entries".into() });
        }
        let main = self.ctx.repos.rev(self.project(), MAIN).await?;
        if fresh.state == BatchState::Landing {
            let head = fresh.head_sha.clone().unwrap_or_default();
            if !head.is_empty() {
                let on_main = match main.as_deref() {
                    Some(m) if m == head => true,
                    Some(m) => self.ctx.repos.is_ancestor(self.project(), &head, m).await?,
                    None => false,
                };
                if on_main {
                    let m = main.clone().unwrap_or_default();
                    return self.finish_batch_merged(&fresh, &entries, &head, &m, false, None).await;
                }
            }
            if main.as_deref() == Some(fresh.base_sha.as_str()) {
                if !self.ctx.store.gate_batch_back_to_ready(fresh.id).await? {
                    return Ok(BatchLandOutcome::Superseded { reason: "the batch changed before landing".into() });
                }
                fresh.state = BatchState::Ready;
            } else {
                let new_main = main.clone().unwrap_or_default();
                let kind = self.batch_lost_main(&fresh, &new_main).await?;
                return Ok(BatchLandOutcome::Stale { new_main, kind });
            }
        }
        if batch_plan_fingerprint(&self.ctx.settings) != fresh.plan_fp {
            self.abort_batch(&fresh, "plan_changed: the batch check plan changed while it ran").await?;
            return Ok(BatchLandOutcome::Superseded { reason: "the batch check plan changed".into() });
        }
        for entry in &entries {
            let Some(attempt) = self.ctx.store.gate_attempt(entry.attempt_id).await? else {
                self.abort_batch(&fresh, "invalid_state: a member attempt no longer exists").await?;
                return Ok(BatchLandOutcome::Superseded { reason: "a member attempt no longer exists".into() });
            };
            let active = self.ctx.store.active_gate_attempt_for(entry.gate_id).await?;
            let Some(gate) = self.ctx.store.gate_row(entry.gate_id).await? else {
                self.abort_batch(&fresh, "invalid_state: a member gate entry no longer exists").await?;
                return Ok(BatchLandOutcome::Superseded { reason: "a member gate entry no longer exists".into() });
            };
            let Some(task) = self.ctx.store.task(&entry.task_id).await? else {
                self.abort_batch(&fresh, "invalid_state: a member task no longer exists").await?;
                return Ok(BatchLandOutcome::Superseded { reason: "a member task no longer exists".into() });
            };
            if active.as_ref().map(|a| a.id) != Some(attempt.id)
                || attempt.state != AttemptState::Ready
                || gate.state != GateState::Checking
                || task.state != TaskState::Gate
                || gate.task_id != entry.task_id
                || attempt.gate_id != entry.gate_id
                || attempt.task_id != entry.task_id
                || entry.base_sha != fresh.base_sha
                || attempt.task_head_sha.as_deref() != Some(entry.task_head_sha.as_str())
                || attempt.merged_sha.as_deref() != Some(entry.attempt_merged_sha.as_str())
                || attempt.tree_sha.as_deref() != Some(entry.attempt_tree_sha.as_str())
            {
                let reason = format!("a member of batch {} moved before landing", fresh.id);
                self.abort_batch(&fresh, &format!("invalid_state: {reason}")).await?;
                return Ok(BatchLandOutcome::Superseded { reason });
            }
            if plan_fingerprint(&self.ctx.settings, &task) != attempt.plan_fp {
                let reason = "the check plan changed while the batch ran".to_owned();
                self.abort_batch(&fresh, &format!("plan_changed: {reason}")).await?;
                return Ok(BatchLandOutcome::Superseded { reason });
            }
            let branch = task_branch(&task);
            let head_now = self.ctx.repos.rev(self.project(), &branch).await?;
            if head_now.as_deref() != Some(entry.task_head_sha.as_str()) {
                let reason = format!("the task branch {branch} moved while the batch ran");
                self.abort_batch(&fresh, &format!("task_branch_changed: {reason}")).await?;
                self.supersede(&attempt, "task_branch_changed", &reason, MoveDelta::NONE, 0).await?;
                return Ok(BatchLandOutcome::Superseded { reason });
            }
        }
        let (Some(head), Some(tree)) = (fresh.head_sha.clone(), fresh.tree_sha.clone()) else {
            self.abort_batch(&fresh, "invalid_candidate: the batch has no merged head or tree").await?;
            return Ok(BatchLandOutcome::Superseded { reason: "the batch has no merged candidate".into() });
        };
        let mut candidate_ok = full_sha(&head) && self.ctx.repos.has_commit(self.project(), &head).await?;
        if candidate_ok {
            candidate_ok = self.ctx.repos.rev(self.project(), &fresh.branch).await?.as_deref() == Some(head.as_str());
        }
        if candidate_ok {
            candidate_ok = self.ctx.repos.tree(self.project(), &head).await? == tree;
        }
        if candidate_ok {
            let mut cursor = head.clone();
            for (idx, entry) in entries.iter().enumerate().rev() {
                let Ok(parents) = self.ctx.repos.parents(self.project(), &cursor).await else {
                    candidate_ok = false;
                    break;
                };
                if parents.len() != 2 || parents.get(1).map(String::as_str) != Some(entry.task_head_sha.as_str()) {
                    candidate_ok = false;
                    break;
                }
                if idx == 0 {
                    if parents.first().map(String::as_str) != Some(fresh.base_sha.as_str()) {
                        candidate_ok = false;
                    }
                } else if let Some(first) = parents.first() {
                    cursor = first.clone();
                } else {
                    candidate_ok = false;
                    break;
                }
            }
        }
        if !candidate_ok {
            self.abort_batch(&fresh, "invalid_candidate: the batch merge chain no longer verifies").await?;
            return Ok(BatchLandOutcome::Superseded { reason: "the batch merge chain no longer verifies".into() });
        }
        let Some(main) = main else {
            return Ok(BatchLandOutcome::Refused { reason: "main has no commit".into() });
        };
        let head_on_main = if main == head {
            true
        } else if full_sha(&head) && self.ctx.repos.has_commit(self.project(), &head).await? {
            self.ctx.repos.is_ancestor(self.project(), &head, &main).await?
        } else {
            false
        };
        if main == fresh.base_sha {
            if fresh.state == BatchState::Ready && !self.ctx.store.gate_batch_landing(fresh.id).await? {
                return Ok(BatchLandOutcome::Superseded { reason: "the batch changed before landing".into() });
            }
            let started = Instant::now();
            match self.ctx.repos.move_main(self.project(), &head, &fresh.base_sha).await {
                Ok(true) => self.finish_batch_merged(&fresh, &entries, &head, &head, true, Some(started)).await,
                Ok(false) => {
                    let new_main = self.ctx.repos.rev(self.project(), MAIN).await?.unwrap_or_default();
                    let on_main = new_main == head
                        || (full_sha(&new_main)
                            && self.ctx.repos.has_commit(self.project(), &head).await?
                            && self.ctx.repos.is_ancestor(self.project(), &head, &new_main).await?);
                    if on_main {
                        self.finish_batch_merged(&fresh, &entries, &head, &new_main, false, None).await
                    } else {
                        let kind = self.batch_lost_main(&fresh, &new_main).await?;
                        Ok(BatchLandOutcome::Stale { new_main, kind })
                    }
                }
                Err(e) => {
                    if fresh.state == BatchState::Landing {
                        let _ = self.ctx.store.gate_batch_back_to_ready(fresh.id).await;
                    }
                    Err(e.into())
                }
            }
        } else if head_on_main {
            self.finish_batch_merged(&fresh, &entries, &head, &main, false, None).await
        } else {
            let kind = self.batch_lost_main(&fresh, &main).await?;
            Ok(BatchLandOutcome::Stale { new_main: main, kind })
        }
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
