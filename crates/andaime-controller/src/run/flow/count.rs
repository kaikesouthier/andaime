//! Counts a run's agents and tasks for its [`FlowSnapshot`], cluster by cluster.

use super::{
    CONTROL_CLUSTER, ClusterFlow, FlowClusterConfig, FlowHolder, FlowLimits, FlowSnapshot, GatePressure, gate_bound,
    live_idle_agent,
};
use crate::run::first::urgent;
use crate::run::lease::{BlockerRef, Occupancy};
use andaime_store::{AgentRow, AgentState, TaskRow, TaskState};
use std::collections::{BTreeMap, HashMap, HashSet};

/// The counts of one run, as far as they are made.
pub(super) struct Count<'a> {
    tasks: &'a [TaskRow],
    clusters: BTreeMap<String, ClusterFlow>,
    /// Build tasks in `Running + Gate + SentBack`.
    pub(super) gate_wip: u32,
    gate_wip_limit: u32,
    open_tasks: u32,
    open_gate_bound: u32,
    open_research: u32,
    idle: u32,
}

fn add_one(n: &mut u32) {
    *n = n.saturating_add(1);
}

/// Whether a task in `state` is under way: built, checked, or on its way back to who built it.
fn under_way(state: TaskState) -> bool {
    matches!(state, TaskState::Running | TaskState::Gate | TaskState::SentBack)
}

impl<'a> Count<'a> {
    /// The `configured` clusters, with nothing counted in them yet.
    pub(super) fn new(tasks: &'a [TaskRow], limits: &FlowLimits, configured: &[FlowClusterConfig]) -> Self {
        let clusters = configured.iter().filter(|c| c.id != CONTROL_CLUSTER).map(|c| {
            let flow = ClusterFlow {
                cluster: c.id.clone(),
                role: c.role.clone(),
                configured: c.agents,
                wip_limit: limits.cluster_wip_limit(c.agents),
                wip_headroom: limits.cluster_wip_limit(c.agents),
                ..ClusterFlow::default()
            };
            (c.id.clone(), flow)
        });
        let gate_wip = tasks.iter().filter(|t| gate_bound(t) && under_way(t.state)).count();
        Self {
            tasks,
            clusters: clusters.collect(),
            gate_wip: u32::try_from(gate_wip).unwrap_or(u32::MAX),
            gate_wip_limit: limits.wip_limit(),
            open_tasks: 0,
            open_gate_bound: 0,
            open_research: 0,
            idle: 0,
        }
    }

    /// The cluster `id`, added if the configuration has none; `None` for the control cluster.
    fn cluster(&mut self, id: &str, role: Option<&str>) -> Option<&mut ClusterFlow> {
        if id == CONTROL_CLUSTER {
            return None;
        }
        let c = self.clusters.entry(id.to_owned()).or_insert_with(|| ClusterFlow {
            cluster: id.to_owned(),
            wip_limit: u32::MAX,
            wip_headroom: u32::MAX,
            ..ClusterFlow::default()
        });
        if let Some(role) = role.filter(|_| c.role.is_empty()) {
            role.clone_into(&mut c.role);
        }
        Some(c)
    }

    pub(super) fn agents(&mut self, agents: &[AgentRow], busy: &HashSet<String>) {
        let sent_back = self.tasks.iter().filter(|t| t.state == TaskState::SentBack);
        let pinned: HashSet<&str> = sent_back.filter_map(|t| t.owner.as_deref()).collect();
        for a in agents {
            let Some(c) = self.cluster(&a.cluster, Some(&a.role)) else { continue };
            if !a.is_retired() {
                add_one(&mut c.agents);
            }
            if live_idle_agent(a, busy) {
                add_one(&mut c.idle);
                if pinned.contains(a.id.as_str()) {
                    add_one(&mut c.idle_pinned);
                }
                add_one(&mut self.idle);
            } else if idle_unplaced(a, busy) {
                add_one(&mut c.idle_unplaced);
            }
        }
    }

    /// Adds the clusters that only tasks name.
    pub(super) fn clusters_of_tasks(&mut self) {
        for t in self.tasks {
            self.cluster(&t.cluster, None);
        }
    }

    /// Classifies the ready tasks in dispatch order, so the gate WIP projection matches `assign`.
    pub(super) fn ready(&mut self, occ: &Occupancy<'_>, working: &HashSet<String>) {
        let mut ready: Vec<&TaskRow> = self.tasks.iter().filter(|t| t.state == TaskState::Ready).collect();
        ready.sort_by_key(|t| (priority_rank(&t.priority), t.seq));
        let mut gate = GateRoom { wip: self.gate_wip, limit: self.gate_wip_limit, full_now: false };
        gate.full_now = gate.is_full();
        for t in ready {
            let Some(c) = self.clusters.get_mut(&t.cluster) else { continue };
            add_one(&mut c.ready);
            if !is_blocked(c, t, occ, working) {
                gate.hand_out(c, t);
            }
        }
    }

    /// Counts the tasks by their state, those that are ready aside.
    pub(super) fn by_state(&mut self) {
        let states: HashMap<&str, TaskState> = self.tasks.iter().map(|t| (t.id.as_str(), t.state)).collect();
        for t in self.tasks {
            let Some(c) = self.clusters.get_mut(&t.cluster) else { continue };
            match t.state {
                TaskState::Ready => {}
                TaskState::Running => add_one(&mut c.running),
                TaskState::Gate => add_one(&mut c.gate),
                TaskState::SentBack => add_one(&mut c.sent_back),
                TaskState::Waiting => {
                    add_one(&mut c.waiting);
                    if is_ready_soon(t, &states) {
                        add_one(&mut c.waiting_soon);
                    }
                }
                TaskState::Paused => add_one(&mut c.paused),
                TaskState::Merged => {
                    add_one(&mut c.merged);
                    continue;
                }
                TaskState::Replaced => continue,
            }
            self.open(t);
        }
    }

    /// Counts a task that is not over, in its cluster and in the run.
    fn open(&mut self, t: &TaskRow) {
        let Some(c) = self.clusters.get_mut(&t.cluster) else { return };
        if t.state == TaskState::Ready || under_way(t.state) {
            add_one(&mut c.wip);
        }
        add_one(&mut c.open_tasks);
        add_one(&mut self.open_tasks);
        if gate_bound(t) {
            add_one(&mut c.open_gate_bound);
            add_one(&mut self.open_gate_bound);
        } else {
            add_one(&mut c.open_research);
            add_one(&mut self.open_research);
        }
    }

    /// The whole, once everything is counted.
    pub(super) fn with(mut self, gate: GatePressure) -> FlowSnapshot {
        for c in self.clusters.values_mut() {
            c.pending_agent_work = c.ready.saturating_add(c.sent_back).saturating_add(c.waiting_soon);
            c.wip_headroom = headroom(c.wip_limit, c.wip);
        }
        let gate_wip = gate.wip;
        FlowSnapshot {
            clusters: self.clusters,
            gate,
            open_tasks: self.open_tasks,
            open_gate_bound: self.open_gate_bound,
            open_research: self.open_research,
            gate_wip,
            gate_wip_limit: self.gate_wip_limit,
            gate_wip_headroom: headroom(self.gate_wip_limit, gate_wip),
            idle: self.idle,
        }
    }
}

/// How much more work fits under `limit`; `u32::MAX` when there is none.
fn headroom(limit: u32, wip: u32) -> u32 {
    if limit == u32::MAX { u32::MAX } else { limit.saturating_sub(wip) }
}

/// Whether the agent would be live idle ([`live_idle_agent`]) if a worker had room for it.
fn idle_unplaced(a: &AgentRow, busy: &HashSet<String>) -> bool {
    a.state == AgentState::Idle
        && a.task_id.is_none()
        && !busy.contains(&a.id)
        && !a.is_retired()
        && a.worker_id.is_none()
}

/// Whether something holds the ready task `t` back now, which is then counted.
fn is_blocked(c: &mut ClusterFlow, t: &TaskRow, occ: &Occupancy<'_>, working: &HashSet<String>) -> bool {
    let why = if working.contains(&t.id) {
        &mut c.blocked_working
    } else if t.data.repair_pending {
        &mut c.repair_pending
    } else {
        let blockers = occ.blockers(t);
        if blockers.is_empty() {
            return false;
        }
        blocked_by(c, &blockers)
    };
    add_one(why);
    add_one(&mut c.blocked);
    true
}

/// The count of those that leases like `blockers` hold back.
fn blocked_by<'c>(c: &'c mut ClusterFlow, blockers: &[BlockerRef<'_>]) -> &'c mut u32 {
    let any = |of: fn(TaskState) -> bool| blockers.iter().any(|b| of(b.holder.state));
    if any(|s| s == TaskState::Paused) {
        &mut c.blocked_paused
    } else if any(|s| matches!(s, TaskState::Gate | TaskState::SentBack)) {
        &mut c.blocked_gate
    } else {
        name_holders(&mut c.actionable_holders, blockers);
        &mut c.blocked_lease
    }
}

/// Adds the running holders that are not named yet.
fn name_holders(named: &mut Vec<FlowHolder>, blockers: &[BlockerRef<'_>]) {
    for b in blockers {
        if b.holder.state != TaskState::Running || named.iter().any(|h| h.task == b.holder.id) {
            continue;
        }
        named.push(FlowHolder {
            task: b.holder.id.clone(),
            state: b.holder.state,
            owner: b.holder.owner.clone(),
            lease_rev: b.holder.data.lease_rev,
            scopes: b.scopes.clone(),
        });
    }
}

/// How much more build work the gate has room for, as ready tasks are handed out one by one.
struct GateRoom {
    wip: u32,
    limit: u32,
    /// When the gate WIP is already full, no ready build task is dispatchable now; otherwise
    /// ready tasks stay runnable for demand purposes while `deferred_gate` records the ones a
    /// dispatch pass would defer past the WIP headroom.
    full_now: bool,
}

impl GateRoom {
    fn is_full(&self) -> bool {
        self.wip >= self.limit
    }

    /// Counts a ready task that nothing blocks.
    fn hand_out(&mut self, c: &mut ClusterFlow, t: &TaskRow) {
        if gate_bound(t) && self.full_now {
            add_one(&mut c.deferred_gate);
            return;
        }
        add_one(&mut c.runnable);
        if priority_rank(&t.priority) <= 1 || urgent(t) {
            add_one(&mut c.urgent);
        }
        if !gate_bound(t) {
            return;
        }
        if self.is_full() {
            add_one(&mut c.deferred_gate);
        } else {
            add_one(&mut self.wip);
        }
    }
}

/// Whether all that the waiting task `t` still waits for is under way.
fn is_ready_soon(t: &TaskRow, states: &HashMap<&str, TaskState>) -> bool {
    let known = t.deps.iter().filter_map(|d| states.get(d.as_str()).copied());
    let mut unfinished = known.filter(|s| !matches!(s, TaskState::Merged | TaskState::Replaced)).peekable();
    unfinished.peek().is_some() && unfinished.all(under_way)
}

/// Mirrors `dispatch::priority_of` only for ordering the snapshot's ready projection.
fn priority_rank(name: &str) -> u8 {
    match name.trim().to_ascii_lowercase().as_str() {
        "control" | "p0" => 0,
        "path" | "critical" | "high" | "p1" => 1,
        "improve" | "low" | "p3" => 3,
        _ => 2,
    }
}
