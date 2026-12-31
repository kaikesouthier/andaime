//! What passed: in which order it lands, and which of it lands together.

use super::overlap::leases_conflict;
use crate::run::dispatch::priority_of;
use crate::run::first::urgency;
use crate::run::gate::failure;
use andaime_agent::Priority;
use andaime_store::lease::{Lease, LeasePolicy, hard_conflict};
use andaime_store::{AttemptCarry, AttemptState, GateAttemptRow, GateRow, TaskRow};
use std::cmp::Reverse;

/// One individually passed, ready attempt with its gate entry and task, for batch selection.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadyEntry {
    pub attempt: GateAttemptRow,
    pub entry: GateRow,
    pub task: TaskRow,
}

/// How many times the entry behind `attempt` was checked for nothing because another landing of
/// this run moved main first. An attempt inherits its entry's count.
#[must_use]
pub fn sibling_losses(attempt: &GateAttemptRow) -> u32 {
    attempt.moves.saturating_sub(attempt.external_moves)
}

/// The order ready attempts land in and join a batch in: what is [`urgent`] first, then whoever lost
/// most often to another landing, so that no entry loses for ever, then priority, then whoever is ready
/// longest.
#[must_use]
pub fn landing_order(attempt: &GateAttemptRow, task: &TaskRow) -> (Reverse<u32>, Reverse<u32>, Priority, i64, i64) {
    (
        Reverse(urgency(task)),
        Reverse(sibling_losses(attempt)),
        priority_of(&task.priority),
        attempt.ready_at.unwrap_or(i64::MAX),
        attempt.gate_id,
    )
}

/// Whether overlap keeps two gate attempts out of one batch. Hard conflicts always do. Optimistic
/// write overlap does not: git finds a conflict in the text while it merges the members, and the
/// checks of the combined tree find the rest. The legacy policy has no optimistic writes.
fn batch_conflict(a: &Lease, b: &Lease, policy: LeasePolicy) -> bool {
    match policy {
        LeasePolicy::Legacy => leases_conflict(a, b),
        LeasePolicy::Optimistic => hard_conflict(a, b),
    }
}

/// Picks the members of one batch from `ready`, which is in the order they should land: the first,
/// and each later one that has no [`batch_conflict`] with those before it, up to `max`. Returns
/// indices into `ready`; none only when it is empty.
#[must_use]
pub fn select_batch(ready: &[ReadyEntry], max: usize, policy: LeasePolicy) -> Vec<usize> {
    let mut selected: Vec<(usize, Lease)> = Vec::new();
    for (idx, r) in ready.iter().enumerate() {
        if selected.len() >= max.max(1) {
            break;
        }
        let lease = Lease::of_task(&r.task, policy);
        if !selected.iter().any(|(_, other)| batch_conflict(&lease, other, policy)) {
            selected.push((idx, lease));
        }
    }
    selected.into_iter().map(|(idx, _)| idx).collect()
}

/// The counters a new attempt of an entry inherits from its latest attempt.
///
/// `failures` and `no_verdicts` are streaks ("in a row"), not lifetime totals: a non-task fault
/// count is carried only across consecutive attempts that themselves ended in a bounded non-task
/// fault (`failure::bounds_retries`), and an audit no-verdict count is cleared once the latest
/// attempt recorded an audit verdict. Move and audit totals stay cumulative history (the
/// external-move hold intentionally counts them).
#[must_use]
pub fn carry_for_next(latest: Option<&GateAttemptRow>) -> AttemptCarry {
    let Some(row) = latest else { return AttemptCarry::default() };
    let mut carry = AttemptCarry::from_latest(Some(row));
    if !(row.state == AttemptState::Superseded && failure::bounds_retries(&row.cause)) {
        carry.failures = 0;
    }
    let no_verdict_hold = row.state == AttemptState::Held && row.cause == "audit_no_verdict";
    let verdict = row.checks.iter().any(|c| {
        c.name == "audit" && (matches!(c.state.as_str(), "pass" | "skipped") || (c.state == "fail" && !no_verdict_hold))
    });
    if verdict {
        carry.no_verdicts = 0;
    }
    carry
}

#[cfg(test)]
#[path = "landing_tests.rs"]
mod tests;
