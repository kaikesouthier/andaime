//! What a cluster needs now: more work, a lease made narrower, or nothing for a while.

mod cluster;
mod memory;

use crate::run::flow::{ClusterFlow, FlowLimits, FlowSnapshot, is_research_role};
use cluster::Cluster;
pub(super) use memory::Memory;

/// Most research tasks one request asks for: as many as one planner session plans well.
const RESEARCH_FILL_MAX: usize = 24;

/// What the feeder asks for, or the episode it records instead of a planner request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// Add up to `ask` tasks (at most `non_improve` of them `path`/`normal`).
    Fill { cluster: String, ask: usize, non_improve: usize },
    /// Ask to narrow/release running lease holders blocking ready work.
    UnblockLease { cluster: String, holders: Vec<String> },
    /// Planning is paused by gate saturation, a WIP cap, a capped provider or the Fill budget.
    Throttled { cluster: String, reason: String },
    /// The cluster's blocked ready work cannot be fixed by a planner (gate/sent-back/paused
    /// holder or unactionable lease holder): escalate instead of asking the planner.
    Escalate { cluster: String, kind: &'static str },
}

/// What one look at the run goes by, the same for every cluster.
struct Look<'a> {
    snapshot: &'a FlowSnapshot,
    limits: &'a FlowLimits,
    masters_moved: bool,
    now: i64,
}

/// How many new tasks a cluster's idle agents could take now beside the work that waits for them,
/// or `None` while that work is enough. It is enough from half of what they could take on: a plan
/// costs a planner session, so it is asked for several tasks at once, not for one at a time.
fn refill(snapshot: &FlowSnapshot, c: &ClusterFlow) -> Option<usize> {
    if c.idle == 0 {
        return None;
    }
    let supply = c.pending_agent_work;
    // What is ready, or soon will be, takes its room before anything new.
    let mut room = c.wip_headroom.saturating_sub(c.waiting_soon);
    if !is_research_role(&c.role) {
        let builders = snapshot.clusters.values().filter(|c| !is_research_role(&c.role));
        let taken = builders.fold(0u32, |n, c| n.saturating_add(c.ready).saturating_add(c.waiting_soon));
        room = room.min(snapshot.gate.wip_headroom.saturating_sub(taken));
    }
    let could_take = c.idle.min(supply.saturating_add(room));
    if supply > 0 && supply.saturating_mul(2) >= could_take {
        return None;
    }
    Some(usize::try_from(could_take.saturating_sub(supply)).unwrap_or(usize::MAX))
}

/// The actions due at `now`; updates `memory`.
///
/// Returned actions are already deduplicated per episode: a throttle or escalation only appears on
/// the transition into that state, while Fill and UnblockLease follow the per-cluster hunger
/// timer, cooldown and backoff.
pub(super) fn due(
    snapshot: &FlowSnapshot,
    limits: &FlowLimits,
    masters_moved: bool,
    memory: &mut Memory,
    now: i64,
) -> Vec<Action> {
    memory.keep_only(&snapshot.clusters);
    let look = Look { snapshot, limits, masters_moved, now };
    let of_each = snapshot.clusters.iter();
    of_each.filter_map(|(name, flow)| Cluster::of(&look, name, flow).due(memory.of(name, limits))).collect()
}

#[cfg(test)]
#[path = "due_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "throttle_tests.rs"]
mod throttle_tests;
