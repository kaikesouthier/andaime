//! A batch, from its start to its end: it lands, or it is parted until the one that fails is found.

use super::room::ROOM_RETRY;
use super::{BatchDone, GateScheduler, RedBatch, attempts_of, baseline_backoff};
use crate::git::MAIN;
use crate::run::gate::batch::{BatchOutcome, run_batch};
use crate::run::gate::parts::{Before, Rest};
use crate::run::gate::{
    GateError, HOLD_AFTER, LandOutcome, MoveDelta, MoveKind, RETRY_AFTER, chance, failure, groups, guess, left_out,
};
use crate::run::prove::kept;
use crate::run::{RunEvent, repo};
use andaime_store::{
    AttemptState, BatchState, GateAttemptRow, GateBatchEntryRow, GateBatchRow, GateRow, TaskRow, now_ms,
};
use futures::FutureExt as _;
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use tokio::task::{Id as TaskId, JoinError};
use tokio::time::Instant;

impl GateScheduler {
    pub(super) async fn on_batch_join(&mut self, res: Result<(TaskId, BatchDone), JoinError>) {
        match res {
            Ok((task_id, done)) => {
                self.batch_ids.remove(&task_id);
                self.batch_runners.remove(&done.batch_id);
                if let Err(e) = self.handle_batch_done(done).await {
                    tracing::warn!(error = %e, "the gate could not apply a finished batch");
                }
            }
            Err(e) => {
                let mapped = self.batch_ids.remove(&e.id());
                if let Some(batch_id) = mapped {
                    self.batch_runners.remove(&batch_id);
                }
                if e.is_cancelled() {
                    return;
                }
                tracing::warn!(error = %e, "a gate batch task failed");
                if let Some(batch_id) = mapped {
                    let done = BatchDone {
                        batch_id,
                        outcome: BatchOutcome::Infra(GateError::Worker(format!("the gate batch task failed: {e}"))),
                    };
                    if let Err(e2) = self.handle_batch_done(done).await {
                        tracing::warn!(error = %e2, "the gate could not retire a failed batch task");
                    }
                }
            }
        }
    }

    /// Spawns one batch runner as its own task.
    pub(super) fn spawn_batch(&mut self, batch: GateBatchRow, entries: Vec<GateBatchEntryRow>) {
        let batch_id = batch.id;
        let before = self.parting.before(&attempts_of(&entries));
        let carried = before == Before::All;
        let ctx = self.gate.ctx.clone();
        let exec = std::sync::Arc::clone(&self.gate.exec);
        let metrics = std::sync::Arc::clone(&self.gate.metrics);
        let abort = self.batch_running.spawn(async move {
            // One that was checked on this very main by itself is here only for what works on main.
            let passed = kept::any(&ctx).await && groups::checked_before(&ctx, batch_id).await.unwrap_or_default();
            let before = if passed { Before::All } else { before };
            let outcome = AssertUnwindSafe(Box::pin(run_batch(&ctx, &exec, &metrics, batch, entries, before)))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| BatchOutcome::Infra(GateError::Worker("the gate batch task panicked".into())));
            BatchDone { batch_id, outcome }
        });
        self.batch_ids.insert(abort.id(), batch_id);
        self.batch_runners.insert(batch_id, carried);
        self.gate.ctx.emit(RunEvent::Gate);
    }

    /// The attempts in one of `batches`. Each row says it of itself, together with who left it: read
    /// apart, one that leaves in between would be in neither.
    pub(super) fn members_of(batches: &[GateBatchRow]) -> HashSet<i64> {
        batches.iter().flat_map(|batch| &batch.binding.members).map(|member| member.attempt_id).collect()
    }

    /// Goes on with the run's active batches that nobody runs, and lands those that passed.
    pub(super) async fn resume_batches(&mut self) -> Result<(), GateError> {
        for batch in self.gate.ctx.store.active_gate_batches(self.gate.ctx.run_id).await? {
            if self.paused_now().await {
                return Ok(());
            }
            self.resume_batch(batch).await?;
        }
        Ok(())
    }

    /// Ends a batch before it has a result, and what of it still runs on its worker: nobody waits for
    /// that any more, and a long check would keep the worker's processors for its whole time.
    /// Returns whether the batch was still active and ended.
    async fn give_up_batch(&self, batch: &GateBatchRow, why: &str) -> Result<bool, GateError> {
        let worker = batch.worker_id.clone().unwrap_or_default();
        let prefix = format!("{}.", repo::batch_exec_prefix(batch.id));
        if let Err(e) = self.gate.exec.abandon_prefix(&worker, &prefix, why).await {
            tracing::warn!(batch = batch.id, error = %e, "could not stop what still runs of a batch");
        }
        self.gate.committer.abort_batch(batch, why).await
    }

    /// Applies a bounded non-task fault of a batch to each of its active members: the member
    /// attempt's failure streak grows, and at [`HOLD_AFTER`] the attempt ends with the real
    /// cause and its entry is held. Below the bound the ready attempt stays ready for the next
    /// batch. Unbounded causes leave the members as they are.
    async fn count_batch_fault(
        &self,
        entries: &[GateBatchEntryRow],
        cause: &str,
        reason: &str,
    ) -> Result<(), GateError> {
        if !failure::bounds_retries(cause) {
            return Ok(());
        }
        for entry in entries {
            let member = (entry.attempt_id, entry.gate_id, entry.task_id.as_str());
            let Some((attempt, gate_entry, task)) = self.member_rows(member).await? else {
                continue;
            };
            let Some(row) = self.gate.ctx.store.attempt_failures_add(attempt.id, 1).await? else {
                continue;
            };
            if row.failures < HOLD_AFTER {
                continue;
            }
            let Some(row) = self.gate.committer.supersede(&attempt, cause, reason, MoveDelta::NONE, 0).await? else {
                continue;
            };
            self.gate.hold_if_bounded(&gate_entry, &task, cause, Some(&row), reason).await?;
        }
        Ok(())
    }

    /// Goes on with one active batch, if nothing runs for it: constructing/checking batches re-drive
    /// the same row, dir, step, branch and exec ids (journal-answered); ready/landing batches go to
    /// the committer (which finalizes, retries or supersedes them).
    async fn resume_batch(&mut self, batch: GateBatchRow) -> Result<(), GateError> {
        if self.batch_runners.contains_key(&batch.id) {
            return Ok(());
        }
        self.see_who_left(&batch).await?;
        match batch.state {
            BatchState::Constructing | BatchState::Checking => {
                let worker = batch.worker_id.clone().unwrap_or_default();
                if repo::batch_plan_fingerprint(&self.gate.ctx.settings) != batch.plan_fp {
                    self.give_up_batch(&batch, "plan_changed: the batch check plan changed while it ran").await?;
                    return Ok(());
                }
                if worker.is_empty() || !self.gate.keeps(&worker) {
                    let why = format!("the gate worker {worker} cannot host the gate now");
                    let entries = self.gate.ctx.store.gate_batch_entries(batch.id).await?;
                    if self.give_up_batch(&batch, &format!("worker_gone: {why}")).await? {
                        self.count_batch_fault(&entries, "worker_gone", &why).await?;
                        self.batch_retry_after = Some(Instant::now() + RETRY_AFTER);
                    }
                    return Ok(());
                }
                let entries = self.gate.ctx.store.gate_batch_entries(batch.id).await?;
                if entries.is_empty() {
                    self.gate.committer.abort_batch(&batch, "the batch has no entries").await?;
                    return Ok(());
                }
                self.spawn_batch(batch, entries);
            }
            BatchState::Ready | BatchState::Landing => {
                let entries = self.gate.ctx.store.gate_batch_entries(batch.id).await?;
                self.land_batch(&batch, &entries).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Lands a batch that passed. Not while one is carried, for that has lost main before and takes no
    /// more than the short checks: this one is asked again when it ended.
    async fn land_batch(&mut self, batch: &GateBatchRow, entries: &[GateBatchEntryRow]) -> Result<(), GateError> {
        if batch.state == BatchState::Ready && self.batch_runners.values().any(|carried| *carried) {
            return Ok(());
        }
        let out = self.gate.committer.land_batch(batch, entries).await?;
        self.apply_batch_land(batch, entries, out).await
    }

    async fn apply_batch_land(
        &mut self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        out: LandOutcome,
    ) -> Result<(), GateError> {
        match out {
            LandOutcome::Merged { .. } => {
                self.foreign_moves = 0;
                self.batch_avoids = None;
                self.parting.landed(&attempts_of(entries));
            }
            LandOutcome::Paused | LandOutcome::Superseded { .. } => {}
            LandOutcome::Refused { reason } => {
                tracing::warn!(batch = batch.id, %reason, "the gate batch landing was refused; it will be retried");
            }
            LandOutcome::Stale { new_main, kind } => {
                // It passed, and only then lost main.
                if kind == MoveKind::Sibling {
                    self.parting.lost_main(&attempts_of(entries));
                }
                self.batch_moved(kind, &new_main).await;
            }
        }
        Ok(())
    }

    /// Whether what is carried, and a part of a group that failed, may land without all of the long checks. Not
    /// on a `main` that somebody else moved, for nobody checked that. And not when the gate has no other work:
    /// that is checked in full on what comes of main, and without it nobody would do that.
    pub(super) async fn may_carry(&self, main: &str, active: &[GateAttemptRow]) -> Result<bool, GateError> {
        if self.gate.committer.classify_main(main).await? == MoveKind::External {
            return Ok(false);
        }
        let carried = active.iter().filter(|a| self.parting.trusts(a.id));
        let carried: HashSet<i64> = carried.map(|a| a.gate_id).collect();
        let open = self.gate.ctx.store.gate_open_entries(self.gate.ctx.run_id).await?;
        Ok(open.iter().any(|entry| !carried.contains(&entry.id)))
    }

    /// Something moved main under a batch. One of the run's own landings is no more than a second
    /// try for its members; anything else that keeps doing it keeps every batch from landing.
    async fn batch_moved(&mut self, kind: MoveKind, new_main: &str) {
        if kind == MoveKind::Sibling {
            return;
        }
        self.foreign_moves = self.foreign_moves.saturating_add(1);
        if self.foreign_moves.is_multiple_of(crate::run::gate::HOLD_AFTER) {
            let why = format!(
                "Main moved {} times while finished tasks were checked together, the last time to {}: something besides \
                 the gate moves main, and nothing can land as long as it goes on.",
                self.foreign_moves,
                repo::short_commit(new_main)
            );
            self.gate.event(andaime_store::Level::Warn, "gate", "main keeps moving".into(), why.clone()).await;
            self.gate.escalate("gate", why);
        }
    }

    /// Applies a finished batch runner's outcome: lands a ready batch, and otherwise ends it and
    /// decides what becomes of its members, which stay ready unless one is at fault.
    async fn handle_batch_done(&mut self, done: BatchDone) -> Result<(), GateError> {
        let batch_id = done.batch_id;
        let Some(batch) = self.gate.ctx.store.gate_batch(batch_id).await? else { return Ok(()) };
        if !batch.state.is_active() {
            return Ok(());
        }
        self.see_who_left(&batch).await?;
        let entries = self.gate.ctx.store.gate_batch_entries(batch_id).await?;
        match done.outcome {
            BatchOutcome::Ready { .. } => {
                let fresh = self.gate.ctx.store.gate_batch(batch_id).await?.unwrap_or(batch);
                if matches!(fresh.state, BatchState::Ready | BatchState::Landing) {
                    self.land_batch(&fresh, &entries).await?;
                }
            }
            BatchOutcome::Conflict { files } => self.batch_conflict(&batch, &entries, &files).await?,
            BatchOutcome::Failed { step, reason, cause } => {
                self.batch_failed(&batch, &entries, step, (&reason, cause), None).await?;
            }
            BatchOutcome::Parted { reason, rest } => {
                self.batch_failed(&batch, &entries, None, (&reason, "check"), Some(rest)).await?;
            }
            BatchOutcome::Stale { new_main } => {
                let kind = self.gate.committer.batch_lost_main(&batch, &new_main).await?;
                self.batch_moved(kind, &new_main).await;
            }
            BatchOutcome::WorkerGone(why) => {
                if self.give_up_batch(&batch, &format!("worker_gone: {why}")).await? {
                    self.count_batch_fault(&entries, "worker_gone", &why).await?;
                }
                self.batch_retry_after = Some(Instant::now() + RETRY_AFTER);
            }
            BatchOutcome::Infra(e) => {
                let why = e.to_string();
                tracing::warn!(batch = batch_id, error = %why, "the gate batch could not run");
                if self.give_up_batch(&batch, &format!("infra: {why}")).await? {
                    self.count_batch_fault(&entries, "infra", &why).await?;
                }
                self.batch_avoids.clone_from(&batch.worker_id);
                self.batch_retry_after = Some(Instant::now() + RETRY_AFTER);
            }
            BatchOutcome::Paused | BatchOutcome::Stopped => {}
        }
        Ok(())
    }

    /// Decides what becomes of those that left `batch`, once for each. One that conflicts with main goes
    /// back to its agent. One that conflicts with members before it waits until these landed.
    pub(super) async fn see_who_left(&mut self, batch: &GateBatchRow) -> Result<(), GateError> {
        for left in &batch.binding.left_out {
            let id = (batch.id, left.attempt_id);
            if self.left_out.contains(&id) {
                continue;
            }
            if left.with_main {
                self.conflicts_with_main(batch, (left.attempt_id, left.gate_id, &left.task_id), &left.files).await?;
            } else {
                self.clashed.insert(left.attempt_id, batch.base_sha.clone());
                if !left.files.is_empty() {
                    self.parting.clashed(left.attempt_id);
                    crate::run::gate::crowded::note(&self.gate.ctx, &left.task_id, &left.files, now_ms()).await;
                }
            }
            self.left_out.insert(id);
        }
        Ok(())
    }

    async fn conflicts_with_main(
        &mut self,
        batch: &GateBatchRow,
        member: (i64, i64, &str),
        files: &[String],
    ) -> Result<(), GateError> {
        let Some((attempt, entry, task)) = self.member_rows(member).await? else { return Ok(()) };
        let onto = (MAIN, batch.base_sha.as_str());
        let out = self.gate.committer.conflict((&attempt, &entry, &task), onto, files).await?;
        self.apply_unmerged(&entry, &task, &attempt, out).await
    }

    /// The only member of a batch conflicts with main.
    async fn batch_conflict(
        &mut self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        files: &[String],
    ) -> Result<(), GateError> {
        let Some(only) = entries.first() else {
            self.gate.committer.abort_batch(batch, "the batch has no entries").await?;
            return Ok(());
        };
        let reason = left_out::why(&left_out::leaves(&self.gate.ctx, only, &[], files.to_vec()).await?);
        self.gate.committer.abort_batch(batch, &format!("conflict: {reason}")).await?;
        self.conflicts_with_main(batch, (only.attempt_id, only.gate_id, &only.task_id), files).await
    }

    /// Ends a batch that did not pass, or could not go on, and decides what becomes of its members. `rest`: what
    /// their parts have to run, where that is known.
    async fn batch_failed(
        &mut self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        step: Option<usize>,
        (reason, cause): (&str, &'static str),
        rest: Option<Rest>,
    ) -> Result<(), GateError> {
        let committer = std::sync::Arc::clone(&self.gate.committer);
        if matches!(cause, "check" | "done_test" | kept::BROKE) {
            let [only] = entries else {
                let parts = self.part(entries, reason).await?;
                let next = "each part of them is checked by itself until the one at fault is found";
                committer.fail_batch(batch, entries, reason, cause, next).await?;
                // What works on main is tried last: whatever broke that has passed all of the checks.
                let checked = if cause == kept::BROKE { Before::Checks } else { Before::Nothing };
                self.parting.part(parts, &rest.map_or(checked, Before::But));
                return Ok(());
            };
            committer.fail_batch(batch, entries, reason, cause, "it goes back to its agent").await?;
            self.parting.at_fault(only.attempt_id);
            let member = (only.attempt_id, only.gate_id, only.task_id.as_str());
            let Some((attempt, entry, task)) = self.member_rows(member).await? else { return Ok(()) };
            let next = "merge main into your branch, fix what fails, and finish again.";
            let mut reason = if cause == kept::BROKE {
                reason.to_owned() // it says what to do
            } else if groups::left(&attempt) {
                format!("{reason}\n\nThis check ran for the first time on your work, merged with main: {next}")
            } else {
                let passed_on = repo::short_commit(attempt.base_sha.as_deref().unwrap_or_default());
                format!(
                    "{reason}\n\nYour branch passed on main as it was at {passed_on}. What landed since then does not \
                     fit with it: {next}"
                )
            };
            reason.push_str(&crate::run::gate::rounds::remarks(&attempt.checks));
            let out = committer
                .unmerged(&attempt, &entry, &task, crate::run::gate::unmerged_cause(cause), &reason, None)
                .await?;
            return self.apply_unmerged(&entry, &task, &attempt, out).await;
        }
        let ended = committer.abort_batch(batch, &format!("{cause}: {reason}")).await?;
        let bounded = failure::bounds_retries(cause);
        if bounded {
            if ended {
                self.count_batch_fault(entries, cause, reason).await?;
            }
            self.batch_retry_after = Some(Instant::now() + RETRY_AFTER);
        }
        let member = step.and_then(|i| entries.get(i));
        match (cause, member) {
            ("task_branch_changed", Some(member)) => {
                let member = (member.attempt_id, member.gate_id, member.task_id.as_str());
                if let Some((attempt, ..)) = self.member_rows(member).await? {
                    committer.supersede(&attempt, cause, reason, MoveDelta::NONE, 0).await?;
                }
            }
            // The members before it brought its work along: once they landed, main has it.
            ("no_op_member", Some(member)) => {
                self.clashed.insert(member.attempt_id, batch.base_sha.clone());
            }
            ("worker_lost_checkout" | "worker_fault", _) => {
                if let Some(worker) = batch.worker_id.clone().filter(|w| !w.is_empty()) {
                    let rest = self.resting.fault(&worker, Instant::now());
                    tracing::warn!(%worker, minutes = rest.as_secs() / 60, cause, "a worker rests from the gate's work");
                }
            }
            ("red_main", _) => {
                let subject = entries.first().map_or("gate", |e| e.task_id.as_str());
                self.note_red_main(subject, reason).await;
                let main = &batch.base_sha;
                let mut red = self.red_batch.take().filter(|red| red.main == *main).unwrap_or_else(|| RedBatch {
                    main: main.clone(),
                    tries: 0,
                    tried: HashSet::new(),
                    until: None,
                });
                red.tried.extend(entries.iter().map(|e| e.attempt_id));
                // Batches side by side that find the same out are one try.
                if red.until.is_none_or(|at| at <= Instant::now()) {
                    red.tries = red.tries.saturating_add(1);
                    red.until = Some(Instant::now() + baseline_backoff(red.tries));
                }
                let tries = red.tries;
                self.red_batch = Some(red);
                self.gate.tell_main_still_red(subject, "batch", main, tries, reason).await;
            }
            // The next look finds out what moved. Should it find nothing, this keeps the gate from
            // trying the same thing without a pause.
            _ => {
                if !bounded {
                    self.batch_retry_after = Some(Instant::now() + ROOM_RETRY);
                }
            }
        }
        Ok(())
    }

    /// How a batch that failed is parted: from the one that was to repair it or that its output names, or in halves.
    async fn part(&self, entries: &[GateBatchEntryRow], reason: &str) -> Result<[Vec<i64>; 2], GateError> {
        let mut changed = Vec::new();
        for e in entries {
            let task = self.gate.ctx.store.task(&e.task_id).await?;
            changed.push(task.map_or_else(Vec::new, |t| {
                if t.data.actual_files.is_empty() { t.data.files } else { t.data.actual_files }
            }));
        }
        let ids = attempts_of(entries);
        let tasks: Vec<&str> = entries.iter().map(|e| e.task_id.as_str()).collect();
        // Who was to repair what fails, and did not, needs no guess.
        let repairs = chance::repairs(&self.gate.ctx, &tasks, reason).await;
        let named = repairs.or_else(|| guess::at_fault(reason, &changed)).and_then(|i| ids.get(i).copied());
        if let Some(one) = named {
            tracing::info!(attempt = one, "the output of the failed group names one of its members");
            // The others first: most likely they land.
            return Ok([ids.into_iter().filter(|id| *id != one).collect(), vec![one]]);
        }
        let (first, second) = ids.split_at(ids.len().div_ceil(2));
        Ok([first.to_vec(), second.to_vec()])
    }

    /// Tells the overseer, once for each main and check, that main fails a check by itself. The
    /// part of `reason` after "): " may differ from run to run.
    pub(super) async fn note_red_main(&self, subject: &str, reason: &str) {
        let key = format!("baseline:{}", reason.split("): ").next().unwrap_or(reason));
        if self.gate.note_fault(&key) {
            let title = "gate.baseline_red_main".to_owned();
            self.gate.event(andaime_store::Level::Warn, subject, title, reason.to_owned()).await;
            self.gate.escalate("gate", format!("{subject}: {reason}"));
        }
    }

    /// A batch member's attempt, gate entry and task, while the attempt is active.
    async fn member_rows(
        &self,
        (attempt, gate, task): (i64, i64, &str),
    ) -> Result<Option<(GateAttemptRow, GateRow, TaskRow)>, GateError> {
        let store = &self.gate.ctx.store;
        let Some(attempt) = store.gate_attempt(attempt).await?.filter(|a| a.state.is_active()) else {
            return Ok(None);
        };
        let (Some(entry), Some(task)) = (store.gate_row(gate).await?, store.task(task).await?) else {
            return Ok(None);
        };
        Ok(Some((attempt, entry, task)))
    }

    /// Whether `attempt` became ready after the landing lane looked in this pass. It ends its task
    /// right after that, which begins the next pass.
    pub(super) fn unseen(&self, attempt: &GateAttemptRow) -> bool {
        attempt.state == AttemptState::Ready && self.lane_saw.as_ref().is_some_and(|saw| !saw.contains(&attempt.id))
    }
}
