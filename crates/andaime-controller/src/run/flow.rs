//! One shared flow snapshot for the feeder, the dispatcher, the planner admission and the pool:
//! which tasks are ready, runnable, blocked by a lease, blocked by the gate or paused, in the
//! gate, sent back, waiting (and waiting soon), plus the run-level gate pressure and the live
//! idle agents.
//!
//! Every part of the controller that decides whether to add work, hand work out or move agents
//! builds this snapshot from the same occupancy oracle ([`super::lease::Occupancy`]) so a cluster
//! whose work sits in the gate is never mistaken for an empty cluster.
//!
//! The defaults here are stable constants; the configuration wiring (which will fill
//! [`FlowLimits`] from `[project]` fields) only needs to change [`FlowLimits::for_settings`].

mod count;
mod gate;
mod limits;

pub(crate) use gate::gate_is_full;
pub use gate::{GatePressure, gate_bound};
pub use limits::{
    DEFAULT_CLUSTER_WIP_PER_AGENT, DEFAULT_GATE_QUEUE_LIMIT, DEFAULT_GATE_STALL_MS, DEFAULT_GATE_WIP_LIMIT,
    DEFAULT_MAX_REISSUES_PER_LINEAGE, DEFAULT_PAUSED_REPAIR_AFTER_MS, DEFAULT_PLAN_FILL_COOLDOWN_MS,
    DEFAULT_PLAN_FILL_EXPIRES_MS, DEFAULT_PLAN_FILL_MAX_COOLDOWN_MS, DEFAULT_PLAN_FILL_MAX_TASKS,
    DEFAULT_PLAN_FILL_NON_IMPROVE, DEFAULT_PLAN_FILL_REQUESTS_PER_HOUR, DEFAULT_PLAN_MAX_PLANNERS,
    DEFAULT_PLAN_MAX_TURNS, DEFAULT_PLAN_QUEUE_MAX, DEFAULT_REPAIR_HEADROOM, DEFAULT_TARGET_GATE_WAIT_MS, FlowLimits,
};

use super::lease::Occupancy;
use super::plan::CONTROL_CLUSTER;
use super::{Cluster, RunSettings};
use crate::overview::IDLE_NO_WORK;
use andaime_agent::Role;
use andaime_store::{AgentRow, AgentState, GateRow, LeasePolicy, TaskRow, TaskState};
use count::Count;
use gate::gate_pressure;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

/// Whether a health issue only says that agents idle: no fault while [`gate_is_full`].
#[must_use]
pub(crate) fn says_agents_idle(issue: &str) -> bool {
    matches!(issue, "idle_behind_gate" | "idle_runnable" | IDLE_NO_WORK)
}

/// The role name of a cluster, matching `AgentRow.role` and the store's serde names.
#[must_use]
pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Builder => "builder",
        Role::Researcher => "researcher",
        Role::Planner => "planner",
        Role::Auditor => "auditor",
        Role::Critic => "critic",
        Role::TestReviewer => "test_reviewer",
        Role::Doubt => "doubt",
        Role::Overseer => "overseer",
        Role::Desk => "desk",
        Role::Specialist => "specialist",
    }
}

/// The input cluster list for [`snapshot`]: id, role and configured agents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowClusterConfig {
    pub id: String,
    pub role: String,
    pub agents: u32,
}

impl From<&Cluster> for FlowClusterConfig {
    fn from(c: &Cluster) -> Self {
        Self { id: c.id.clone(), role: role_name(c.role).to_owned(), agents: c.agents }
    }
}

/// The configured clusters of a run, control excluded, in settings order.
#[must_use]
pub fn configured_clusters(settings: &RunSettings) -> Vec<FlowClusterConfig> {
    settings.clusters.iter().filter(|c| c.id != CONTROL_CLUSTER).map(FlowClusterConfig::from).collect()
}

/// Whether the cluster's role is research (not gate-bound).
#[must_use]
pub fn is_research_role(role: &str) -> bool {
    let role = role.to_ascii_lowercase();
    role == "researcher" || role == "research"
}

/// Whether an agent is live idle by the dispatcher/pool rule: idle, taskless, not running a
/// session, not retired and placed on a worker. Unplaced/unplaceable agents are excluded.
#[must_use]
pub fn live_idle_agent(agent: &AgentRow, busy: &HashSet<String>) -> bool {
    agent.state == AgentState::Idle
        && agent.task_id.is_none()
        && !busy.contains(&agent.id)
        && !agent.is_retired()
        && agent.worker_id.is_some()
}

/// A lease holder blocking ready work, with what a planner needs to narrow or release it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FlowHolder {
    pub task: String,
    pub state: TaskState,
    pub owner: Option<String>,
    pub lease_rev: u64,
    /// The holder's overlapping lease entries; empty means any file.
    pub scopes: Vec<String>,
}

/// One cluster's demand and work in flight.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ClusterFlow {
    pub cluster: String,
    pub role: String,
    /// Configured agents (`[[clusters]] agents`), 0 when unknown.
    pub configured: u32,
    /// Non-retired agent rows naming this cluster.
    pub agents: u32,
    /// Live idle agents (same predicate as dispatch/pool, placed on a worker), pinned included.
    pub idle: u32,
    /// Idle row-level agents that are unplaced (no worker).
    pub idle_unplaced: u32,
    /// Live idle agents pinned by owning a `SentBack` task.
    pub idle_pinned: u32,
    /// Ready tasks in the cluster.
    pub ready: u32,
    /// Ready tasks that can be dispatched now under the occupancy oracle and gate WIP cap.
    pub runnable: u32,
    /// Those of them that others wait for: of the critical path, or before all other work ([`urgent`]).
    pub urgent: u32,
    /// Ready tasks that would be dispatchable but are deferred by the gate WIP cap.
    pub deferred_gate: u32,
    /// Ready tasks blocked now: lease + gate + paused + working.
    pub blocked: u32,
    /// Ready tasks blocked by a hard lease of a `Running` task (or another active holder).
    pub blocked_lease: u32,
    /// Ready tasks waiting for an accepted split/reissue replacement (not dispatchable yet).
    pub repair_pending: u32,
    /// Ready tasks blocked by a `Gate` or `SentBack` holder's lease.
    pub blocked_gate: u32,
    /// Ready tasks blocked by a paused holder's lease.
    pub blocked_paused: u32,
    /// Ready tasks a live session still works on.
    pub blocked_working: u32,
    /// Running holders of hard-blocking leases that a planner can narrow or release.
    pub actionable_holders: Vec<FlowHolder>,
    pub running: u32,
    /// Tasks in the merge gate.
    pub gate: u32,
    /// Tasks the gate sent back, waiting for their owner.
    pub sent_back: u32,
    /// Tasks waiting on dependencies.
    pub waiting: u32,
    /// Waiting tasks whose unfinished dependencies are all `Running`/`Gate`/`SentBack`.
    pub waiting_soon: u32,
    pub paused: u32,
    /// Merged tasks of the cluster (monotonic progress signal for the feeder): those among the
    /// rows the snapshot is built from, or what [`FlowSnapshot::set_merged`] says.
    pub merged: u32,
    /// Open tasks (Ready, Running, Gate, SentBack, Waiting, Paused).
    pub open_tasks: u32,
    /// Open gate-bound (non-research) tasks.
    pub open_gate_bound: u32,
    /// Open research tasks.
    pub open_research: u32,
    /// `ready + running + gate + sent_back` (all kinds), the cluster WIP.
    pub wip: u32,
    /// The cluster WIP cap; `u32::MAX` when unlimited.
    pub wip_limit: u32,
    /// Remaining cluster WIP headroom; `u32::MAX` when unlimited.
    pub wip_headroom: u32,
    /// `ready + sent_back + waiting_soon`: work the pool should keep agents for.
    pub pending_agent_work: u32,
}

impl ClusterFlow {
    /// Work the cluster should keep agents for: ready, sent back, waiting soon and in the gate.
    /// Far-future waiting tasks are not reserved; when they become ready a later rebalance can
    /// move agents back.
    #[must_use]
    pub fn reserved_agents(&self) -> u32 {
        self.pending_agent_work.saturating_add(self.gate)
    }
}

/// The shared flow snapshot of one run at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FlowSnapshot {
    pub clusters: BTreeMap<String, ClusterFlow>,
    pub gate: GatePressure,
    pub open_tasks: u32,
    pub open_gate_bound: u32,
    pub open_research: u32,
    /// Build tasks in `Running + Gate + SentBack`.
    pub gate_wip: u32,
    pub gate_wip_limit: u32,
    pub gate_wip_headroom: u32,
    /// All idle agents across clusters (live idle, placed).
    pub idle: u32,
}

impl FlowSnapshot {
    /// Builds the snapshot from the run's rows, the live session sets and the gate rows.
    ///
    /// `configured` names the clusters (and their configured agents) so a cluster with no agent
    /// rows or no tasks still appears; clusters with rows or tasks but no config entry are added.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn snapshot(
        tasks: &[TaskRow],
        agents: &[AgentRow],
        working: &HashSet<String>,
        busy: &HashSet<String>,
        policy: LeasePolicy,
        limits: &FlowLimits,
        gate_rows: &[GateRow],
        configured: &[FlowClusterConfig],
        now: i64,
    ) -> Self {
        let mut count = Count::new(tasks, limits, configured);
        count.agents(agents, busy);
        count.clusters_of_tasks();
        count.ready(&Occupancy::of(tasks, agents, working, policy), working);
        count.by_state();
        let gate = gate_pressure(tasks, gate_rows, limits, count.gate_wip, now);
        count.with(gate)
    }
}

impl FlowSnapshot {
    /// Sets each cluster's merged tasks, for a snapshot built from the open tasks alone.
    pub fn set_merged(&mut self, by_cluster: &[(String, u32)]) {
        for (cluster, merged) in by_cluster {
            if let Some(c) = self.clusters.get_mut(cluster) {
                c.merged = *merged;
            }
        }
    }
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;
