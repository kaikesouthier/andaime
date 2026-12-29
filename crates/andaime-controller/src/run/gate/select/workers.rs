//! Which worker has room for one more check, and which one takes a group of tests.

use super::SkipReason;
use crate::run::lease::Occupancy;
use andaime_store::lease::LeasePolicy;
use andaime_store::{AgentRow, AgentState, TaskRow, TaskState};
use std::collections::HashSet;

/// A worker as gate admission sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerView {
    pub id: String,
    /// Slots, else CPUs, else 1; `u32::MAX` when the exec reports none (legacy tests).
    pub capacity: u32,
    /// max(reported running, store open execs).
    pub busy: u32,
    /// What it has to run, in percent of what its processors can ([`super::GateWorker::pressure`]).
    pub pressure: u32,
    /// The attempts of this project that run on this worker, with what its groups take
    /// ([`WorkerView::seat_group`]).
    pub attempts: u32,
    /// The groups it checks.
    pub groups: u32,
    /// The most attempts of this project it may run at once (`gate_per_worker`).
    pub max_attempts: u32,
    pub cleanup: bool,
}

impl WorkerView {
    /// Whether it takes no attempt beside those it runs.
    #[must_use]
    pub fn full(&self) -> bool {
        self.attempts >= self.max_attempts.max(1)
    }

    /// How many more calls it can take.
    pub(super) fn free(&self) -> u32 {
        self.capacity.saturating_sub(self.busy)
    }

    /// What a group takes of the attempts a worker may run: half of them. Its checks are the long ones,
    /// and they take all processors there are.
    fn group_seats(&self) -> u32 {
        self.max_attempts.max(1).div_ceil(2)
    }

    /// Counts a group that is checked here.
    pub fn seat_group(&mut self) {
        self.attempts = self.attempts.saturating_add(self.group_seats());
        self.groups = self.groups.saturating_add(1);
    }

    /// Whether another group may be checked here, once there is room: a second one only where both fit.
    /// Seen live: two on one worker, and it had 2 of its 28 GB left.
    #[must_use]
    pub fn takes_group(&self) -> bool {
        self.groups == 0 || self.attempts.saturating_add(self.group_seats()) <= self.max_attempts
    }

    /// Whether another group could be checked here if no attempt were.
    #[must_use]
    pub fn could_take_group(&self) -> bool {
        self.groups == 0 || self.groups.saturating_add(1).saturating_mul(self.group_seats()) <= self.max_attempts
    }

    /// The order workers are tried in: those with the fewest attempts, then those whose processors have the
    /// least to do, then those with the fewest calls. Most calls wait for something else, so they come last.
    #[must_use]
    pub fn load(&self) -> (u32, u32, u128, &str) {
        let calls = u128::from(self.busy) * 1_000_000 / u128::from(self.capacity.max(1));
        (self.attempts, self.pressure / 50, calls, &self.id)
    }
}

/// Nothing new is checked on a worker with more to run than this, in percent of what its processors can.
/// Seen live: ten long checks shared six workers, each took 20 minutes instead of 7, tests in them ran out of
/// their time, and those checks ran twice.
const BUSY: u32 = 150;
/// A check shows in that number only after this time. Until then the next one goes to another worker, but for
/// one that has less to run than half of what it can.
const SHOWS_MS: i64 = 90_000;
const HALF: u32 = 50;

/// Takes out of `workers` those that have enough to do ([`BUSY`]). `running`: the worker and the age of each
/// attempt of this run that runs, in milliseconds. Returns whether there are any. Where all have, the run has one
/// check at a time: what keeps them busy may be somebody else's. Of what is given out at once, a worker with
/// [`HALF`] to do takes one.
pub fn leave_busy(workers: &mut Vec<WorkerView>, running: &[(&str, i64)]) -> bool {
    let new = |w: &WorkerView| running.iter().any(|(id, age)| *id == w.id && *age < SHOWS_MS);
    let busy = |w: &WorkerView| w.pressure > BUSY || (w.pressure >= HALF && new(w));
    for w in workers.iter_mut().filter(|w| w.pressure >= HALF) {
        w.max_attempts = w.max_attempts.min(w.attempts.saturating_add(1));
    }
    if !workers.iter().any(busy) || (workers.iter().all(busy) && running.is_empty()) {
        return false;
    }
    workers.retain(|w| !busy(w));
    true
}

/// The worker for the checks of a group: one with room for `needed` calls, and the one with the fewest
/// groups; `avoid` only when no other has room.
#[must_use]
pub fn group_host<'a>(workers: &'a [WorkerView], needed: u32, avoid: Option<&str>) -> Option<&'a WorkerView> {
    workers
        .iter()
        .filter(|w| !w.full() && w.takes_group() && w.free() >= needed)
        .min_by_key(|w| (Some(w.id.as_str()) == avoid, w.groups, w.load()))
}

pub(super) fn worker_skip_reason(workers: &[WorkerView]) -> SkipReason {
    if !workers.is_empty() && workers.iter().all(|w| w.attempts > 0 && w.full()) {
        return SkipReason::WorkersFull;
    }
    SkipReason::NoWorker
}

/// Why none of `candidates` has room for an attempt that makes `width` calls at once, where `needed` have to be free.
pub(super) fn no_room_reason(candidates: &[&WorkerView], width: u32, needed: u32) -> SkipReason {
    let reason = candidates.iter().find_map(|w| {
        if w.free() < width {
            Some(SkipReason::WorkerCapacity)
        } else if w.free() < needed {
            Some(SkipReason::WorkerHeadroom)
        } else {
            None
        }
    });
    reason.unwrap_or(SkipReason::WorkerHeadroom)
}

/// The call width one attempt reserves on its worker: 2 when a project done-test is configured
/// and differs (trimmed) from the task's own done-test (audit and project done-test overlap),
/// else 1.
#[must_use]
pub fn call_width_for(project_done_test: Option<&str>, task: &TaskRow) -> u32 {
    let Some(project) = project_done_test.map(str::trim).filter(|t| !t.is_empty()) else { return 1 };
    if task.data.done_test.trim() == project { 1 } else { 2 }
}

/// Whether a run has runnable task work waiting on an agent slot (reserve one worker slot for
/// it). A `Ready`/`SentBack` task is runnable only when no live session works on it, its owner
/// is not paused or stopped, no active holder hard-conflicts its lease, and an idle agent that
/// could take it sits on an online worker. A ready task lease-blocked by a gate entry therefore
/// reserves nothing, so a one-slot worker cannot deadlock between the gate and dispatch.
#[must_use]
pub fn reserve_for(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    working: &HashSet<String>,
    online: &HashSet<String>,
    policy: LeasePolicy,
) -> u32 {
    let occ = Occupancy::of(tasks, agents, working, policy);
    let paused: HashSet<&str> = agents
        .iter()
        .filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped))
        .map(|a| a.id.as_str())
        .collect();
    let idle: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| a.state == AgentState::Idle && a.task_id.is_none())
        .filter(|a| a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
        .collect();
    let runnable = tasks.iter().any(|t| {
        matches!(t.state, TaskState::Ready | TaskState::SentBack)
            && !working.contains(&t.id)
            && !t.owner.as_deref().is_some_and(|owner| paused.contains(owner))
            && occ.conflict(t).is_none()
            && idle.iter().any(|a| match (t.state, t.owner.as_deref()) {
                (TaskState::SentBack, Some(owner)) => a.id == owner,
                _ => a.cluster == t.cluster,
            })
    });
    u32::from(runnable)
}

#[cfg(test)]
#[path = "workers_tests.rs"]
mod tests;
