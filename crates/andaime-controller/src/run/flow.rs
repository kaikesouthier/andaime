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

use super::lease::Occupancy;
use super::plan::CONTROL_CLUSTER;
use super::{Cluster, RunSettings};
use crate::config::MAX_GATE_PARALLELISM;
use crate::overview::IDLE_NO_WORK;
use andaime_agent::Role;
use andaime_store::{AgentRow, AgentState, GateRow, GateState, LeasePolicy, RecoveryLimits, TaskRow, TaskState};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Default maximum open gate entries (queued + checking); 0 means `max(2, 2 * parallelism)`.
pub const DEFAULT_GATE_QUEUE_LIMIT: u32 = 0;
/// Default maximum build tasks in `Running + Gate + SentBack`; 0 means `queue_limit + parallelism`, and the
/// project's builders on top.
pub const DEFAULT_GATE_WIP_LIMIT: u32 = 0;
/// Default per-cluster WIP cap per configured agent (`Ready + Running + Gate + SentBack`); 0 off.
pub const DEFAULT_CLUSTER_WIP_PER_AGENT: u32 = 2;
/// Default most tasks one feeder Fill request asks for.
pub const DEFAULT_PLAN_FILL_MAX_TASKS: usize = 8;
/// Default `path`/`normal` quota per Fill request; the rest default to `improve`.
pub const DEFAULT_PLAN_FILL_NON_IMPROVE: usize = 2;
/// Default base cooldown per cluster after a Fill request, in milliseconds.
pub const DEFAULT_PLAN_FILL_COOLDOWN_MS: i64 = 300_000;
/// Default ceiling of the no-op backoff, in milliseconds: thirty minutes.
pub const DEFAULT_PLAN_FILL_MAX_COOLDOWN_MS: i64 = 30 * 60 * 1_000;
/// Default Fill request budget of one cluster per rolling hour; 0 disables feeder fills.
pub const DEFAULT_PLAN_FILL_REQUESTS_PER_HOUR: u32 = 12;
/// Default number of pending (waiting) plan requests.
pub const DEFAULT_PLAN_QUEUE_MAX: usize = 4;
/// Default concurrent planner sessions (capped by [`super::plan::MAX_PLANNERS`]).
pub const DEFAULT_PLAN_MAX_PLANNERS: usize = 2;
/// Default planner session turn ceiling (never above the run's `max_turns`).
pub const DEFAULT_PLAN_MAX_TURNS: u32 = 40;
/// How long a queued Fill or Unblock request stays valid, in milliseconds.
pub const DEFAULT_PLAN_FILL_EXPIRES_MS: i64 = 10 * 60 * 1_000;
/// Default gate stall alert threshold, in milliseconds.
pub const DEFAULT_GATE_STALL_MS: i64 = 20 * 60 * 1_000;
/// Default target gate wait before the gate counts as saturated, in milliseconds.
pub const DEFAULT_TARGET_GATE_WAIT_MS: i64 = 30 * 60 * 1_000;
/// Default extra WIP allowed for repair/replacement batches; 0 means `max(2, parallelism)`.
pub const DEFAULT_REPAIR_HEADROOM: u32 = 0;
/// Default bounded automatic reissues/repairs per task/lineage before escalation.
pub const DEFAULT_MAX_REISSUES_PER_LINEAGE: u32 = 2;
/// Default delay before a paused task is eligible for automatic recovery, in milliseconds.
pub const DEFAULT_PAUSED_REPAIR_AFTER_MS: i64 = 30_000;

/// The flow-control knobs. Defaults are stable constants until the configuration exposes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowLimits {
    /// `gate_parallelism` from the run settings (1 to [`MAX_GATE_PARALLELISM`]).
    pub gate_parallelism: u32,
    /// Maximum open gate entries (`queued + checking`); 0 = automatic.
    pub gate_queue_limit: u32,
    /// Maximum build tasks in `Running + Gate + SentBack`; 0 = automatic.
    pub gate_wip_limit: u32,
    /// The project's builders, those that the pool may add too: without a `gate_wip_limit` all of them may
    /// be at work while the gate's queue is full.
    pub builders: u32,
    /// Extra WIP allowed for a split/reissue/repair batch that adds more ready work than it
    /// frees; 0 means `max(2, gate_parallelism)`.
    pub repair_headroom: u32,
    /// Per-cluster `Ready + Running + Gate + SentBack` cap per configured agent; 0 disables.
    pub cluster_wip_per_agent: u32,
    /// Most tasks one feeder Fill request asks for.
    pub plan_fill_max_tasks: usize,
    /// Most `path`/`normal` tasks one Fill request may add.
    pub plan_fill_non_improve: usize,
    /// Base per-cluster cooldown after a request, in milliseconds.
    pub plan_fill_cooldown_ms: i64,
    /// Maximum no-op backoff cooldown, in milliseconds.
    pub plan_fill_max_cooldown_ms: i64,
    /// Fill requests one cluster may make per rolling hour; 0 disables them.
    pub plan_fill_requests_per_hour: u32,
    /// Most plan requests that may wait at once.
    pub plan_queue_max: usize,
    /// Most concurrent planner sessions.
    pub plan_max_planners: usize,
    /// Planner session turn ceiling (clamped by the run's `max_turns`).
    pub plan_max_turns: u32,
    /// How long a queued Fill or Unblock request stays valid, in milliseconds.
    pub plan_fill_expires_ms: i64,
    /// Gate stall alert threshold, in milliseconds.
    pub gate_stall_ms: i64,
    /// Target gate wait before saturation, in milliseconds.
    pub target_gate_wait_ms: i64,
    /// Most bounded automatic reissues/repair requests per task/lineage before escalation.
    pub max_reissues_per_lineage: u32,
    /// How long a paused task waits before automatic recovery touches it, in milliseconds.
    pub paused_repair_after_ms: i64,
}

impl Default for FlowLimits {
    fn default() -> Self {
        Self {
            gate_parallelism: 1,
            gate_queue_limit: DEFAULT_GATE_QUEUE_LIMIT,
            gate_wip_limit: DEFAULT_GATE_WIP_LIMIT,
            builders: 0,
            repair_headroom: DEFAULT_REPAIR_HEADROOM,
            cluster_wip_per_agent: DEFAULT_CLUSTER_WIP_PER_AGENT,
            plan_fill_max_tasks: DEFAULT_PLAN_FILL_MAX_TASKS,
            plan_fill_non_improve: DEFAULT_PLAN_FILL_NON_IMPROVE,
            plan_fill_cooldown_ms: DEFAULT_PLAN_FILL_COOLDOWN_MS,
            plan_fill_max_cooldown_ms: DEFAULT_PLAN_FILL_MAX_COOLDOWN_MS,
            plan_fill_requests_per_hour: DEFAULT_PLAN_FILL_REQUESTS_PER_HOUR,
            plan_queue_max: DEFAULT_PLAN_QUEUE_MAX,
            plan_max_planners: DEFAULT_PLAN_MAX_PLANNERS,
            plan_max_turns: DEFAULT_PLAN_MAX_TURNS,
            plan_fill_expires_ms: DEFAULT_PLAN_FILL_EXPIRES_MS,
            gate_stall_ms: DEFAULT_GATE_STALL_MS,
            target_gate_wait_ms: DEFAULT_TARGET_GATE_WAIT_MS,
            max_reissues_per_lineage: DEFAULT_MAX_REISSUES_PER_LINEAGE,
            paused_repair_after_ms: DEFAULT_PAUSED_REPAIR_AFTER_MS,
        }
    }
}

impl FlowLimits {
    /// The limits for a run, deriving what exists in [`RunSettings`] today. This is the single
    /// wiring point for the new `[project]` knobs: once they are on `RunSettings`, copy them here.
    #[must_use]
    pub fn for_settings(settings: &RunSettings) -> Self {
        let f = settings.flow;
        Self {
            gate_parallelism: settings.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM),
            gate_queue_limit: f.gate_queue_limit,
            gate_wip_limit: f.gate_wip_limit,
            builders: builders(settings),
            repair_headroom: f.repair_headroom,
            cluster_wip_per_agent: f.cluster_wip_per_agent,
            plan_fill_max_tasks: f.plan_fill_max_tasks.max(1),
            plan_fill_non_improve: f.plan_fill_non_improve,
            plan_fill_cooldown_ms: f.plan_fill_cooldown_ms.max(0),
            plan_fill_max_cooldown_ms: f.plan_fill_max_cooldown_ms.max(f.plan_fill_cooldown_ms.max(0)),
            plan_fill_requests_per_hour: f.plan_fill_requests_per_hour,
            plan_queue_max: f.plan_queue_max.max(1),
            plan_max_planners: f.plan_max_planners.clamp(1, 8),
            plan_max_turns: f.plan_max_turns.max(1),
            plan_fill_expires_ms: f.plan_fill_expires_ms.max(1_000),
            gate_stall_ms: f.gate_stall_ms.max(1_000),
            target_gate_wait_ms: f.target_gate_wait_ms.max(1_000),
            max_reissues_per_lineage: f.max_reissues_per_lineage,
            paused_repair_after_ms: f.paused_repair_after_ms.max(1_000),
        }
    }

    /// The effective maximum number of open gate entries (queued + checking).
    #[must_use]
    pub fn queue_limit(&self) -> u32 {
        if self.gate_queue_limit > 0 {
            self.gate_queue_limit
        } else {
            (self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM)).saturating_mul(2).max(2)
        }
    }

    /// The effective maximum number of build tasks in `Running + Gate + SentBack`.
    #[must_use]
    pub fn wip_limit(&self) -> u32 {
        if self.gate_wip_limit > 0 {
            self.gate_wip_limit
        } else {
            let gate = self.queue_limit().saturating_add(self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM));
            gate.saturating_add(self.builders)
        }
    }

    /// Extra WIP allowed for a split/reissue/repair batch; `max(2, parallelism)` when unset.
    #[must_use]
    pub fn repair_headroom(&self) -> u32 {
        if self.repair_headroom > 0 {
            self.repair_headroom
        } else {
            self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM).max(2)
        }
    }

    /// The bounded paused-task recovery limits derived from these flow knobs.
    #[must_use]
    pub fn recovery_limits(&self) -> RecoveryLimits {
        RecoveryLimits {
            max_reissues_per_lineage: self.max_reissues_per_lineage,
            paused_retry_after_ms: self.paused_repair_after_ms,
        }
    }

    /// The per-cluster WIP cap for a cluster with `configured_agents` configured agents.
    /// `u32::MAX` when the cap is disabled (the knob is 0) or no agents are configured.
    #[must_use]
    pub fn cluster_wip_limit(&self, configured_agents: u32) -> u32 {
        if self.cluster_wip_per_agent == 0 || configured_agents == 0 {
            u32::MAX
        } else {
            configured_agents.saturating_mul(self.cluster_wip_per_agent)
        }
    }

    /// The planner session turn ceiling, never above `settings_max_turns`.
    #[must_use]
    pub fn planner_turns(&self, settings_max_turns: u32) -> u32 {
        let cap = if self.plan_max_turns == 0 { u32::MAX } else { self.plan_max_turns };
        settings_max_turns.max(1).min(cap)
    }

    /// The maximum concurrent planner sessions, clamped to `1..=MAX_PLANNERS`.
    #[must_use]
    pub fn max_planners(&self) -> usize {
        self.plan_max_planners.clamp(1, super::plan::MAX_PLANNERS)
    }
}

/// The agents of `settings` that build, with those the pool may add.
fn builders(settings: &RunSettings) -> u32 {
    let extra = if settings.pool.autoscale { settings.pool.max_extra } else { 0 };
    settings.clusters.iter().filter(|c| c.role == Role::Builder).map(|c| c.agents).fold(extra, u32::saturating_add)
}

/// Research ends with notes and merges directly; every other kind passes through the build gate.
#[must_use]
pub fn gate_bound(task: &TaskRow) -> bool {
    task.kind != "research"
}

/// Whether the gate takes no new build work now: as many build tasks run, are in it or were sent
/// back as may, or its queue (`in_gate` entries) is at its limit. Builders then idle by design.
#[must_use]
pub(crate) fn gate_is_full(tasks: &[TaskRow], in_gate: usize, limits: &FlowLimits) -> bool {
    let holds =
        |t: &&TaskRow| gate_bound(t) && matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::SentBack);
    let at = |n: usize, limit: u32| u32::try_from(n).unwrap_or(u32::MAX) >= limit;
    at(tasks.iter().filter(holds).count(), limits.wip_limit()) || at(in_gate, limits.queue_limit())
}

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
        Role::Overseer => "overseer",
        Role::Desk => "desk",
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

/// The gate's queue, throughput and saturation state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GatePressure {
    pub queued: u32,
    pub checking: u32,
    /// Active gate entries (`queued + checking`).
    pub queue: u32,
    pub queue_limit: u32,
    pub queue_headroom: u32,
    pub parallelism: u32,
    /// Build tasks in `Running + Gate + SentBack`.
    pub wip: u32,
    pub wip_limit: u32,
    pub wip_headroom: u32,
    /// Longest wait of an active entry, from `entered_at` to now, in milliseconds.
    pub oldest_wait_ms: i64,
    /// EWMA of recent terminal gate round times (started/entered to done), in milliseconds.
    pub ewma_round_ms: i64,
    /// Estimated wait for the current queue, in milliseconds.
    pub eta_ms: i64,
    pub merged_15m: u32,
    pub merged_60m: u32,
    pub sent_back_60m: u32,
    /// Queue at its limit, WIP at its cap, or ETA past the target wait.
    pub saturated: bool,
    /// Gate has entries but none finishing within the stall threshold.
    pub stalled: bool,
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
        let mut clusters: BTreeMap<String, ClusterFlow> = BTreeMap::new();
        for c in configured {
            if c.id == CONTROL_CLUSTER {
                continue;
            }
            clusters.insert(
                c.id.clone(),
                ClusterFlow {
                    cluster: c.id.clone(),
                    role: c.role.clone(),
                    configured: c.agents,
                    wip_limit: limits.cluster_wip_limit(c.agents),
                    wip_headroom: limits.cluster_wip_limit(c.agents),
                    ..ClusterFlow::default()
                },
            );
        }
        let ensure = |clusters: &mut BTreeMap<String, ClusterFlow>, id: &str, role: Option<&str>| {
            if id == CONTROL_CLUSTER {
                return;
            }
            clusters.entry(id.to_owned()).or_insert_with(|| ClusterFlow {
                cluster: id.to_owned(),
                role: role.unwrap_or_default().to_owned(),
                wip_limit: u32::MAX,
                wip_headroom: u32::MAX,
                ..ClusterFlow::default()
            });
            if let (Some(role), Some(c)) = (role, clusters.get_mut(id))
                && c.role.is_empty()
            {
                c.role = role.to_owned();
            }
        };
        let pinned: HashSet<&str> =
            tasks.iter().filter(|t| t.state == TaskState::SentBack).filter_map(|t| t.owner.as_deref()).collect();
        let mut idle_total = 0u32;
        for a in agents {
            if a.cluster == CONTROL_CLUSTER {
                continue;
            }
            ensure(&mut clusters, &a.cluster, Some(&a.role));
            let Some(c) = clusters.get_mut(&a.cluster) else { continue };
            if !a.is_retired() {
                c.agents = c.agents.saturating_add(1);
            }
            if live_idle_agent(a, busy) {
                c.idle = c.idle.saturating_add(1);
                idle_total = idle_total.saturating_add(1);
                if pinned.contains(a.id.as_str()) {
                    c.idle_pinned = c.idle_pinned.saturating_add(1);
                }
            } else if a.state == AgentState::Idle
                && a.task_id.is_none()
                && !busy.contains(&a.id)
                && !a.is_retired()
                && a.worker_id.is_none()
            {
                c.idle_unplaced = c.idle_unplaced.saturating_add(1);
            }
        }
        for t in tasks {
            ensure(&mut clusters, &t.cluster, None);
        }

        let occ = Occupancy::of(tasks, agents, working, policy);
        let wip_limit = limits.wip_limit();
        let initial_gate_wip = u32::try_from(
            tasks
                .iter()
                .filter(|t| {
                    gate_bound(t) && matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::SentBack)
                })
                .count(),
        )
        .unwrap_or(u32::MAX);
        let mut simulated_gate_wip = initial_gate_wip;
        // When the gate WIP is already full, no ready build task is dispatchable now; otherwise
        // ready tasks stay runnable for demand purposes while `deferred_gate` records the ones a
        // dispatch pass would defer past the WIP headroom.
        let gate_full_now = initial_gate_wip >= wip_limit;

        // Classify ready tasks in dispatch order so the gate WIP projection matches `assign`.
        let mut ready: Vec<&TaskRow> = tasks.iter().filter(|t| t.state == TaskState::Ready).collect();
        ready.sort_by_key(|t| (priority_rank(&t.priority), t.seq));
        for t in ready {
            let Some(c) = clusters.get_mut(&t.cluster) else { continue };
            c.ready = c.ready.saturating_add(1);
            if working.contains(&t.id) {
                c.blocked = c.blocked.saturating_add(1);
                c.blocked_working = c.blocked_working.saturating_add(1);
                continue;
            }
            if t.data.repair_pending {
                c.blocked = c.blocked.saturating_add(1);
                c.repair_pending = c.repair_pending.saturating_add(1);
                continue;
            }
            let blockers = occ.blockers(t);
            if blockers.iter().any(|b| b.holder.state == TaskState::Paused) {
                c.blocked = c.blocked.saturating_add(1);
                c.blocked_paused = c.blocked_paused.saturating_add(1);
                continue;
            }
            if blockers.iter().any(|b| matches!(b.holder.state, TaskState::Gate | TaskState::SentBack)) {
                c.blocked = c.blocked.saturating_add(1);
                c.blocked_gate = c.blocked_gate.saturating_add(1);
                continue;
            }
            if !blockers.is_empty() {
                c.blocked = c.blocked.saturating_add(1);
                c.blocked_lease = c.blocked_lease.saturating_add(1);
                for b in &blockers {
                    if b.holder.state != TaskState::Running
                        || c.actionable_holders.iter().any(|h| h.task == b.holder.id)
                    {
                        continue;
                    }
                    c.actionable_holders.push(FlowHolder {
                        task: b.holder.id.clone(),
                        state: b.holder.state,
                        owner: b.holder.owner.clone(),
                        lease_rev: b.holder.data.lease_rev,
                        scopes: b.scopes.clone(),
                    });
                }
                continue;
            }
            if gate_bound(t) && gate_full_now {
                c.deferred_gate = c.deferred_gate.saturating_add(1);
                continue;
            }
            c.runnable = c.runnable.saturating_add(1);
            if gate_bound(t) {
                if simulated_gate_wip >= wip_limit {
                    c.deferred_gate = c.deferred_gate.saturating_add(1);
                } else {
                    simulated_gate_wip = simulated_gate_wip.saturating_add(1);
                }
            }
        }

        let state_by_id: HashMap<&str, TaskState> = tasks.iter().map(|t| (t.id.as_str(), t.state)).collect();
        let (mut open_tasks, mut open_gate_bound, mut open_research) = (0u32, 0u32, 0u32);
        for t in tasks {
            let Some(c) = clusters.get_mut(&t.cluster) else { continue };
            let is_gate_bound = gate_bound(t);
            match t.state {
                TaskState::Ready => {}
                TaskState::Running => c.running = c.running.saturating_add(1),
                TaskState::Gate => c.gate = c.gate.saturating_add(1),
                TaskState::SentBack => c.sent_back = c.sent_back.saturating_add(1),
                TaskState::Waiting => {
                    c.waiting = c.waiting.saturating_add(1);
                    let unfinished: Vec<TaskState> = t
                        .deps
                        .iter()
                        .filter_map(|d| state_by_id.get(d.as_str()).copied())
                        .filter(|s| !matches!(s, TaskState::Merged | TaskState::Replaced))
                        .collect();
                    if !unfinished.is_empty()
                        && unfinished
                            .iter()
                            .all(|s| matches!(s, TaskState::Running | TaskState::Gate | TaskState::SentBack))
                    {
                        c.waiting_soon = c.waiting_soon.saturating_add(1);
                    }
                }
                TaskState::Paused => c.paused = c.paused.saturating_add(1),
                TaskState::Merged => {
                    c.merged = c.merged.saturating_add(1);
                    continue;
                }
                TaskState::Replaced => continue,
            }
            if matches!(t.state, TaskState::Ready | TaskState::Running | TaskState::Gate | TaskState::SentBack) {
                c.wip = c.wip.saturating_add(1);
            }
            c.open_tasks = c.open_tasks.saturating_add(1);
            if is_gate_bound {
                c.open_gate_bound = c.open_gate_bound.saturating_add(1);
            } else {
                c.open_research = c.open_research.saturating_add(1);
            }
            open_tasks = open_tasks.saturating_add(1);
            if is_gate_bound {
                open_gate_bound = open_gate_bound.saturating_add(1);
            } else {
                open_research = open_research.saturating_add(1);
            }
        }
        for c in clusters.values_mut() {
            c.pending_agent_work = c.ready.saturating_add(c.sent_back).saturating_add(c.waiting_soon);
            if c.wip_limit == u32::MAX {
                c.wip_headroom = u32::MAX;
            } else {
                c.wip_headroom = c.wip_limit.saturating_sub(c.wip);
            }
        }

        let gate = gate_pressure(tasks, gate_rows, limits, initial_gate_wip, now);
        let gate_wip = gate.wip;
        let gate_wip_headroom = if wip_limit == u32::MAX { u32::MAX } else { wip_limit.saturating_sub(gate_wip) };
        Self {
            clusters,
            gate,
            open_tasks,
            open_gate_bound,
            open_research,
            gate_wip,
            gate_wip_limit: wip_limit,
            gate_wip_headroom,
            idle: idle_total,
        }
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

/// Mirrors `dispatch::priority_of` only for ordering the snapshot's ready projection.
fn priority_rank(name: &str) -> u8 {
    match name.trim().to_ascii_lowercase().as_str() {
        "control" | "p0" => 0,
        "path" | "critical" | "high" | "p1" => 1,
        "improve" | "low" | "p3" => 3,
        _ => 2,
    }
}

fn gate_pressure(tasks: &[TaskRow], gate_rows: &[GateRow], limits: &FlowLimits, wip: u32, now: i64) -> GatePressure {
    let parallelism = limits.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM);
    let queue_limit = limits.queue_limit();
    let wip_limit = limits.wip_limit();
    let mut queued = gate_rows.iter().filter(|g| g.state == GateState::Queued).count();
    let checking = gate_rows.iter().filter(|g| g.state == GateState::Checking).count();
    let mut queue = queued + checking;
    if queue == 0 {
        // A snapshot built with task rows only (tests, or a race before gate rows show up).
        let gate_tasks = tasks.iter().filter(|t| t.state == TaskState::Gate).count();
        if gate_tasks > 0 {
            queued = gate_tasks;
            queue = gate_tasks;
        }
    }
    let active: Vec<&GateRow> =
        gate_rows.iter().filter(|g| matches!(g.state, GateState::Queued | GateState::Checking)).collect();
    let oldest_wait_ms = active.iter().map(|g| now.saturating_sub(g.entered_at).max(0)).max().unwrap_or(0);
    let mut rounds: Vec<(i64, i64, i64)> = gate_rows
        .iter()
        .filter(|g| matches!(g.state, GateState::Merged | GateState::SentBack))
        .filter_map(|g| {
            let done = g.done_at?;
            let start = g.started_at.unwrap_or(g.entered_at);
            Some((done, g.id, done.saturating_sub(start).max(0)))
        })
        .collect();
    rounds.sort_by_key(|(done, id, _)| (*done, *id));
    let mut ewma_round_ms = 0i64;
    for (_, _, dur) in &rounds {
        ewma_round_ms =
            if ewma_round_ms == 0 { *dur } else { (dur.saturating_add(ewma_round_ms.saturating_mul(3))) / 4 };
    }
    let queue_u32 = u32::try_from(queue).unwrap_or(u32::MAX);
    let eta_ms = if ewma_round_ms > 0 && queue > 0 {
        let batches = (i64::try_from(queue).unwrap_or(i64::MAX) + i64::from(parallelism) - 1) / i64::from(parallelism);
        batches.saturating_mul(ewma_round_ms)
    } else {
        0
    };
    let mut merged_15m = 0u32;
    let mut merged_60m = 0u32;
    let mut sent_back_60m = 0u32;
    let last_done = rounds.last().map(|(done, _, _)| *done);
    for g in gate_rows {
        let Some(done) = g.done_at else { continue };
        let age = now.saturating_sub(done);
        if g.state == GateState::Merged {
            if age <= 15 * 60_000 {
                merged_15m = merged_15m.saturating_add(1);
            }
            if age <= 60 * 60_000 {
                merged_60m = merged_60m.saturating_add(1);
            }
        } else if g.state == GateState::SentBack && age <= 60 * 60_000 {
            sent_back_60m = sent_back_60m.saturating_add(1);
        }
    }
    let queue_headroom = queue_limit.saturating_sub(queue_u32);
    let wip_headroom = wip_limit.saturating_sub(wip);
    let saturated = queue_u32 >= queue_limit
        || wip >= wip_limit
        || (limits.target_gate_wait_ms > 0 && eta_ms >= limits.target_gate_wait_ms);
    let stalled = queue > 0
        && (oldest_wait_ms >= limits.gate_stall_ms
            || last_done.is_some_and(|d| now.saturating_sub(d) >= limits.gate_stall_ms));
    GatePressure {
        queued: u32::try_from(queued).unwrap_or(u32::MAX),
        checking: u32::try_from(checking).unwrap_or(u32::MAX),
        queue: queue_u32,
        queue_limit,
        queue_headroom,
        parallelism,
        wip,
        wip_limit,
        wip_headroom,
        oldest_wait_ms,
        ewma_round_ms,
        eta_ms,
        merged_15m,
        merged_60m,
        sent_back_60m,
        saturated,
        stalled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{AgentOrigin, GateRow, TaskData};
    use serde_json::json;

    fn task(id: &str, state: TaskState, kind: &str, cluster: &str) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: cluster.into(),
            title: id.into(),
            kind: kind.into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData { files: vec![format!("{id}.rs")], done_test: "true".into(), ..TaskData::default() },
        }
    }

    fn agent(id: &str, cluster: &str, state: AgentState, worker: Option<&str>) -> AgentRow {
        AgentRow {
            id: id.into(),
            run_id: 1,
            cluster: cluster.into(),
            role: if cluster.contains("research") { "researcher".into() } else { "builder".into() },
            state,
            updated_at: 0,
            worker_id: worker.map(str::to_owned),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: AgentOrigin::Configured,
        }
    }

    fn config(id: &str, role: &str, agents: u32) -> FlowClusterConfig {
        FlowClusterConfig { id: id.into(), role: role.into(), agents }
    }

    /// Seen live: thirty goals could be built, and the gate's limit of twelve let twelve begin. Later
    /// again, in projects whose first wave had been begun by hand: only those with `wave_tasks` were free.
    #[tokio::test]
    async fn all_builders_may_be_at_work_beside_the_gate() {
        let kit = crate::run::plan::testkit::Kit::new().await;
        let mut settings = (*kit.ctx.settings).clone();
        settings.clusters.iter_mut().for_each(|c| c.agents = 30);
        let limit = |settings: &RunSettings| FlowLimits::for_settings(settings).wip_limit();
        settings.pool.autoscale = false;
        let gate = FlowLimits { builders: 0, ..FlowLimits::for_settings(&settings) }.wip_limit();
        for wave_tasks in [0, 20] {
            settings.flow.wave_tasks = wave_tasks;
            settings.pool.max_extra = 8;
            settings.pool.autoscale = false;
            assert_eq!(limit(&settings), gate + 30, "those that look things up fill no gate");
            settings.pool.autoscale = true;
            assert_eq!(limit(&settings), gate + 38);
        }
        settings.flow.gate_wip_limit = 7;
        assert_eq!(limit(&settings), 7, "what the owner says holds");
    }

    fn snap(tasks: &[TaskRow], agents: &[AgentRow]) -> FlowSnapshot {
        let limits = FlowLimits { gate_wip_limit: 10, ..FlowLimits::default() };
        FlowSnapshot::snapshot(
            tasks,
            agents,
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
            &limits,
            &[],
            &[config("build", "builder", 2), config("research", "researcher", 1)],
            1_000_000,
        )
    }

    #[test]
    fn gate_bound_excludes_research() {
        assert!(gate_bound(&task("T-1", TaskState::Ready, "build", "build")));
        assert!(!gate_bound(&task("T-2", TaskState::Ready, "research", "research")));
        assert!(is_research_role("researcher") && is_research_role("Research") && !is_research_role("builder"));
    }

    #[test]
    fn merged_tasks_are_set_from_their_count_and_only_for_known_clusters() {
        let limits = FlowLimits::default();
        let core = FlowClusterConfig { id: "core".into(), role: "builder".into(), agents: 2 };
        let none = HashSet::new();
        let mut snap =
            FlowSnapshot::snapshot(&[], &[], &none, &none, LeasePolicy::Legacy, &limits, &[], &[core], 1_000);
        snap.set_merged(&[("core".into(), 7), ("gone".into(), 3)]);
        assert_eq!(snap.clusters.values().map(|c| (c.cluster.as_str(), c.merged)).collect::<Vec<_>>(), [("core", 7)]);
    }

    #[test]
    fn snapshot_counts_every_state_including_gate_sent_back_paused_and_waiting() {
        let mut running = task("T-2", TaskState::Running, "build", "build");
        running.owner = Some("builder-01".into());
        running.data.files = vec!["run-2.rs".into()];
        let gate = task("T-3", TaskState::Gate, "build", "build");
        let sent_back = task("T-4", TaskState::SentBack, "build", "build");
        let paused = task("T-5", TaskState::Paused, "build", "build");
        let mut waiting = task("T-6", TaskState::Waiting, "build", "build");
        waiting.deps = vec!["T-2".into(), "T-3".into()];
        let mut waiting_ready_dep = task("T-7", TaskState::Waiting, "build", "build");
        waiting_ready_dep.deps = vec!["T-8".into()];
        let ready = task("T-8", TaskState::Ready, "build", "build");
        let research = task("T-9", TaskState::Ready, "research", "research");
        let merged = task("T-10", TaskState::Merged, "build", "build");
        let replaced = task("T-11", TaskState::Replaced, "build", "build");
        let sent_owner = agent("builder-02", "build", AgentState::Idle, Some("w-1"));
        let agents = vec![
            agent("builder-01", "build", AgentState::Tool, Some("w-1")),
            sent_owner,
            agent("research-01", "research", AgentState::Idle, Some("w-1")),
        ];
        let mut rows = vec![
            task("T-1", TaskState::Ready, "build", "build"),
            running,
            gate,
            sent_back,
            paused,
            waiting,
            waiting_ready_dep,
            ready,
            research,
            merged,
            replaced,
        ];
        rows[3].owner = Some("builder-02".into());
        let s = snap(&rows, &agents);
        let b = &s.clusters["build"];
        assert_eq!(b.ready, 2, "T-1 and T-8");
        assert_eq!(b.runnable, 2);
        assert_eq!(b.running, 1);
        assert_eq!(b.gate, 1);
        assert_eq!(b.sent_back, 1);
        assert_eq!(b.paused, 1);
        assert_eq!(b.waiting, 2);
        assert_eq!(b.waiting_soon, 1, "T-6 waits on T-2 running and T-3 in the gate");
        assert_eq!(b.merged, 1);
        assert_eq!(b.wip, 5, "T-1, T-8 ready + T-2 running + T-3 gate + T-4 sent back");
        assert_eq!(b.open_tasks, 8);
        assert_eq!(b.open_gate_bound, 8);
        assert_eq!(b.idle, 1, "builder-01 runs T-2; builder-02 is pinned idle; research-01 is in research");
        assert_eq!(b.idle_pinned, 1);
        assert_eq!(s.clusters["research"].open_research, 1);
        assert_eq!(s.clusters["research"].runnable, 1);
        assert_eq!(s.gate_wip, 3, "T-2 running + T-3 gate + T-4 sent back");
        assert_eq!(s.gate_wip_limit, 10);
    }

    fn with_files(mut t: TaskRow, files: &[&str]) -> TaskRow {
        t.data.files = files.iter().map(|f| (*f).to_owned()).collect();
        t
    }

    #[test]
    fn ready_tasks_separate_lease_gate_paused_working_and_gate_wip_deferral() {
        let holder_gate = with_files(task("G", TaskState::Gate, "build", "build"), &["shared.rs"]);
        let mut holder_running = with_files(task("R", TaskState::Running, "build", "build"), &["run.rs"]);
        holder_running.owner = Some("builder-01".into());
        let holder_paused = with_files(task("P", TaskState::Paused, "build", "build"), &["paused.rs"]);
        let ready_gate = with_files(task("A", TaskState::Ready, "build", "build"), &["shared.rs"]);
        let ready_lease = with_files(task("B", TaskState::Ready, "build", "build"), &["run.rs"]);
        let ready_paused = with_files(task("C", TaskState::Ready, "build", "build"), &["paused.rs"]);
        let working = with_files(task("D", TaskState::Ready, "build", "build"), &["work.rs"]);
        let deferred = task("E", TaskState::Ready, "build", "build");
        let agents = vec![agent("builder-01", "build", AgentState::Idle, Some("w-1"))];
        // holder_paused only holds if a live session still works on it.
        let working_set: HashSet<String> = ["D".to_owned(), "P".to_owned()].into_iter().collect();
        let limits = FlowLimits { gate_wip_limit: 2, ..FlowLimits::default() };
        let s = FlowSnapshot::snapshot(
            &[holder_gate, holder_running, holder_paused, ready_gate, ready_lease, ready_paused, working, deferred],
            &agents,
            &working_set,
            &HashSet::new(),
            LeasePolicy::Legacy,
            &limits,
            &[],
            &[config("build", "builder", 1)],
            1_000_000,
        );
        let b = &s.clusters["build"];
        assert_eq!((b.blocked_gate, b.blocked_lease, b.blocked_paused, b.blocked_working), (1, 1, 1, 1));
        assert_eq!(b.blocked, 4);
        assert_eq!(b.runnable, 0, "gate WIP is already 2/2 (running + gate)");
        assert_eq!(b.deferred_gate, 1);
        assert_eq!(b.actionable_holders.len(), 1);
        assert_eq!(b.actionable_holders[0].task, "R");
        assert_eq!(b.actionable_holders[0].state, TaskState::Running);
        assert_eq!(b.actionable_holders[0].lease_rev, 0);
        // Research is never gate-deferred.
        let research = task("T-R", TaskState::Ready, "research", "research");
        let s = FlowSnapshot::snapshot(
            &[with_files(task("G", TaskState::Gate, "build", "build"), &["shared.rs"]), research],
            &agents,
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
            &limits,
            &[],
            &[config("build", "builder", 1), config("research", "researcher", 1)],
            1_000_000,
        );
        assert_eq!(s.clusters["research"].runnable, 1);
    }

    #[test]
    fn live_idle_excludes_busy_task_holding_retired_unplaced_and_paused_agents() {
        let busy: HashSet<String> = ["busy".to_owned()].into();
        assert!(live_idle_agent(&agent("ok", "build", AgentState::Idle, Some("w-1")), &busy));
        assert!(!live_idle_agent(&agent("busy", "build", AgentState::Idle, Some("w-1")), &busy));
        assert!(!live_idle_agent(&agent("unplaced", "build", AgentState::Idle, None), &busy));
        assert!(!live_idle_agent(&agent("paused", "build", AgentState::Paused, Some("w-1")), &busy));
        let mut holding = agent("holding", "build", AgentState::Idle, Some("w-1"));
        holding.task_id = Some("T-1".into());
        assert!(!live_idle_agent(&holding, &busy));
        let mut retired = agent("retired", "build", AgentState::Stopped, Some("w-1"));
        retired.origin = AgentOrigin::Extra;
        retired.paused_reason = andaime_store::POOL_RETIRED_REASON.into();
        assert!(!live_idle_agent(&retired, &busy));
    }

    fn gate_row(id: i64, state: GateState, entered_at: i64, started_at: Option<i64>, done_at: Option<i64>) -> GateRow {
        GateRow {
            id,
            run_id: 1,
            task_id: format!("T-{id}"),
            entered_at,
            started_at,
            done_at,
            state,
            checks: Vec::new(),
            reason: String::new(),
            commit_sha: None,
            checks_commit_sha: None,
            checks_tree_sha: None,
        }
    }

    #[test]
    fn gate_pressure_reports_queue_eta_ewma_and_saturation() {
        let now = 10_000_000;
        let rows = vec![
            gate_row(1, GateState::Merged, now - 600_000, Some(now - 590_000), Some(now - 60_000)),
            gate_row(2, GateState::Checking, now - 300_000, None, None),
            gate_row(3, GateState::Queued, now - 100_000, None, None),
        ];
        let limits = FlowLimits::default();
        let s = FlowSnapshot::snapshot(
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
            &limits,
            &rows,
            &[],
            now,
        );
        let g = &s.gate;
        assert_eq!((g.queued, g.checking, g.queue), (1, 1, 2));
        assert_eq!((g.queue_limit, g.queue_headroom), (2, 0));
        assert_eq!(g.oldest_wait_ms, 300_000);
        assert_eq!(g.ewma_round_ms, 530_000, "the one merged round took 530s");
        assert_eq!(g.eta_ms, 1_060_000, "2 entries / 1 parallelism * 530s");
        assert!(g.saturated, "queue at its limit");
        assert_eq!((g.merged_15m, g.merged_60m), (1, 1));
        assert!(!g.stalled);

        // No terminal history: ETA is zero and the queue limit still decides saturation.
        let only_waiting = &rows[1..];
        let s = FlowSnapshot::snapshot(
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
            &limits,
            only_waiting,
            &[],
            now,
        );
        assert_eq!(s.gate.ewma_round_ms, 0);
        assert_eq!(s.gate.eta_ms, 0);
        assert!(s.gate.saturated, "queue 2/2");
        let quiet = FlowSnapshot::snapshot(
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
            &limits,
            &[],
            &[],
            now,
        );
        assert!(!quiet.gate.saturated);
        assert_eq!(quiet.gate.queue_limit, 2);
        assert_eq!(quiet.gate.wip_limit, 3);
    }

    #[test]
    fn repair_headroom_recovery_limits_and_repair_pending_flow() {
        let limits = FlowLimits::default();
        assert_eq!(limits.repair_headroom(), 2, "default repair headroom is max(2, parallelism)");
        assert_eq!(limits.recovery_limits().max_reissues_per_lineage, 2);
        assert_eq!(limits.recovery_limits().paused_retry_after_ms, 30_000);
        let parallel = FlowLimits { gate_parallelism: 4, ..FlowLimits::default() };
        assert_eq!(parallel.repair_headroom(), 4);
        let explicit = FlowLimits { repair_headroom: 7, max_reissues_per_lineage: 5, ..FlowLimits::default() };
        assert_eq!(explicit.repair_headroom(), 7);
        assert_eq!(explicit.recovery_limits().max_reissues_per_lineage, 5);
        let mut pending = task("T-1", TaskState::Ready, "build", "build");
        pending.data.repair_pending = true;
        let ready = task("T-2", TaskState::Ready, "build", "build");
        let s = snap(&[pending, ready], &[agent("builder-01", "build", AgentState::Idle, Some("w-1"))]);
        let b = &s.clusters["build"];
        assert_eq!((b.ready, b.runnable, b.blocked, b.repair_pending), (2, 1, 1, 1));
        assert!(b.blocked_working == 0);
    }

    #[test]
    fn cluster_wip_cap_and_limits_derive_from_parallelism() {
        let limits = FlowLimits::default();
        assert_eq!((limits.queue_limit(), limits.wip_limit()), (2, 3));
        assert_eq!(limits.cluster_wip_limit(2), 4);
        assert_eq!(limits.cluster_wip_limit(0), u32::MAX, "no configured agents: cap disabled");
        let parallel = FlowLimits { gate_parallelism: 4, ..FlowLimits::default() };
        assert_eq!((parallel.queue_limit(), parallel.wip_limit()), (8, 12));
        let explicit =
            FlowLimits { gate_parallelism: 2, gate_queue_limit: 5, gate_wip_limit: 9, ..FlowLimits::default() };
        assert_eq!((explicit.queue_limit(), explicit.wip_limit()), (5, 9));
        let off = FlowLimits { cluster_wip_per_agent: 0, ..FlowLimits::default() };
        assert_eq!(off.cluster_wip_limit(5), u32::MAX);
        assert_eq!(limits.planner_turns(200), 40);
        assert_eq!(limits.planner_turns(12), 12);
    }
}
