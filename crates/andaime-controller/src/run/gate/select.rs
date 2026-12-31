//! Pure gate selection: ranking waiting entries and picking pairwise-disjoint attempts and
//! workers. No I/O: every input is a snapshot, so the policy is unit-tested directly.

mod landing;
mod overlap;
mod pick;
mod workers;

pub use landing::{ReadyEntry, carry_for_next, landing_order, select_batch, sibling_losses};
pub use overlap::{is_any_lease, leases_conflict};
pub use pick::select_entries;
pub use workers::{WorkerView, call_width_for, group_host, leave_busy, reserve_for};

use crate::run::dispatch::priority_of;
use crate::run::first::urgency;
use crate::run::prove::ahead;
use andaime_agent::Priority;
use andaime_store::lease::{Lease, LeasePolicy, hard_conflict};
use andaime_store::{GateRow, TaskRow, TaskState};
use std::cmp::Reverse;
use std::collections::HashSet;

/// Entries waiting this long gain one priority band (parallel mode only; serial keeps today's
/// order exactly).
pub const AGE_PROMOTE_MS: i64 = 30 * 60 * 1000;

/// An entry that other gate attempts have kept out for this long keeps its turn: nothing that
/// overlaps it starts before it. Attempts end within minutes, so a longer wait means that new ones
/// keep taking its place.
pub const PASSED_OVER_MS: i64 = 10 * 60 * 1000;

/// A waiting entry with its task, how many ready tasks its lease blocks and how long it waits.
#[derive(Clone, Debug, PartialEq)]
pub struct RankedEntry {
    pub entry: GateRow,
    pub task: TaskRow,
    pub blocked: usize,
    pub waited_ms: i64,
}

/// Why a waiting entry was not picked in a pass (counted in metrics).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// Hard conflict (serial files, exclusive resource/path) with an occupant now holding a lease.
    LeaseOverlapInFlight,
    /// Optimistic write overlap with another active gate attempt (never with a running writer).
    LeaseOverlapInFlightMergeRisk,
    OverlapSelected,
    HeadOfLine,
    EmptyLease,
    RetryBackoff,
    NoWorker,
    WorkerHeadroom,
    WorkerCapacity,
    WorkersFull,
    SlotsFull,
}

/// One pick: the entry (index into the ranked list), its worker and slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickPlan {
    pub entry_index: usize,
    pub worker: String,
    pub slot: u32,
}

/// The result of one selection pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionOutcome {
    pub picks: Vec<PickPlan>,
    pub skips: Vec<(i64, SkipReason)>,
}

/// Inputs of [`select_entries`].
pub struct SelectionInput<'a> {
    pub ranked: &'a [RankedEntry],
    /// Every task of the run (candidate tasks are in `ranked`; every other task that occupies a
    /// lease blocks a candidate).
    pub tasks: &'a [TaskRow],
    /// Paused or stopped agent ids (their Running tasks hold nothing unless a live session
    /// works on them).
    pub paused_agents: &'a HashSet<String>,
    /// Task ids a live session still works on.
    pub working: &'a HashSet<String>,
    pub policy: LeasePolicy,
    pub workers: &'a [WorkerView],
    pub free_slots: &'a [u32],
    /// 1 when any task of the run is Ready or SentBack (reserve a slot for agent work), else 0.
    pub reserve: u32,
    /// True when the effective cap is 1 (serial driver parity).
    pub serial: bool,
    /// Gate ids still in retry backoff.
    pub retry_blocked: &'a HashSet<i64>,
    /// Whether what passes stays passed when main moves ([`super::pooled`]). Then optimistic
    /// overlap keeps no two attempts apart: whichever lands first, the other keeps its checks.
    pub pooled: bool,
}

fn bump_priority(priority: Priority) -> Priority {
    match priority {
        Priority::Improve => Priority::Normal,
        Priority::Normal => Priority::Path,
        Priority::Path | Priority::Goal | Priority::Control => Priority::Control,
    }
}

/// How many Ready or SentBack tasks with a lease are hard-blocked by `holder` under `policy`:
/// legacy serial files, `exclusive` scopes and serial tasks waiting on optimistic writes count;
/// optimistic-only overlaps do not.
#[must_use]
pub fn blocked_ready(holder: &TaskRow, tasks: &[TaskRow], policy: LeasePolicy) -> usize {
    let h = Lease::of_task(holder, policy);
    if h.read_only {
        return 0;
    }
    tasks
        .iter()
        .filter(|t| {
            t.id != holder.id && matches!(t.state, TaskState::Ready | TaskState::SentBack) && {
                let l = Lease::of_task(t, policy);
                !l.read_only && hard_conflict(&h, &l)
            }
        })
        .count()
}

/// Ranks waiting entries: what is [`urgent`] first, then one-shot sibling-loss promotion, effective
/// priority (aged one band when `age_promote`), most ready work blocked, then oldest entry id.
/// Deterministic.
#[must_use]
pub fn rank_waiting(
    entries: &[GateRow],
    tasks: &[TaskRow],
    promoted: &HashSet<i64>,
    now_ms: i64,
    age_promote: bool,
    policy: LeasePolicy,
) -> Vec<RankedEntry> {
    let mut ranked: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let task = tasks.iter().find(|t| t.id == entry.task_id)?.clone();
            let is_promoted = promoted.contains(&entry.id);
            let waited_ms = now_ms.saturating_sub(entry.entered_at);
            let mut priority = priority_of(&task.priority);
            if age_promote && !is_promoted && waited_ms >= AGE_PROMOTE_MS {
                priority = bump_priority(priority);
            }
            let blocked = blocked_ready(&task, tasks, policy);
            let key = (Reverse(urgency(&task)), Reverse(is_promoted), priority, Reverse(blocked), entry.id);
            Some((key, RankedEntry { entry: entry.clone(), task, blocked, waited_ms }))
        })
        .collect();
    ranked.sort_by_key(|(key, _)| *key);
    ranked.into_iter().map(|(_, ranked)| ranked).collect()
}

/// The legacy serial choice: a `checking` entry first (lowest id), else the most [`urgent`] queued
/// entry, then the one with the highest priority, then the most ready tasks its lease blocks, then the
/// oldest entry id.
#[must_use]
pub fn choose_next(rows: Vec<GateRow>, tasks: &[TaskRow], policy: LeasePolicy) -> Option<GateRow> {
    let mut waiting: Vec<GateRow> = rows
        .into_iter()
        .filter(|g| matches!(g.state, andaime_store::GateState::Queued | andaime_store::GateState::Checking))
        .filter(|g| !tasks.iter().any(|t| t.id == g.task_id && ahead::waits(t, tasks)))
        .collect();
    if waiting.iter().any(|g| g.state == andaime_store::GateState::Checking) {
        waiting.retain(|g| g.state == andaime_store::GateState::Checking);
        waiting.sort_by_key(|g| g.id);
        return waiting.into_iter().next();
    }
    waiting.sort_by_key(|g| {
        let task = tasks.iter().find(|t| t.id == g.task_id);
        let priority = task.map_or(Priority::Normal, |t| priority_of(&t.priority));
        let blocked = task.map_or(0, |t| blocked_ready(t, tasks, policy));
        (Reverse(task.map_or(0, urgency)), priority, Reverse(blocked), g.id)
    });
    waiting.into_iter().next()
}

#[cfg(test)]
pub(super) mod tests;

#[cfg(test)]
mod head_tests;
