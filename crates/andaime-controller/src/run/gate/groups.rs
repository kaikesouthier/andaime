//! What takes long is checked once for a group of changes, not once more for each of them.
//!
//! A change lands with a group, and the group is checked as it will be on main ([`super::batch`]). The
//! same long check for every member by itself, before that, costs a worker more than all the rest of
//! the gate, and says nothing about main that the group's does not. So an attempt leaves the long
//! checks ([`Check::long`](crate::run::Check::long)) and the project's done-test to its group. What it
//! runs itself says quickly whether the change is any good: the merge, the short checks, the task's
//! done-test and the audit.
//!
//! A group that fails is taken apart until the one at fault is found. The more often that happens, the
//! smaller are the groups ([`size`]), down to one change each. That is as good as it gets: a change that is
//! checked by itself before that needs the same check once more to land. Attempts did that for a while where
//! many groups failed. Seen live: their long checks held five of the eight places, forty changes waited,
//! and what failed were tests that no change had touched, which fail for one alone as well.

use super::select::ReadyEntry;
use crate::run::RunCtx;
use andaime_store::{GateAttemptRow, StoreError, now_ms};

/// What an attempt says of a check it leaves.
pub(super) const LEFT: &str = "it runs once for the group this lands with";
/// The same, once those of its tests that failed for others lately passed ([`super::lately`]).
pub(super) const SIEVED: &str =
    "what failed for others lately passes; all of it runs once for the group this lands with";
/// What a group that is carried says of a long check: see [`super::scheduler`].
pub(super) const PASSED: &str = "it passed on main as it was; what landed since is checked with the next group";
/// Only the groups of so long ago tell how large they may be.
const LATELY_MS: i64 = 6 * 3_600_000;
/// So long a change waits for others that are nearly there, before its group is checked without them.
const GATHERS_MS: i64 = 4 * 60_000;
/// So long where work waits for a place: what a long check takes, at the least.
const YIELDS_MS: i64 = 10 * 60_000;

/// Whether attempts leave what takes long to the group they land with: wherever changes land in groups.
pub(super) async fn check_long(ctx: &RunCtx) -> bool {
    super::pooled(ctx).await
}

/// How many changes the gate takes at a time with `workers`: one for each of the attempts it runs at
/// once, or, where a group is checked instead of each change, a group for each worker.
pub(crate) async fn a_round(ctx: &RunCtx, workers: usize) -> usize {
    let count = |n: u32| usize::try_from(n).unwrap_or(1).max(1);
    let single = count(ctx.settings.gate_parallelism);
    let grouped = if check_long(ctx).await { workers.saturating_mul(count(ctx.settings.gate_batch_size)) } else { 0 };
    single.max(grouped)
}

/// How many changes a group takes, at most `most`: as many as there are to one at fault, by what the
/// last groups found. Smaller ones cost more checks for each change that lands, and in larger ones there
/// is nearly always somebody at fault.
pub(super) async fn size(ctx: &RunCtx, most: usize) -> usize {
    match ctx.store.gate_batch_faults(ctx.run_id, now_ms() - LATELY_MS).await {
        Ok((at_fault, landed)) => sized(at_fault, landed).min(most).max(1),
        Err(error) => {
            tracing::warn!(%error, "could not read whom the last groups found at fault");
            most
        }
    }
}

/// How many changes there are to one at fault. One in six is assumed as long as little is known.
fn sized(at_fault: u32, landed: u32) -> usize {
    let changes = at_fault.saturating_add(landed).saturating_add(6);
    usize::try_from(changes / at_fault.saturating_add(1)).unwrap_or(usize::MAX)
}

/// Whether `attempt` passed without something that its group has to check.
pub(super) fn left(attempt: &GateAttemptRow) -> bool {
    let left = |detail: &str| detail == LEFT || detail == SIEVED;
    attempt.merged_sha != attempt.base_sha && attempt.checks.iter().any(|c| c.state == "queued" && left(&c.detail))
}

/// Whether `batch` is one change that was checked by itself, in full, on the very main the batch is built on:
/// its tree is the one that passed.
///
/// # Errors
/// The store failed.
pub(in crate::run) async fn checked_before(ctx: &RunCtx, batch: i64) -> Result<bool, StoreError> {
    let Some(row) = ctx.store.gate_batch(batch).await? else { return Ok(false) };
    let entries = ctx.store.gate_batch_entries(batch).await?;
    let [only] = entries.as_slice() else { return Ok(false) };
    let attempt = ctx.store.gate_attempt(only.attempt_id).await?;
    Ok(attempt.is_some_and(|a| a.base_sha.as_deref() == Some(row.base_sha.as_str()) && !left(&a)))
}

/// Who else may be ready soon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Coming {
    Nobody,
    /// Others are checked now.
    Some,
    /// More changes wait for a check of their own than there are places left.
    Queue,
}

/// Whether `ready` wait at `now` for more, where a group holds `full` and what its check takes is long.
///
/// A group holds its place as long as the long check takes, and the quick check of a change is over in a
/// tenth of that. Where both want the last place, the quick ones have it until the group is full: else
/// small groups take one place after the other, nothing new gets ready behind them, and so the next
/// group is as small.
///
/// The trial of what works for a customer ([`super::super::prove::kept`]) is as long as any check. Seen live: in a
/// project whose own checks take two minutes each change had a trial of its own, of a quarter of an hour. Four of
/// them held all places, thirteen changes waited for their first look, and five landed in an hour.
pub(super) fn gathers(ready: &[ReadyEntry], full: usize, coming: Coming, now: i64) -> bool {
    let (few, most) = match coming {
        Coming::Nobody => return false,
        Coming::Some => (ready.len().saturating_mul(2) < full, GATHERS_MS),
        Coming::Queue => (ready.len() < full, YIELDS_MS),
    };
    let first = ready.iter().filter_map(|r| r.attempt.ready_at).min();
    few && first.is_some_and(|at| now.saturating_sub(at) < most)
}

#[cfg(test)]
mod tests {
    use super::super::select::tests::{ready_entry, task};
    use super::*;
    use andaime_store::TaskState;

    #[test]
    fn a_group_that_is_not_full_leaves_the_last_place_to_the_quick_checks() {
        let minute = 60_000;
        let ready = |ids: &[i64]| -> Vec<ReadyEntry> {
            let one = |id: &i64| {
                let mut r = ready_entry(*id, &task(&format!("T-{id}"), TaskState::Gate, &["a"], "normal"));
                r.attempt.ready_at = Some(0);
                r
            };
            ids.iter().map(one).collect()
        };
        let two = ready(&[1, 2]);
        assert!(gathers(&two, 3, Coming::Queue, 9 * minute), "one more fits, and there are more");
        assert!(!gathers(&two, 3, Coming::Queue, 11 * minute), "but they have waited long enough");
        assert!(!gathers(&two, 2, Coming::Queue, 0), "it is full");
        assert!(!gathers(&two, 3, Coming::Some, 0), "most of a group are there, and there is room for all");
        assert!(gathers(&ready(&[1]), 3, Coming::Some, 3 * minute));
        assert!(!gathers(&ready(&[1]), 3, Coming::Some, 5 * minute));
        assert!(!gathers(&ready(&[1]), 3, Coming::Nobody, 0));
    }

    #[test]
    fn a_group_is_as_large_as_there_are_changes_to_one_at_fault() {
        assert_eq!(
            [(0, 0), (0, 6), (1, 5), (3, 6), (9, 9), (20, 4)].map(|(bad, good)| sized(bad, good)),
            [6, 12, 6, 3, 2, 1]
        );
    }
}
