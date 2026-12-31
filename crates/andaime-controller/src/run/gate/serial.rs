//! The gate one entry at a time: the next in line is worked to its end before another begins.

mod outcome;
mod room;

use super::end::End;
use super::{Gate, GateError, Precheck, choose_next, run_attempt};
use crate::run::{RunEvent, repo};
use andaime_store::{AttemptState, GateAttemptRow, GateRow, GateState, TaskRow};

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

/// What a part of the step gives the next one, or how the step ends there.
type Stepped<T = ()> = Result<T, End<Step>>;

/// The entry whose turn it is.
struct Turn {
    entry: GateRow,
    task: TaskRow,
    /// The task's branch.
    branch: String,
    /// The open tasks of the run, as they were when its turn began.
    tasks: Vec<TaskRow>,
}

fn wait(why: impl Into<String>) -> End<Step> {
    End::With(Step::Wait(why.into()))
}

impl Gate {
    /// Works the next entry to its end, if it can (the serial one-entry driver; fresh entries use
    /// attempt number 0 and the same exec ids and branch shape as before).
    ///
    /// # Errors
    /// The store or the repository failed before the entry could be worked on.
    pub async fn step(&mut self) -> Result<Step, GateError> {
        self.work_next().await.or_else(End::outcome)
    }

    async fn work_next(&mut self) -> Stepped<Step> {
        self.not_paused().await?;
        let Some(turn) = self.next_turn().await? else { return Ok(Step::Idle) };
        self.needs_an_attempt(&turn).await?;
        loop {
            self.not_paused().await?;
            let attempt = self.attempt_for(&turn).await?;
            if matches!(attempt.state, AttemptState::Ready | AttemptState::Landing) {
                self.lands(&turn, &attempt).await?;
            } else {
                let (row, entry, task) = (attempt.clone(), turn.entry.clone(), turn.task.clone());
                let run = run_attempt(&self.ctx, &self.exec, &self.metrics, &self.committer, row, entry, task);
                let outcome = Box::pin(run).await;
                self.apply(&turn, &attempt, outcome).await?;
            }
        }
    }

    async fn not_paused(&self) -> Stepped {
        if self.run_paused().await? { Err(End::With(Step::Paused)) } else { Ok(()) }
    }

    /// The next in line with its task. An entry whose task is gone is sent back, and that is all of its turn.
    async fn next_turn(&self) -> Stepped<Option<Turn>> {
        let store = &self.ctx.store;
        let open = store.gate_open_entries(self.ctx.run_id).await?;
        let tasks = store.open_tasks(self.ctx.run_id).await?;
        let Some(entry) = choose_next(open, &tasks, self.ctx.settings.lease_policy) else { return Ok(None) };
        let Some(task) = store.task(&entry.task_id).await? else {
            store.gate_update(entry.id, GateState::SentBack, &[], "the task no longer exists", None).await?;
            self.ctx.emit(RunEvent::Gate);
            return Err(End::With(Step::Done));
        };
        let branch = repo::task_branch(&task);
        Ok(Some(Turn { entry, task, branch, tasks }))
    }

    /// Ends an entry that has no attempt yet and is not worth one.
    async fn needs_an_attempt(&self, turn: &Turn) -> Stepped {
        let Turn { entry, task, .. } = turn;
        if self.ctx.store.active_gate_attempt_for(entry.id).await?.is_some() {
            return Ok(());
        }
        // Stopped after main moved but before the books were written (legacy store): books only.
        if self.recover_legacy_post_cas(entry, task).await? {
            return Err(End::With(Step::Done));
        }
        self.has_work(turn).await?;
        if self.refuse_bad_done_test(entry, task).await? { Err(End::With(Step::Done)) } else { Ok(()) }
    }

    /// Whether its branch may have something to merge.
    async fn has_work(&self, Turn { entry, task, branch, .. }: &Turn) -> Stepped {
        match self.precheck_waiting_branch(entry, task, branch).await? {
            Precheck::Ended(step) => Err(End::With(step)),
            Precheck::Open(_) => Ok(()),
        }
    }

    /// The attempt that the entry has, or a new one when that says nothing any more.
    async fn attempt_for(&mut self, turn: &Turn) -> Stepped<GateAttemptRow> {
        if let Some(attempt) = self.ctx.store.active_gate_attempt_for(turn.entry.id).await? {
            let Some((cause, reason)) = self.outdated(turn, &attempt).await? else { return Ok(attempt) };
            let row = self.give_up(&attempt, cause, &reason).await?;
            if self.hold_if_bounded(&turn.entry, &turn.task, cause, row.as_ref(), &reason).await? {
                return Err(End::With(Step::Done));
            }
        }
        self.new_attempt(turn).await
    }

    /// Why what `attempt` found out does not count any more, if something it was made for changed.
    async fn outdated(
        &self,
        turn: &Turn,
        attempt: &GateAttemptRow,
    ) -> Result<Option<(&'static str, String)>, GateError> {
        let branch = &turn.branch;
        let worker = attempt.worker_id.as_deref().unwrap_or_default();
        let branch_head = self.ctx.repos.rev(self.project(), branch).await?;
        Ok(if attempt.plan_fp != repo::plan_fingerprint(&self.ctx.settings, &turn.task) {
            Some(("plan_changed", "the check plan changed while the attempt ran".to_owned()))
        } else if !self.keeps(worker) {
            Some(("worker_gone", format!("the gate worker {worker} cannot host the gate now")))
        } else if self.env_tag(worker) != attempt.env_tag && !self.exec.away(worker) {
            Some(("env_changed", "the gate worker's environment changed while the attempt ran".to_owned()))
        } else if attempt.task_head_sha.as_deref().is_some_and(|head| branch_head.as_deref() != Some(head)) {
            Some(("task_branch_changed", format!("the task branch {branch} moved while the attempt ran")))
        } else {
            None
        })
    }

    async fn new_attempt(&mut self, turn: &Turn) -> Stepped<GateAttemptRow> {
        self.has_work(turn).await?;
        if let Some(why) = self.audit_away().await {
            return Err(wait(why));
        }
        // `last_worker` is settle-only: a new attempt takes the first eligible worker that
        // fits (the same order the scheduler's serial selection makes).
        let worker = self.worker_with_room(turn).await?;
        if let Some(attempt) = self.claim(&turn.entry, &turn.task, &worker, 0).await? {
            return Ok(attempt);
        }
        let entry = self.ctx.store.gate_row(turn.entry.id).await?;
        if entry.is_some_and(|entry| matches!(entry.state, GateState::Queued | GateState::Checking)) {
            return Err(wait("the gate entry could not be claimed"));
        }
        Err(End::With(Step::Done))
    }
}
