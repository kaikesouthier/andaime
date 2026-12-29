//! What each cluster has and needs, and the moves that balance it.

use crate::run::plan::CONTROL_CLUSTER;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// One cluster's capacity and demand, for balancing and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClusterDemand {
    pub cluster: String,
    /// The cluster's configured `agents`, the share of the total budget it starts with.
    pub configured: u32,
    /// Agents whose row currently names this cluster.
    pub agents: u32,
    /// Agents idle now (not held, no task, no session), including pinned ones.
    pub idle: u32,
    /// Idle agents that may be moved to another cluster: not pinned by sent-back work.
    pub movable: u32,
    /// Ready tasks of the cluster.
    pub ready: u32,
    /// Ready tasks that can be handed out now (not worked on, no lease conflict).
    pub runnable: u32,
    /// Those of them that others wait for.
    pub urgent: u32,
    /// Ready tasks that are blocked now by a lease conflict or a live session.
    pub blocked: u32,
    /// Tasks running now.
    pub running: u32,
    /// Tasks waiting on dependencies.
    pub waiting: u32,
    /// Tasks the merge gate sent back, waiting for their owner.
    pub sent_back: u32,
    /// Tasks in the merge gate.
    pub gate: u32,
    /// Open gate-bound (non-research) tasks of the cluster.
    pub gate_bound: u32,
    /// Waiting tasks whose unfinished dependencies are all Running/Gate/SentBack.
    pub waiting_soon: u32,
    /// Paused tasks of the cluster.
    pub paused: u32,
    /// Idle agents pinned by owning a `SentBack` task.
    pub idle_pinned: u32,
    /// Idle agents that are unplaced (no worker).
    pub idle_unplaced: u32,
    /// Ready tasks deferred by the gate WIP cap (not counted in `runnable`).
    pub deferred_gate: u32,
    /// Active extras whose row names this cluster (`origin = extra`, not retired).
    pub extras: u32,
    /// Retired extras whose row still names this cluster.
    pub retired: u32,
}

impl ClusterDemand {
    /// Work the cluster has now or will hand to an agent soon: ready tasks, sent-back work and
    /// waiting tasks whose dependencies are already running or in the gate.
    #[must_use]
    pub fn pending_agent_work(&self) -> u32 {
        self.ready.saturating_add(self.sent_back).saturating_add(self.waiting_soon)
    }

    /// Agents the cluster should keep before becoming a donor: pending work (ready, sent-back
    /// and waiting-soon tasks) plus tasks in the merge gate. Far-future waiting tasks are not
    /// reserved: they do not need an agent yet, and once their dependencies finish they become
    /// ready and a later rebalance can move agents back.
    #[must_use]
    pub fn reserved_agents(&self) -> u32 {
        self.pending_agent_work().saturating_add(self.gate)
    }
}

/// The demand of every configured worker cluster at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PoolSnapshot {
    pub run_id: i64,
    pub clusters: Vec<ClusterDemand>,
    /// Active extras of the run.
    pub extras: u32,
    /// Retired extras of the run.
    pub retired_extras: u32,
    /// Owner-created agents of the run.
    pub owner_agents: u32,
}

impl PoolSnapshot {
    /// The agent rows in every cluster, retired extras included.
    #[must_use]
    pub fn total_agents(&self) -> u32 {
        self.clusters.iter().fold(0u32, |total, c| total.saturating_add(c.agents))
    }

    /// The active agents in every cluster: rows minus retired extras.
    #[must_use]
    pub fn active_agents(&self) -> u32 {
        self.clusters.iter().fold(0u32, |total, c| total.saturating_add(c.agents.saturating_sub(c.retired)))
    }

    /// The configured floor: the sum of `configured` across clusters.
    #[must_use]
    pub fn configured_total(&self) -> u32 {
        self.clusters.iter().fold(0u32, |total, c| total.saturating_add(c.configured))
    }
}

/// One agent moved from one cluster to another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Move {
    pub agent: String,
    pub from: String,
    pub to: String,
}

/// The moves that balance `clusters` without changing the total: from each donor (movable idle
/// agents beyond the agents it should keep for pending and gate work) to each receiver
/// (runnable ready tasks beyond its idle agents, pinned ones included), most-needed receivers
/// first. `movable` names the agents that may move, by cluster, in the order they are taken.
#[must_use]
pub fn plan_moves(clusters: &[ClusterDemand], movable: &BTreeMap<String, Vec<String>>) -> Vec<Move> {
    let available = |d: &ClusterDemand| -> u32 {
        movable.get(&d.cluster).map_or(0, |ids| u32::try_from(ids.len()).unwrap_or(u32::MAX))
    };
    // A cluster whose work is ready, sent back, waiting soon or in the gate keeps its agents
    // for that work instead of donating them to another cluster. Far-future waiting tasks do
    // not reserve agents; when their dependencies finish, a later pass rebalances again.
    let mut donors: Vec<(&ClusterDemand, u32)> = clusters
        .iter()
        .filter(|d| d.cluster != CONTROL_CLUSTER && d.configured > 0)
        .filter_map(|d| available(d).checked_sub(d.reserved_agents()).filter(|s| *s > 0).map(|s| (d, s)))
        .collect();
    // Receivers count every idle agent of the cluster, including ones pinned to sent-back work
    // and ones that cannot move, so a cluster is not over-supplied.
    let mut receivers: Vec<(&ClusterDemand, u32)> = clusters
        .iter()
        .filter(|d| d.cluster != CONTROL_CLUSTER && d.configured > 0)
        .filter_map(|d| d.runnable.checked_sub(d.idle).filter(|s| *s > 0).map(|s| (d, s)))
        .collect();
    donors.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cluster.cmp(&b.0.cluster)));
    receivers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cluster.cmp(&b.0.cluster)));
    let mut taken: HashMap<&str, Vec<String>> =
        movable.iter().map(|(cluster, ids)| (cluster.as_str(), ids.iter().rev().cloned().collect())).collect();
    let mut moves = Vec::new();
    for (receiver, shortage) in receivers {
        let mut need = shortage;
        for (donor, surplus) in &mut donors {
            if need == 0 {
                break;
            }
            if donor.cluster == receiver.cluster || *surplus == 0 {
                continue;
            }
            let pool = taken.entry(donor.cluster.as_str()).or_default();
            while need > 0 && *surplus > 0 {
                let Some(agent) = pool.pop() else { break };
                moves.push(Move { agent, from: donor.cluster.clone(), to: receiver.cluster.clone() });
                *surplus -= 1;
                need -= 1;
            }
        }
    }
    moves
}
