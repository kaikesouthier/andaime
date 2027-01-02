//! Who goes over to a cluster where work waits and nobody is.

use super::assign::priority_of;
use crate::run::api::CLUSTER_PAUSED;
use crate::run::first::urgency;
use crate::run::flow::{FlowLimits, gate_bound};
use crate::run::lease::Occupancy;
use crate::run::plan::CONTROL_CLUSTER;
use andaime_store::{AgentRow, AgentState, LeasePolicy, TaskRow, TaskState};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

/// What the run looks like beside its tasks and agents: the workers that take work, the agents that run a session,
/// and the tasks those sessions are on.
#[derive(Clone, Copy)]
pub(super) struct Now<'a> {
    pub(super) online: &'a HashSet<String>,
    pub(super) busy: &'a HashSet<String>,
    pub(super) working: &'a HashSet<String>,
}

/// The idle agent that goes over to another cluster, and that cluster. Work waits there that comes before all that
/// this agent could begin where it is, and nobody there may take it. One at a time.
///
/// The balancer ([`pool`](crate::run::pool)) moves agents that have nothing to do. Where whoever is through gets the
/// next task of its cluster at once, it finds none. Seen live: all four researchers of a project had gone to build, and
/// the mend of a wrong test waited for one of them for hours, behind small wishes that began meanwhile.
#[must_use]
pub(super) fn goes_over<'a>(
    tasks: &'a [TaskRow],
    agents: &'a [AgentRow],
    now: Now<'_>,
    policy: LeasePolicy,
    limits: &FlowLimits,
) -> Option<(&'a AgentRow, &'a str)> {
    let wip = super::initial_gate_wip(tasks);
    let full = |t: &TaskRow| t.state == TaskState::Ready && gate_bound(t) && wip >= limits.wip_limit_for(t);
    let waits = |t: &&TaskRow| {
        matches!(t.state, TaskState::Ready | TaskState::SentBack)
            && !now.working.contains(&t.id)
            && !t.data.repair_pending
            && !full(t)
    };
    let mut alone: Vec<&TaskRow> = tasks.iter().filter(waits).filter(|t| nobody_for(t, agents)).collect();
    if alone.is_empty() {
        return None;
    }
    let occupied = Occupancy::of(tasks, agents, now.working, policy);
    let order = |t: &TaskRow| (Reverse(urgency(t)), priority_of(&t.priority), t.seq);
    alone.retain(|t| occupied.conflict(t).is_none());
    let next = alone.into_iter().min_by_key(|t| order(t))?;
    let kept: HashSet<&str> =
        tasks.iter().filter(|t| t.state == TaskState::SentBack).filter_map(|t| t.owner.as_deref()).collect();
    let mut ahead: HashMap<&str, usize> = HashMap::new();
    let idle = agents.iter().filter(|a| {
        a.state == AgentState::Idle
            && a.task_id.is_none()
            && !now.busy.contains(&a.id)
            && a.worker_id.as_ref().is_some_and(|w| now.online.contains(w))
            && a.cluster != CONTROL_CLUSTER
            && a.cluster != next.cluster
    });
    for agent in idle {
        // So many agents of its cluster have something to do there first.
        let first = ahead.entry(&agent.cluster).or_insert_with(|| {
            let own = tasks.iter().filter(waits).filter(|t| t.cluster == agent.cluster && order(t) < order(next));
            own.filter(|t| occupied.conflict(t).is_none()).count()
        });
        if *first > 0 {
            *first -= 1;
        } else if !kept.contains(agent.id.as_str()) && !next.data.not_by.contains(&agent.id) {
            return Some((agent, &next.cluster));
        }
    }
    None
}

/// Whether `task` waits where nobody at work or idle may take it. A cluster that the owner paused waits for them.
/// Only an agent of the task's cluster that may take it (not in `not_by`, owner included) counts as somebody there.
fn nobody_for(task: &TaskRow, agents: &[AgentRow]) -> bool {
    let of = |a: &&AgentRow| a.cluster == task.cluster;
    let there = |a: &AgentRow| !matches!(a.state, AgentState::Paused | AgentState::Stopped);
    let may = |a: &AgentRow| a.cluster == task.cluster && !task.data.not_by.contains(&a.id);
    !agents.iter().filter(of).any(|a| a.paused_reason == CLUSTER_PAUSED) && !agents.iter().any(|a| there(a) && may(a))
}

#[cfg(test)]
#[path = "across_tests.rs"]
mod tests;
