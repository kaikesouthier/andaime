//! The one occupancy oracle: which tasks hold or occupy their lease now and who blocks whom.
//! Dispatch, the feeder, gate ordering, the pool balancer, supervisor resume, the digest and the
//! planner packet all build the same [`Occupancy`] from the same inputs.

use super::control::quote;
use andaime_store::lease::{Lease, LeasePolicy, hard_conflict, merge_risk};
use andaime_store::{AgentRow, AgentState, TaskRow, TaskState};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// How many blockers / merge risks and scopes one task's blocker note lists.
const NOTE_LISTED: usize = 4;
/// How many characters one quoted scope in a blocker note may take.
const NOTE_SCOPE_CHARS: usize = 80;

/// The occupancy snapshot of one scheduling decision.
#[allow(dead_code, reason = "the cached paused/working sets are read by holds/occupies in tests and later slices")]
pub(crate) struct Occupancy<'a> {
    paused: HashSet<String>,
    working: &'a HashSet<String>,
    policy: LeasePolicy,
    leases: HashMap<&'a str, Lease>,
    /// Tasks whose claims are active now, in task order; `hold` appends picks of one pass.
    held: Vec<(&'a TaskRow, Lease)>,
}

/// How a task occupies its lease right now, for consumers that must tell running work from a
/// mere reservation (gate admission yields reservations instead of deadlocking them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "public oracle read by gate admission and tests")]
pub(crate) enum HoldKind {
    /// Actively executing work: a live session still works on the task, or it is Running with
    /// an owner that is not paused/stopped. Its hard claims block other work and gate admission.
    Executing,
    /// A reservation only: in the gate or sent back without a live session. It still holds
    /// against dispatch while its work waits, but gate admission lets queued gate work go first.
    Reserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "included in BlockerRef diagnostics")]
pub(crate) enum ConflictKind {
    Hard,
    MergeRisk,
}

#[derive(Clone, Debug)]
#[allow(dead_code, reason = "kept for gate/attempt selection and diagnostics")]
pub(crate) struct BlockerRef<'a> {
    pub holder: &'a TaskRow,
    pub kind: ConflictKind,
    /// `blocking_entries` (Hard) or overlapping write raws (MergeRisk); empty means any file.
    pub scopes: Vec<String>,
}

impl<'a> Occupancy<'a> {
    /// Builds the snapshot from the run's tasks and agents: paused/stopped agents hold nothing,
    /// and a task a live session still works on occupies its lease.
    pub(crate) fn of(
        tasks: &'a [TaskRow],
        agents: &[AgentRow],
        working: &'a HashSet<String>,
        policy: LeasePolicy,
    ) -> Self {
        let paused: HashSet<String> = agents
            .iter()
            .filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped))
            .map(|a| a.id.clone())
            .collect();
        Self::build(tasks, paused, working, policy)
    }

    /// Builds the snapshot with an explicit set of paused/stopped agent ids.
    pub(crate) fn of_paused(
        tasks: &'a [TaskRow],
        paused: HashSet<&str>,
        working: &'a HashSet<String>,
        policy: LeasePolicy,
    ) -> Self {
        let paused: HashSet<String> = paused.into_iter().map(str::to_owned).collect();
        Self::build(tasks, paused, working, policy)
    }

    fn build(tasks: &'a [TaskRow], paused: HashSet<String>, working: &'a HashSet<String>, policy: LeasePolicy) -> Self {
        let leases: HashMap<&'a str, Lease> =
            tasks.iter().map(|t| (t.id.as_str(), Lease::of_task(t, policy))).collect();
        let holds = |t: &TaskRow| {
            let Some(lease) = leases.get(t.id.as_str()) else { return false };
            !lease.read_only && holds_by_state(t, &paused)
        };
        let held = tasks
            .iter()
            .filter_map(|t| {
                let lease = leases.get(t.id.as_str())?;
                let occupies = holds(t) || (!lease.read_only && !is_terminal(t.state) && working.contains(&t.id));
                occupies.then(|| (t, lease.clone()))
            })
            .collect();
        Self { paused, working, policy, leases, held }
    }

    /// The effective lease of `task` under the snapshot's policy.
    pub(crate) fn lease(&self, task: &TaskRow) -> Lease {
        self.leases.get(task.id.as_str()).cloned().unwrap_or_else(|| Lease::of_task(task, self.policy))
    }

    /// State rule only: declares a lease and is Running with an owner not paused/stopped, or
    /// Gate/SentBack.
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn holds(&self, task: &TaskRow) -> bool {
        let lease = self.lease(task);
        !lease.read_only && holds_by_state(task, &self.paused)
    }

    /// [`Occupancy::holds`] or a live session still works on the task (a terminal task's stale
    /// session entry holds nothing).
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn occupies(&self, task: &TaskRow) -> bool {
        self.hold_kind(task).is_some()
    }

    /// How `task` occupies its lease now: actively [`HoldKind::Executing`], a
    /// [`HoldKind::Reserved`] gate/sent-back reservation, or `None`.
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn hold_kind(&self, task: &TaskRow) -> Option<HoldKind> {
        let lease = self.lease(task);
        if lease.read_only {
            return None;
        }
        if !is_terminal(task.state) && self.working.contains(&task.id) {
            return Some(HoldKind::Executing);
        }
        if !holds_by_state(task, &self.paused) {
            return None;
        }
        Some(if task.state == TaskState::Running { HoldKind::Executing } else { HoldKind::Reserved })
    }

    /// Whether `task` is actively executing its lease (not merely a gate/sent-back reservation).
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn executing(&self, task: &TaskRow) -> bool {
        self.hold_kind(task) == Some(HoldKind::Executing)
    }

    /// Whether `task` occupies its lease only as a reservation (gate or sent back, no live session).
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn reserved(&self, task: &TaskRow) -> bool {
        self.hold_kind(task) == Some(HoldKind::Reserved)
    }

    /// Adds a task just picked in this pass (idempotent; SentBack is already in `held`). A
    /// read-only task holds nothing and is not added.
    pub(crate) fn hold(&mut self, task: &'a TaskRow) {
        if self.held.iter().any(|(h, _)| h.id == task.id) {
            return;
        }
        let lease = self.lease(task);
        if lease.read_only {
            return;
        }
        self.held.push((task, lease));
    }

    /// Active holders whose lease hard-conflicts with `task`'s lease (never itself). Hard
    /// conflicts only: optimistic write overlap is in [`Occupancy::merge_risks`], not here.
    /// Gate/sent-back reservations are included (they still hold against dispatch); callers
    /// that need to yield to queued gate work check [`Occupancy::hold_kind`]/[`Occupancy::executing`].
    pub(crate) fn blockers(&self, task: &TaskRow) -> Vec<BlockerRef<'a>> {
        let waiter = self.lease(task);
        if waiter.read_only {
            return Vec::new();
        }
        self.held
            .iter()
            .filter(|(holder, lease)| holder.id != task.id && hard_conflict(lease, &waiter))
            .map(|(holder, lease)| BlockerRef {
                holder,
                kind: ConflictKind::Hard,
                scopes: lease.blocking_entries(&waiter),
            })
            .collect()
    }

    /// First hard blocker, if any (the old `lease_conflict` answer).
    pub(crate) fn conflict(&self, task: &TaskRow) -> Option<&'a TaskRow> {
        self.blockers(task).first().map(|b| b.holder)
    }

    /// Active holders whose writes overlap `task`'s writes without a hard conflict (the soft
    /// merge risk, using the refined write overlap; never a hard conflict). Reservations in the
    /// gate or sent back are included because their branches still merge.
    pub(crate) fn merge_risks(&self, task: &TaskRow) -> Vec<BlockerRef<'a>> {
        let waiter = self.lease(task);
        if waiter.read_only {
            return Vec::new();
        }
        self.held
            .iter()
            .filter(|(holder, lease)| holder.id != task.id && merge_risk(lease, &waiter))
            .map(|(holder, lease)| BlockerRef {
                holder,
                kind: ConflictKind::MergeRisk,
                scopes: lease.overlapping_writes(&waiter),
            })
            .collect()
    }
}

fn is_terminal(state: TaskState) -> bool {
    matches!(state, TaskState::Merged | TaskState::Replaced)
}

fn holds_by_state(task: &TaskRow, paused: &HashSet<String>) -> bool {
    match task.state {
        TaskState::Running => !task.owner.as_deref().is_some_and(|owner| paused.contains(owner)),
        TaskState::Gate | TaskState::SentBack => true,
        _ => false,
    }
}

/// Whether a task has a lease to respect (not read-only research).
pub fn declares_lease(t: &TaskRow, policy: LeasePolicy) -> bool {
    Lease::of_task(t, policy).declares()
}

/// Whether a task's work holds its lease: it declares one, is running with an owner not
/// paused/stopped, in the gate or sent back.
pub fn holds_lease(t: &TaskRow, paused: &HashSet<&str>, policy: LeasePolicy) -> bool {
    if !declares_lease(t, policy) {
        return false;
    }
    match t.state {
        TaskState::Running => !t.owner.as_deref().is_some_and(|owner| paused.contains(owner)),
        TaskState::Gate | TaskState::SentBack => true,
        _ => false,
    }
}

/// Whether `t` occupies its lease now: [`holds_lease`] or a live session still working on it
/// (a terminal task's stale `working` entry holds nothing).
pub fn occupies(t: &TaskRow, paused: &HashSet<&str>, working: &HashSet<String>, policy: LeasePolicy) -> bool {
    holds_lease(t, paused, policy) || (declares_lease(t, policy) && !is_terminal(t.state) && working.contains(&t.id))
}

/// Whether `t`'s lease is held by actively executing work: a live session still works on it
/// (unless its row is terminal), or it is Running with an owner not paused/stopped. A gate or
/// sent-back row without a live session is a reservation only and returns `false`; so does a
/// read-only or unheld task. Gate admission uses this to let queued gate work pass reservations.
#[must_use]
pub fn executes_lease(t: &TaskRow, paused: &HashSet<&str>, working: &HashSet<String>, policy: LeasePolicy) -> bool {
    if !declares_lease(t, policy) {
        return false;
    }
    if !is_terminal(t.state) && working.contains(&t.id) {
        return true;
    }
    t.state == TaskState::Running && !t.owner.as_deref().is_some_and(|owner| paused.contains(owner))
}

/// The task whose lease hard-conflicts with `task`'s and occupies it now, if any.
#[must_use]
pub fn lease_conflict(
    task: &TaskRow,
    tasks: &[TaskRow],
    paused: &HashSet<&str>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> Option<String> {
    let occ = Occupancy::of_paused(tasks, paused.clone(), working, policy);
    occ.conflict(task).map(|holder| holder.id.clone())
}

/// Quoted scopes for a blocker note, capped and marked as data.
fn scopes_note(scopes: &[String]) -> String {
    if scopes.is_empty() {
        return "any file".to_owned();
    }
    let mut out: Vec<String> = scopes.iter().take(NOTE_LISTED).map(|s| quote(s, NOTE_SCOPE_CHARS)).collect();
    if scopes.len() > NOTE_LISTED {
        out.push("…".to_owned());
    }
    out.join(", ")
}

/// The hard-blocker and merge-risk notes appended to one task line in the planner packet.
/// Empty when the task has neither. Both lists and their scopes are capped.
pub(crate) fn blockers_note(occ: &Occupancy<'_>, t: &TaskRow) -> String {
    let mut out = String::new();
    let hard = occ.blockers(t);
    for blocker in hard.iter().take(NOTE_LISTED) {
        let _ = write!(out, "; blocked by {} on {}", blocker.holder.id, scopes_note(&blocker.scopes));
    }
    if hard.len() > NOTE_LISTED {
        let _ = write!(out, "; and {} more blockers", hard.len() - NOTE_LISTED);
    }
    let risks = occ.merge_risks(t);
    for risk in risks.iter().take(NOTE_LISTED) {
        let _ = write!(out, "; merge risk with {} on {}", risk.holder.id, scopes_note(&risk.scopes));
    }
    if risks.len() > NOTE_LISTED {
        let _ = write!(out, "; and {} more merge risks", risks.len() - NOTE_LISTED);
    }
    out
}

#[cfg(test)]
#[path = "lease_tests.rs"]
mod tests;
