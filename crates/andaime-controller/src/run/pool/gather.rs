//! Reads the clusters' capacity and demand from the store.

use super::PoolBalancer;
use super::demand::{ClusterDemand, PoolSnapshot};
use crate::run::Cluster;
use crate::run::api::CLUSTER_PAUSED;
use crate::run::flow::{FlowLimits, FlowSnapshot, configured_clusters};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::scale::ExtraAgent;
use andaime_store::{AgentOrigin, AgentRow, AgentState, StoreError, TaskRow, TaskState};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

impl PoolBalancer {
    pub(super) async fn gather(&self) -> Result<Gathered, StoreError> {
        let ctx = &self.ctx;
        let agents = ctx.store.agents(ctx.run_id).await?;
        // Demand is open work only; a dependency that is not among them is done.
        let tasks = ctx.store.open_tasks(ctx.run_id).await?;
        let gate_rows = ctx.store.gate_rows(ctx.run_id, 200).await?;
        let busy = self.supervisor.running();
        let working = self.supervisor.working_on();
        let limits = FlowLimits::for_settings(&ctx.settings);
        let configured = configured_clusters(&ctx.settings);
        let flow = FlowSnapshot::snapshot(
            &tasks,
            &agents,
            &working,
            &busy,
            ctx.settings.lease_policy,
            &limits,
            &gate_rows,
            &configured,
            andaime_store::now_ms(),
        );
        let mut count = Count::new(&ctx.settings.clusters, &agents, &tasks, &busy);
        for agent in &agents {
            count.add(agent);
        }
        count.take_demand(&flow);
        Ok(count.gathered(ctx.run_id, &ctx.settings.clusters, flow.gate.saturated))
    }
}

pub(super) struct Gathered {
    pub(super) agents: HashMap<String, AgentRow>,
    pub(super) movable: BTreeMap<String, Vec<String>>,
    pub(super) snapshot: PoolSnapshot,
    pub(super) extras: Vec<ExtraAgent>,
    pub(super) cluster_paused: BTreeSet<String>,
    pub(super) base_total: u32,
    pub(super) gate_saturated: bool,
}

/// The run's agents, counted one after another.
struct Count<'a> {
    busy: &'a HashSet<String>,
    /// The agents that are paused or stopped.
    paused: HashSet<&'a str>,
    /// The agents a task was sent back to: it waits for them, so they do not move.
    pinned: HashSet<&'a str>,
    clusters: BTreeMap<String, ClusterDemand>,
    movable: BTreeMap<String, Vec<String>>,
    rows: HashMap<String, AgentRow>,
    extras: Vec<ExtraAgent>,
    cluster_paused: BTreeSet<String>,
    extras_active: u32,
    retired_extras: u32,
    owner_agents: u32,
}

impl<'a> Count<'a> {
    fn new(clusters: &[Cluster], agents: &'a [AgentRow], tasks: &'a [TaskRow], busy: &'a HashSet<String>) -> Self {
        let paused = agents.iter().filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped));
        let pinned = tasks.iter().filter(|t| t.state == TaskState::SentBack).filter_map(|t| t.owner.as_deref());
        Self {
            busy,
            paused: paused.map(|a| a.id.as_str()).collect(),
            pinned: pinned.collect(),
            clusters: at_work(clusters).map(|c| (c.id.clone(), nothing_yet(c))).collect(),
            movable: BTreeMap::new(),
            rows: HashMap::new(),
            extras: Vec::new(),
            cluster_paused: BTreeSet::new(),
            extras_active: 0,
            retired_extras: 0,
            owner_agents: 0,
        }
    }

    fn add(&mut self, agent: &AgentRow) {
        self.rows.insert(agent.id.clone(), agent.clone());
        if agent.state == AgentState::Paused && agent.paused_reason == CLUSTER_PAUSED {
            self.cluster_paused.insert(agent.cluster.clone());
        }
        match agent.origin {
            AgentOrigin::Extra if agent.is_retired() => add_one(&mut self.retired_extras),
            AgentOrigin::Extra => add_one(&mut self.extras_active),
            AgentOrigin::Owner => add_one(&mut self.owner_agents),
            AgentOrigin::Configured => {}
        }
        // The pool's idle predicate: idle, taskless, no session, not held, not retired
        // (pinned and unplaced idle agents are counted, with their own fields below).
        let idle = agent.state == AgentState::Idle
            && agent.task_id.is_none()
            && !self.busy.contains(&agent.id)
            && !self.paused.contains(agent.id.as_str())
            && !agent.is_retired();
        let pinned = self.pinned.contains(agent.id.as_str());
        if agent.origin == AgentOrigin::Extra {
            self.extras.push(ExtraAgent {
                id: agent.id.clone(),
                cluster: agent.cluster.clone(),
                retired: agent.is_retired(),
                idle,
                pinned,
                updated_at: agent.updated_at,
            });
        }
        self.add_to_its_cluster(agent, idle, pinned);
    }

    fn add_to_its_cluster(&mut self, agent: &AgentRow, idle: bool, pinned: bool) {
        let Some(demand) = self.clusters.get_mut(&agent.cluster) else { return };
        add_one(&mut demand.agents);
        if agent.origin == AgentOrigin::Extra {
            add_one(if agent.is_retired() { &mut demand.retired } else { &mut demand.extras });
        }
        if !idle {
            return;
        }
        add_one(&mut demand.idle);
        if agent.worker_id.is_none() {
            add_one(&mut demand.idle_unplaced);
        }
        if pinned {
            add_one(&mut demand.idle_pinned);
        }
        if demand.configured > 0 && !pinned {
            add_one(&mut demand.movable);
            self.movable.entry(agent.cluster.clone()).or_default().push(agent.id.clone());
        }
    }

    /// Fills every task-derived field from the shared flow snapshot so a cluster whose work is
    /// in the gate, sent back, waiting on the gate or deferred by the gate WIP cap is demand.
    fn take_demand(&mut self, flow: &FlowSnapshot) {
        for demand in self.clusters.values_mut() {
            let Some(c) = flow.clusters.get(&demand.cluster) else { continue };
            demand.ready = c.ready;
            demand.runnable = c.runnable;
            demand.urgent = c.urgent;
            demand.blocked = c.blocked;
            demand.running = c.running;
            demand.waiting = c.waiting;
            demand.sent_back = c.sent_back;
            demand.gate = c.gate;
            demand.gate_bound = c.open_gate_bound;
            demand.waiting_soon = c.waiting_soon;
            demand.paused = c.paused;
            demand.deferred_gate = c.deferred_gate;
        }
    }

    /// What was counted, the clusters in the order of the settings.
    fn gathered(mut self, run_id: i64, clusters: &[Cluster], gate_saturated: bool) -> Gathered {
        self.extras.sort_by(|a, b| a.id.cmp(&b.id));
        let snapshot = PoolSnapshot {
            run_id,
            clusters: clusters.iter().filter_map(|c| self.clusters.remove(&c.id)).collect(),
            extras: self.extras_active,
            retired_extras: self.retired_extras,
            owner_agents: self.owner_agents,
        };
        Gathered {
            agents: self.rows,
            movable: self.movable,
            snapshot,
            extras: self.extras,
            cluster_paused: self.cluster_paused,
            base_total: at_work(clusters).fold(0u32, |total, c| total.saturating_add(c.agents)),
            gate_saturated,
        }
    }
}

fn add_one(number: &mut u32) {
    *number = number.saturating_add(1);
}

/// The clusters whose agents do the work, which are all but the control cluster.
fn at_work(clusters: &[Cluster]) -> impl Iterator<Item = &Cluster> {
    clusters.iter().filter(|c| c.id != CONTROL_CLUSTER)
}

/// The cluster `c` before anything is counted.
fn nothing_yet(c: &Cluster) -> ClusterDemand {
    ClusterDemand {
        cluster: c.id.clone(),
        configured: c.agents,
        agents: 0,
        idle: 0,
        movable: 0,
        ready: 0,
        runnable: 0,
        urgent: 0,
        blocked: 0,
        running: 0,
        waiting: 0,
        sent_back: 0,
        gate: 0,
        gate_bound: 0,
        waiting_soon: 0,
        paused: 0,
        idle_pinned: 0,
        idle_unplaced: 0,
        deferred_gate: 0,
        extras: 0,
        retired: 0,
    }
}
