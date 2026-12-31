//! What an outcome that does not work needs next: another piece of work, another approach, or an end to it.

use super::case::{Case, waited_for};
use crate::run::prove::stop::moves;
use andaime_store::{OutcomeRow, ProofRunRow, TaskRow, TaskState};
use std::collections::HashSet;

/// So many pieces of work without a new step, and the approach is wrong.
pub(crate) const TRIES: usize = 3;

/// So many approaches, and the outcome is stuck.
pub(super) const APPROACHES: u32 = 2;
/// So many where other outcomes wait for it: agents without work cost less than all that stands still.
pub(in crate::run::prove) const APPROACHES_WAITED_FOR: u32 = 6;
/// So many more pieces of work, at most, where they got further without making a whole step work.
pub(super) const MORE_TRIES: usize = 6;
/// A piece of work that is paused so long is given up, and the next one goes on from there.
const PAUSED_MS: i64 = 45 * 60_000;

/// What an outcome that does not work needs now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Need {
    /// A piece of work is on its way, or the last one was not tried on main yet.
    Wait,
    /// The next piece of work.
    Slice,
    /// Nothing new worked: another approach.
    Another,
    /// Nor did the other approach.
    Stuck,
}

/// The pieces of work that ended since a new step worked last: what was split or made again
/// counts once.
pub(crate) fn tries(row: &OutcomeRow, tasks: &[TaskRow]) -> usize {
    // What was built in advance could not make a step work yet.
    let ended = tasks.iter().filter(|t| !t.state.is_open() && t.updated_at > row.mark_at && !t.data.in_advance);
    ended.map(|t| t.data.lineage_root.as_deref().unwrap_or(&t.id)).collect::<HashSet<_>>().len()
}

/// How much work an outcome gets without a new step.
#[derive(Clone, Copy, Debug)]
pub(super) struct Room {
    /// So many pieces for one approach.
    pub(super) tries: usize,
    pub(super) approaches: u32,
}

impl Room {
    /// `runs`: those on main since its count began.
    pub(super) fn of(row: &OutcomeRow, runs: &[ProofRunRow], cases: &[Case]) -> Self {
        Self {
            tries: TRIES + moves(runs, row.best).min(MORE_TRIES),
            approaches: if waited_for(row, cases) { APPROACHES_WAITED_FOR } else { APPROACHES },
        }
    }
}

/// What `row` needs after `last`, its last run on main, which is at `main` now.
pub(super) fn need(row: &OutcomeRow, last: &ProofRunRow, tasks: &[TaskRow], main: &str, room: Room) -> Need {
    if tasks.iter().any(|t| t.state.is_open()) {
        return Need::Wait;
    }
    let landed = |t: &TaskRow| t.state == TaskState::Merged && t.updated_at > last.run.began;
    if last.run.commit != main && tasks.iter().any(landed) {
        return Need::Wait;
    }
    match tries(row, tasks) {
        n if n < room.tries => Need::Slice,
        _ if row.approach < room.approaches => Need::Another,
        _ => Need::Stuck,
    }
}

/// Whether nobody gets on with a piece of work of the machine's own: its builder handed it back, the
/// merge gate held it more often than it may be handed out again, or it has been paused for long. So long the overseer
/// has to decide about a part of a piece that was split.
pub(in crate::run::prove) fn lost(task: &TaskRow, now: i64) -> bool {
    let own = task.own_piece() || task.builds_slice();
    own && task.state == TaskState::Paused && task.data.recovery_escalated
        || (own || task.part_of_piece()) && paused_for(task, PAUSED_MS, now)
}

/// Whether `task` has been paused for `ms` at `now`.
pub(super) fn paused_for(task: &TaskRow, ms: i64, now: i64) -> bool {
    task.state == TaskState::Paused && now.saturating_sub(task.updated_at) >= ms
}

/// The open one of two pieces of work for the same step, once the other is on main, and the id of that. What
/// is in the merge gate already is let through.
pub(super) fn beaten(tasks: &[TaskRow]) -> Option<(&TaskRow, &str)> {
    let pair =
        |a: &TaskRow, b: &TaskRow| a.data.beside.as_ref() == Some(&b.id) || b.data.beside.as_ref() == Some(&a.id);
    let mut open = tasks.iter().filter(|t| t.state.is_open() && t.state != TaskState::Gate);
    open.find_map(|t| {
        let first = tasks.iter().find(|other| other.state == TaskState::Merged && pair(t, other))?;
        Some((t, first.id.as_str()))
    })
}

/// The piece of work among `tasks` that its builder has had for `ms` at `now`, if no other is open.
pub(super) fn slow(tasks: &[TaskRow], ms: i64, now: i64) -> Option<&TaskRow> {
    let mut open = tasks.iter().filter(|t| t.state.is_open());
    let one = open.next().filter(|_| open.next().is_none())?;
    let built = matches!(one.state, TaskState::Running | TaskState::SentBack);
    (one.own_piece() && built && now.saturating_sub(one.updated_at) >= ms).then_some(one)
}
