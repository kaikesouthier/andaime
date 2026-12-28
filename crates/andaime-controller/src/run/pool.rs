//! The elastic worker pool: reassigning idle agents between clusters when one cluster has no
//! work and another has more runnable ready tasks than idle agents, and (when
//! `pool_autoscale` is on) adding or re-activating extras in configured clusters and retiring
//! idle extras after a quiet period.
//!
//! With autoscale off, the total stays exactly the sum of the clusters' configured `agents`, the
//! user's budget. Only an agent that is idle, holds no task, runs no session and is not held by
//! the owner moves. Control agents are never part of the pool, and an agent whose cluster needs
//! a sandbox no online worker can run does not move there. The move updates the agent's cluster
//! and role row, removes its old sandbox and, when its worker cannot run the target cluster's
//! sandbox, unplaces it so [`Supervisor::place`] puts it on a fitting worker. The next session
//! reads the agent's row and so gets the target cluster's playbook, role, tools and network
//! profile.
//!
//! With `pool_autoscale`, total agents = configured floor + active extras. Configured and
//! owner-created rows are never retired; only `extra` rows can retire, and only when idle,
//! taskless, unheld and without an open session. Rows are never deleted: retirement stops the
//! row with `pool: retired` so sessions and exec ids stay attached, and re-activation reuses it.
//!
//! Rebalancing is opt-in (`[project] rebalance_agents = true`) and runs every
//! `rebalance_every_secs`. That interval is also the cooldown after a rebalance that moved
//! agents, so work shifting between clusters does not thrash the pool. Each rebalance records an
//! [`Level::Info`] event naming the agents and clusters involved.

use super::api::CLUSTER_PAUSED;
use super::flow::{FlowLimits, FlowSnapshot, configured_clusters};
use super::plan::CONTROL_CLUSTER;
use super::scale::{ExtraAgent, ScaleDecision, ScaleState, ScaleView, WorkerHeadroom, plan_scale};
use super::supervisor::{Supervisor, SupervisorError};
use super::{Capacity, ModelRole, RunCtx};
use andaime_store::{AgentOrigin, AgentRow, AgentState, Level, NewEvent, StoreError, TaskState};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The kind of the store event a rebalance records.
pub const POOL_EVENT_KIND: &str = "pool";

/// What went wrong in a rebalance pass.
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
}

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

/// One extra agent created by the scaler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreatedExtra {
    pub agent: String,
    pub cluster: String,
}

/// What one scale evaluation did, with its per-cluster decisions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScaleOutcome {
    pub reactivated: Vec<super::scale::Reactivation>,
    pub created: Vec<CreatedExtra>,
    pub retired: Vec<super::scale::Retirement>,
    pub decisions: Vec<ScaleDecision>,
}

/// What one rebalance pass did and what it saw when it decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebalanceOutcome {
    pub moves: Vec<Move>,
    pub snapshot: PoolSnapshot,
    /// `None` when autoscale is off or the scale cooldown is not due.
    pub scale: Option<ScaleOutcome>,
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

/// The pool balancer of one run. Cheap to clone.
#[derive(Clone)]
pub struct PoolBalancer {
    ctx: RunCtx,
    supervisor: Supervisor,
    every: Duration,
    last_move: std::sync::Arc<Mutex<Option<Instant>>>,
    rebalance: bool,
    state: std::sync::Arc<Mutex<ScaleState>>,
}

impl PoolBalancer {
    /// A balancer for `ctx` moving agents through `supervisor`, looking every `every` (also the
    /// cooldown after a rebalance moved agents). Direct `pass_at` calls move by default.
    #[must_use]
    pub fn new(ctx: RunCtx, supervisor: Supervisor, every: Duration) -> Self {
        Self {
            ctx,
            supervisor,
            every,
            last_move: std::sync::Arc::new(Mutex::new(None)),
            rebalance: true,
            state: std::sync::Arc::new(Mutex::new(ScaleState::default())),
        }
    }

    /// Whether this balancer also moves idle agents between clusters (`rebalance_agents`).
    #[must_use]
    pub fn with_rebalance(mut self, enabled: bool) -> Self {
        self.rebalance = enabled;
        self
    }

    /// The balancing interval (and cooldown after a move).
    #[must_use]
    pub fn every(&self) -> Duration {
        self.every
    }

    /// The run's clusters' capacity and demand now.
    ///
    /// # Errors
    /// The store failed.
    pub async fn snapshot(&self) -> Result<PoolSnapshot, StoreError> {
        Ok(self.gather().await?.snapshot)
    }

    /// One rebalance pass at the current time.
    ///
    /// # Errors
    /// The store failed or an agent's worker sandbox could not be updated.
    pub async fn pass(&self) -> Result<RebalanceOutcome, PoolError> {
        self.pass_at(Instant::now()).await
    }

    /// One rebalance pass at `now`: takes the supervisor's lease gate (so a dispatch claim, a
    /// move, and a scale action never interleave), checks the cooldowns, plans and applies moves,
    /// then (with `pool_autoscale` due) evaluates and applies scale actions.
    ///
    /// # Errors
    /// The store failed or an agent's worker sandbox could not be updated.
    pub async fn pass_at(&self, now: Instant) -> Result<RebalanceOutcome, PoolError> {
        let ctx = &self.ctx;
        if Self::run_inactive(ctx).await {
            self.reset_quiet_since();
            return Ok(Self::inactive_outcome(ctx.run_id));
        }
        let gate = self.supervisor.lease_gate();
        let _holding = gate.lock().await;
        if Self::run_inactive(ctx).await {
            self.reset_quiet_since();
            return Ok(Self::inactive_outcome(ctx.run_id));
        }
        let gathered = self.gather().await?;
        let cooling = {
            let last = *self.last_move.lock().unwrap_or_else(PoisonError::into_inner);
            last.is_some_and(|at| now.saturating_duration_since(at) < self.every)
        };
        let planned = if !self.rebalance || cooling {
            Vec::new()
        } else {
            plan_moves(&gathered.snapshot.clusters, &gathered.movable)
        };
        let mut moves = Vec::new();
        for m in planned {
            let Some(agent) = gathered.agents.get(&m.agent) else { continue };
            let Some(cluster) = ctx.settings.clusters.iter().find(|c| c.id == m.to) else { continue };
            if self.supervisor.reassign_idle(agent, cluster).await? {
                moves.push(m);
            }
        }
        if !moves.is_empty() {
            *self.last_move.lock().unwrap_or_else(PoisonError::into_inner) = Some(now);
        }
        let after_moves = if moves.is_empty() { gathered } else { self.gather().await? };
        let mut snapshot = after_moves.snapshot.clone();
        let mut scale = None;
        let mut turn = None;
        let pool = ctx.settings.pool;
        if pool.autoscale {
            let due = {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.last_scale.is_none_or(|after| now.saturating_duration_since(after) >= pool.scale_every)
            };
            if due {
                turn = Some(ctx.hub.scaling().await);
                // Read what may fail before advancing the cooldown: headroom reads, the pure
                // plan, and the store actions. `last_scale` moves only after they succeed.
                let headrooms = self.supervisor.cluster_headrooms(&ctx.settings.clusters).await?;
                let capacity = ctx.models.capacity(ModelRole::Worker);
                let runs = self.supervisor.runs_at_work().await?;
                let view = ScaleView {
                    clusters: after_moves.snapshot.clusters.clone(),
                    extras: after_moves.extras.clone(),
                    cluster_paused: after_moves.cluster_paused.clone(),
                    worker_headroom: headrooms.clone(),
                    capacity: capacity.clone(),
                    active_worker_agents: ctx.store.active_worker_agents(&runs).await?,
                    at_work: ctx.store.agents_at_work(&runs).await?,
                    base_total: after_moves.base_total,
                    gate_saturated: after_moves.gate_saturated,
                    light: self.light(),
                    now_ms: andaime_store::now_ms(),
                };
                let plan = {
                    let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    plan_scale(&view, &pool, now, &mut state)
                };
                tracing::debug!(
                    decisions = ?plan.decisions,
                    provider_streams = capacity.streams,
                    provider_in_use = capacity.in_use,
                    provider_waiting = capacity.waiting,
                    provider_longest_wait_ms = capacity.longest_wait_ms,
                    "pool scale evaluation"
                );
                let mut outcome = ScaleOutcome { decisions: plan.decisions, ..ScaleOutcome::default() };
                for r in plan.reactivate {
                    let Some(cluster) = ctx.settings.clusters.iter().find(|c| c.id == r.cluster) else { continue };
                    if self.supervisor.reactivate_extra(&r.agent, cluster).await? {
                        outcome.reactivated.push(r);
                    }
                }
                for c in plan.create {
                    let Some(cluster) = ctx.settings.clusters.iter().find(|cl| cl.id == c.cluster) else { continue };
                    if let Some(agent) = self.supervisor.create_extra(cluster, pool.max_extra).await? {
                        outcome.created.push(CreatedExtra { agent, cluster: c.cluster });
                    }
                }
                for r in plan.retire {
                    if self.supervisor.retire_extra(&r.agent).await? {
                        outcome.retired.push(r);
                    }
                }
                let acted =
                    !outcome.reactivated.is_empty() || !outcome.created.is_empty() || !outcome.retired.is_empty();
                if acted {
                    // Re-gather after applying so the event and returned snapshot report the
                    // post-action counts and rows, not the pre-action view.
                    snapshot = self.gather().await?.snapshot;
                    self.record_scale(&outcome, &snapshot, &capacity, &headrooms).await;
                }
                self.state.lock().unwrap_or_else(PoisonError::into_inner).last_scale = Some(now);
                scale = Some(outcome);
            }
        }
        let scaled =
            scale.as_ref().is_some_and(|s| !s.reactivated.is_empty() || !s.created.is_empty() || !s.retired.is_empty());
        if !moves.is_empty() || scaled {
            if let Err(e) = self.supervisor.place().await {
                tracing::warn!(error = %e, "could not place the agents after a pool pass");
            }
            drop(turn);
            if !moves.is_empty() {
                self.record(&moves, &snapshot).await;
            }
        }
        Ok(RebalanceOutcome { moves, snapshot, scale })
    }

    /// Runs until the run shuts down: one pass every `every` (or `pool_scale_every` when that is
    /// shorter and autoscale is on).
    pub async fn run(self) {
        let pool = self.ctx.settings.pool;
        let every = if pool.autoscale { self.every.min(pool.scale_every) } else { self.every };
        let every = if every.is_zero() { Duration::from_secs(1) } else { every };
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = self.ctx.shutdown.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(e) = self.pass().await {
                        tracing::warn!(error = %e, "a pool rebalance pass failed");
                    }
                }
            }
        }
    }

    fn inactive_outcome(run_id: i64) -> RebalanceOutcome {
        RebalanceOutcome {
            moves: Vec::new(),
            snapshot: PoolSnapshot { run_id, clusters: Vec::new(), extras: 0, retired_extras: 0, owner_agents: 0 },
            scale: None,
        }
    }

    fn reset_quiet_since(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).quiet_since.clear();
    }

    async fn run_inactive(ctx: &RunCtx) -> bool {
        match ctx.store.run_by_id(ctx.run_id).await {
            Ok(run) => run.is_some_and(|r| r.paused || r.is_done()),
            Err(e) => {
                tracing::warn!(error = %e, "could not read whether the run is active for rebalancing");
                true
            }
        }
    }

    /// The clusters whose agents build nothing.
    fn light(&self) -> BTreeSet<String> {
        self.ctx.settings.clusters.iter().filter(|c| c.is_light()).map(|c| c.id.clone()).collect()
    }

    async fn gather(&self) -> Result<Gathered, StoreError> {
        let ctx = &self.ctx;
        let agents = ctx.store.agents(ctx.run_id).await?;
        // Demand is open work only; a dependency that is not among them is done.
        let tasks = ctx.store.open_tasks(ctx.run_id).await?;
        let gate_rows = ctx.store.gate_rows(ctx.run_id, 200).await.unwrap_or_default();
        let busy = self.supervisor.running();
        let working = self.supervisor.working_on();
        let paused: HashSet<&str> = agents
            .iter()
            .filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped))
            .map(|a| a.id.as_str())
            .collect();
        let pinned: HashSet<&str> =
            tasks.iter().filter(|t| t.state == TaskState::SentBack).filter_map(|t| t.owner.as_deref()).collect();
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
        let mut clusters: BTreeMap<String, ClusterDemand> = ctx
            .settings
            .clusters
            .iter()
            .filter(|c| c.id != CONTROL_CLUSTER)
            .map(|c| {
                let demand = ClusterDemand {
                    cluster: c.id.clone(),
                    configured: c.agents,
                    agents: 0,
                    idle: 0,
                    movable: 0,
                    ready: 0,
                    runnable: 0,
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
                };
                (c.id.clone(), demand)
            })
            .collect();
        let mut movable: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut rows: HashMap<String, AgentRow> = HashMap::new();
        let mut extras = Vec::new();
        let mut cluster_paused = BTreeSet::new();
        let (mut extras_active, mut retired_extras, mut owner_agents) = (0u32, 0u32, 0u32);
        for agent in &agents {
            rows.insert(agent.id.clone(), agent.clone());
            if agent.state == AgentState::Paused && agent.paused_reason == CLUSTER_PAUSED {
                cluster_paused.insert(agent.cluster.clone());
            }
            match agent.origin {
                AgentOrigin::Extra => {
                    if agent.is_retired() {
                        retired_extras = retired_extras.saturating_add(1);
                    } else {
                        extras_active = extras_active.saturating_add(1);
                    }
                }
                AgentOrigin::Owner => owner_agents = owner_agents.saturating_add(1),
                AgentOrigin::Configured => {}
            }
            // The pool's idle predicate: idle, taskless, no session, not held, not retired
            // (pinned and unplaced idle agents are counted, with their own fields below).
            let idle = agent.state == AgentState::Idle
                && agent.task_id.is_none()
                && !busy.contains(&agent.id)
                && !paused.contains(agent.id.as_str())
                && !agent.is_retired();
            if agent.origin == AgentOrigin::Extra {
                extras.push(ExtraAgent {
                    id: agent.id.clone(),
                    cluster: agent.cluster.clone(),
                    retired: agent.is_retired(),
                    idle,
                    pinned: pinned.contains(agent.id.as_str()),
                    updated_at: agent.updated_at,
                });
            }
            let Some(demand) = clusters.get_mut(&agent.cluster) else { continue };
            demand.agents = demand.agents.saturating_add(1);
            if agent.origin == AgentOrigin::Extra {
                if agent.is_retired() {
                    demand.retired = demand.retired.saturating_add(1);
                } else {
                    demand.extras = demand.extras.saturating_add(1);
                }
            }
            if idle {
                demand.idle = demand.idle.saturating_add(1);
                if agent.worker_id.is_none() {
                    demand.idle_unplaced = demand.idle_unplaced.saturating_add(1);
                }
                if pinned.contains(agent.id.as_str()) {
                    demand.idle_pinned = demand.idle_pinned.saturating_add(1);
                }
                if demand.configured > 0 && !pinned.contains(agent.id.as_str()) {
                    demand.movable = demand.movable.saturating_add(1);
                    movable.entry(agent.cluster.clone()).or_default().push(agent.id.clone());
                }
            }
        }
        extras.sort_by(|a, b| a.id.cmp(&b.id));
        // Fill every task-derived field from the shared flow snapshot so a cluster whose work is
        // in the gate, sent back, waiting on the gate or deferred by the gate WIP cap is demand.
        for demand in clusters.values_mut() {
            let Some(c) = flow.clusters.get(&demand.cluster) else { continue };
            demand.ready = c.ready;
            demand.runnable = c.runnable;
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
        let base_total = ctx
            .settings
            .clusters
            .iter()
            .filter(|c| c.id != CONTROL_CLUSTER)
            .fold(0u32, |total, c| total.saturating_add(c.agents));
        let gate_saturated = flow.gate.saturated;
        let snapshot = PoolSnapshot {
            run_id: ctx.run_id,
            clusters: ctx.settings.clusters.iter().filter_map(|c| clusters.remove(&c.id)).collect(),
            extras: extras_active,
            retired_extras,
            owner_agents,
        };
        Ok(Gathered { agents: rows, movable, snapshot, extras, cluster_paused, base_total, gate_saturated })
    }

    async fn record(&self, moves: &[Move], snapshot: &PoolSnapshot) {
        let ctx = &self.ctx;
        let mut pairs: BTreeMap<(&str, &str), u32> = BTreeMap::new();
        for m in moves {
            *pairs.entry((m.from.as_str(), m.to.as_str())).or_default() += 1;
        }
        let counts = pairs.iter().map(|((from, to), n)| format!("{n} {from} → {to}")).collect::<Vec<_>>().join(", ");
        let title = format!("Pool rebalanced: {} idle agent(s): {counts}", moves.len());
        let moved = moves.iter().map(|m| format!("{} {}→{}", m.agent, m.from, m.to)).collect::<Vec<_>>().join(", ");
        let detail = format!(
            "Moved {moved}; {} active agents ({} configured, {} extra rows: {} active, {} retired; {} owner-created). \
             Clusters: {}",
            snapshot.active_agents(),
            snapshot.configured_total(),
            snapshot.extras.saturating_add(snapshot.retired_extras),
            snapshot.extras,
            snapshot.retired_extras,
            snapshot.owner_agents,
            snapshot
                .clusters
                .iter()
                .map(|c| format!(
                    "{} idle {}/movable {}/runnable {}/ready {}",
                    c.cluster, c.idle, c.movable, c.runnable, c.ready
                ))
                .collect::<Vec<_>>()
                .join("; ")
        );
        tracing::info!(
            moved = %moved,
            active = snapshot.active_agents(),
            configured = snapshot.configured_total(),
            extras = snapshot.extras,
            retired = snapshot.retired_extras,
            "pool rebalanced"
        );
        let event = NewEvent {
            level: Level::Info,
            kind: POOL_EVENT_KIND,
            subject: ctx.settings.project.clone(),
            title,
            detail,
            link: "agents",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record the pool rebalance event");
        }
    }

    async fn record_scale(
        &self,
        outcome: &ScaleOutcome,
        snapshot: &PoolSnapshot,
        capacity: &Capacity,
        headroom: &WorkerHeadroom,
    ) {
        let up: Vec<String> = outcome
            .reactivated
            .iter()
            .map(|r| format!("re-activated {} in {}", r.agent, r.cluster))
            .chain(outcome.created.iter().map(|c| format!("created {} in {}", c.agent, c.cluster)))
            .collect();
        let down: Vec<String> =
            outcome.retired.iter().map(|r| format!("retired {} in {}", r.agent, r.cluster)).collect();
        let decisions = outcome
            .decisions
            .iter()
            .map(|d| format!("{} {} {} ({})", d.cluster, d.direction, d.count, d.reason))
            .collect::<Vec<_>>()
            .join("; ");
        let light = self.light();
        let clusters = snapshot
            .clusters
            .iter()
            .map(|c| {
                format!(
                    "{} agents {}/active {} (configured {}, extras {} active, {} retired) idle {}/runnable {}/ready {} \
                     headroom {}",
                    c.cluster,
                    c.agents,
                    c.agents.saturating_sub(c.retired),
                    c.configured,
                    c.extras,
                    c.retired,
                    c.idle,
                    c.runnable,
                    c.ready,
                    headroom.room_for(&c.cluster, light.contains(&c.cluster)),
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let base = format!(
            "{} active agents ({} configured, {} extra rows: {} active, {} retired; {} owner-created). \
             Provider: streams {}/{} in use, {} waiting, longest wait {} ms. Clusters: {clusters}. Decisions: {decisions}",
            snapshot.active_agents(),
            snapshot.configured_total(),
            snapshot.extras.saturating_add(snapshot.retired_extras),
            snapshot.extras,
            snapshot.retired_extras,
            snapshot.owner_agents,
            capacity.in_use,
            capacity.streams,
            capacity.waiting,
            capacity.longest_wait_ms,
        );
        if !up.is_empty() {
            let title = format!("Pool scaled up: {} agent(s): {}", up.len(), up.join(", "));
            tracing::info!(agents = %up.join(", "), "pool scaled up");
            self.record_pool_event(title, format!("{}. {base}", up.join(", "))).await;
        }
        if !down.is_empty() {
            let title = format!("Pool scaled down: {} agent(s) retired", down.len());
            tracing::info!(agents = %down.join(", "), "pool scaled down");
            self.record_pool_event(title, format!("{}. {base}", down.join(", "))).await;
        }
    }

    async fn record_pool_event(&self, title: String, detail: String) {
        let ctx = &self.ctx;
        let event = NewEvent {
            level: Level::Info,
            kind: POOL_EVENT_KIND,
            subject: ctx.settings.project.clone(),
            title,
            detail,
            link: "agents",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record a pool event");
        }
    }
}

struct Gathered {
    agents: HashMap<String, AgentRow>,
    movable: BTreeMap<String, Vec<String>>,
    snapshot: PoolSnapshot,
    extras: Vec<ExtraAgent>,
    cluster_paused: BTreeSet<String>,
    base_total: u32,
    gate_saturated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demand(cluster: &str, configured: u32, movable: u32, runnable: u32) -> ClusterDemand {
        ClusterDemand {
            cluster: cluster.into(),
            configured,
            agents: configured,
            idle: movable,
            movable,
            ready: runnable,
            runnable,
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

    fn movable(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries.iter().map(|(c, ids)| ((*c).to_owned(), ids.iter().map(|id| (*id).to_owned()).collect())).collect()
    }

    #[test]
    fn planning_moves_only_surplus_idle_agents_to_shortage_and_keeps_the_total() {
        let clusters = [demand("research", 4, 4, 0), demand("build", 1, 1, 3), demand("audit", 2, 2, 2)];
        let pools = movable(&[
            ("research", &["research-01", "research-02", "research-03", "research-04"]),
            ("build", &["builder-01"]),
            ("audit", &["auditor-01", "auditor-02"]),
        ]);
        let moves = plan_moves(&clusters, &pools);
        let pairs: Vec<(&str, &str, &str)> =
            moves.iter().map(|m| (m.agent.as_str(), m.from.as_str(), m.to.as_str())).collect();
        assert_eq!(pairs.len(), 2, "build is short 2 agents: {pairs:?}");
        assert!(pairs.iter().all(|(_, from, to)| *from == "research" && *to == "build"), "{pairs:?}");
        assert!(pairs.iter().all(|(agent, ..)| *agent != "builder-01" && *agent != "auditor-01"));
        assert_eq!(moves.len(), 2, "no more than the shortage moves");
    }

    #[test]
    fn planning_leaves_balanced_clusters_and_zero_agent_clusters_alone() {
        let clusters = [demand("a", 2, 2, 2), demand("b", 2, 0, 0), demand("off", 0, 0, 5)];
        let pools = movable(&[("a", &["a-1", "a-2"]), ("b", &[]), ("off", &[])]);
        assert!(plan_moves(&clusters, &pools).is_empty());
        // A disabled cluster (agents = 0) neither gives nor receives capacity.
        let clusters = [demand("a", 2, 2, 0), demand("off", 0, 0, 3)];
        let pools = movable(&[("a", &["a-1", "a-2"]), ("off", &[])]);
        assert!(plan_moves(&clusters, &pools).is_empty());
    }

    #[test]
    fn planning_takes_from_the_largest_surplus_and_gives_to_the_largest_shortage() {
        let clusters =
            [demand("small", 2, 2, 1), demand("large", 3, 3, 0), demand("urgent", 1, 1, 4), demand("needy", 1, 0, 1)];
        let pools = movable(&[
            ("small", &["s-1", "s-2"]),
            ("large", &["l-1", "l-2", "l-3"]),
            ("urgent", &["u-1"]),
            ("needy", &[]),
        ]);
        let moves = plan_moves(&clusters, &pools);
        let to_urgent = moves.iter().filter(|m| m.to == "urgent").count();
        let to_needy = moves.iter().filter(|m| m.to == "needy").count();
        assert_eq!((to_urgent, to_needy), (3, 1), "{moves:?}");
        let large_moved = moves.iter().filter(|m| m.from == "large").count();
        assert_eq!(large_moved, 3, "the largest surplus gives first");
    }

    #[test]
    fn snapshot_totals_separate_rows_active_agents_and_the_configured_floor() {
        let mut build = demand("build", 2, 2, 0);
        build.agents = 4;
        build.retired = 1;
        build.extras = 1;
        let snapshot = PoolSnapshot {
            run_id: 1,
            clusters: vec![build, demand("research", 1, 1, 0)],
            extras: 1,
            retired_extras: 1,
            owner_agents: 2,
        };
        assert_eq!(snapshot.total_agents(), 5, "rows include retired extras");
        assert_eq!(snapshot.active_agents(), 4, "rows minus retired extras");
        assert_eq!(snapshot.configured_total(), 3, "the configured floor");
    }

    #[test]
    fn gate_backed_waiting_and_gate_blocked_clusters_are_not_donors() {
        // All work in the gate: reserved agents keep the cluster from donating anyone.
        let mut gated = demand("gated", 4, 4, 0);
        gated.ready = 0;
        gated.gate = 4;
        gated.gate_bound = 4;
        // Ready tasks blocked by gate holders: ready is still pending work, so no donation.
        let mut blocked = demand("blocked", 4, 4, 0);
        blocked.ready = 4;
        blocked.blocked = 4;
        // Waiting soon on gate work: both waiting agents are reserved.
        let mut waiting = demand("waiting", 4, 2, 0);
        waiting.waiting = 2;
        waiting.waiting_soon = 2;
        // One ready task with 4 idle: only the surplus beyond its pending/gate work may move.
        let mut surplus = demand("surplus", 4, 4, 1);
        surplus.ready = 1;
        let needy = demand("needy", 1, 1, 6);
        let pools = movable(&[
            ("gated", &["g-1", "g-2", "g-3", "g-4"]),
            ("blocked", &["b-1", "b-2", "b-3", "b-4"]),
            ("waiting", &["w-1", "w-2"]),
            ("surplus", &["s-1", "s-2", "s-3", "s-4"]),
            ("needy", &["n-1"]),
        ]);
        let moves = plan_moves(&[gated, blocked, waiting, surplus, needy], &pools);
        // needy has runnable 6, idle 1 -> shortage 5; surplus can give 3, nobody else gives any.
        assert_eq!(moves.len(), 3, "{moves:?}");
        assert!(moves.iter().all(|m| m.from == "surplus" && m.to == "needy"), "{moves:?}");
    }

    #[test]
    fn receiver_shortage_counts_pinned_idle_agents_and_deferred_gate_tasks() {
        // Two runnable tasks, one idle agent pinned to a sent-back task: only one more is needed.
        let receiver = demand("build", 2, 1, 2);
        let donor = demand("research", 4, 4, 0);
        let pools = movable(&[("research", &["r-1", "r-2", "r-3", "r-4"]), ("build", &[])]);
        let moves = plan_moves(&[receiver, donor.clone()], &pools);
        assert_eq!(moves.len(), 1, "one pinned idle agent already counts toward the receiver's idle: {moves:?}");

        // All ready work deferred by the gate WIP cap: runnable stays 0, so no one moves in.
        let mut deferred = demand("build", 1, 0, 0);
        deferred.ready = 3;
        deferred.deferred_gate = 3;
        let moves = plan_moves(&[deferred, donor], &pools);
        assert!(moves.is_empty(), "{moves:?}");
    }

    #[test]
    fn far_future_waiting_backlog_does_not_strand_a_runnable_receiver() {
        // Mirrors the live pool: `research` has runnable tasks and no agents while `arch` holds
        // every idle agent and also a large waiting backlog. Waiting tasks must not reserve
        // agents, or the receiver stays starved forever.
        let mut research = demand("research", 48, 0, 18);
        research.agents = 0;
        let mut arch = demand("arch", 48, 57, 23);
        arch.agents = 57;
        arch.sent_back = 2;
        arch.waiting = 37;
        arch.waiting_soon = 5;
        let ids: Vec<String> = (1..=57).map(|i| format!("arch-{i:02}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let pools = movable(&[("research", &[]), ("arch", &refs)]);
        let moves = plan_moves(&[research, arch], &pools);
        // arch keeps 23 ready + 2 sent back + 5 waiting soon = 30 and moves the 18 research needs.
        assert_eq!(moves.len(), 18, "{moves:?}");
        assert!(moves.iter().all(|m| m.from == "arch" && m.to == "research"), "{moves:?}");
    }

    #[test]
    fn donor_keeps_agents_for_immediate_and_gate_work_but_not_far_future_waiting() {
        let mut donor = demand("donor", 10, 10, 0);
        donor.ready = 2;
        donor.sent_back = 1;
        donor.waiting_soon = 3;
        donor.waiting = 100;
        donor.gate = 2;
        donor.gate_bound = 2;
        let receiver = demand("receiver", 4, 0, 9);
        let ids = ["d-1", "d-2", "d-3", "d-4", "d-5", "d-6", "d-7", "d-8", "d-9", "d-10"];
        let pools = movable(&[("donor", &ids), ("receiver", &[])]);
        let moves = plan_moves(&[donor, receiver], &pools);
        // Immediate work 2 + 1 + 3 plus gate 2 = 8 kept; only the 2 beyond that move.
        assert_eq!(moves.len(), 2, "{moves:?}");
        assert!(moves.iter().all(|m| m.from == "donor" && m.to == "receiver"), "{moves:?}");
    }

    #[test]
    fn waiting_donor_supplies_the_largest_shortage_first_across_clusters() {
        let mut donor = demand("donor", 6, 6, 0);
        donor.ready = 1;
        donor.waiting = 20;
        let steady = demand("steady", 2, 2, 2);
        let urgent = demand("urgent", 2, 0, 4);
        let needy = demand("needy", 2, 0, 2);
        let ids = ["d-1", "d-2", "d-3", "d-4", "d-5", "d-6"];
        let pools = movable(&[("donor", &ids), ("steady", &["s-1", "s-2"]), ("urgent", &[]), ("needy", &[])]);
        let moves = plan_moves(&[donor, steady, urgent, needy], &pools);
        // donor keeps 1 for its ready task -> 5 surplus; urgent needs 4, needy takes the last 1.
        assert_eq!(moves.iter().filter(|m| m.to == "urgent").count(), 4, "{moves:?}");
        assert_eq!(moves.iter().filter(|m| m.to == "needy").count(), 1, "{moves:?}");
        assert!(moves.iter().all(|m| m.from == "donor"), "{moves:?}");
    }

    #[test]
    fn waiting_work_becoming_ready_triggers_a_later_rebalance_without_thrashing() {
        let mut waiting_research = demand("research", 2, 0, 0);
        waiting_research.waiting = 2;
        let arch = demand("arch", 2, 2, 0);
        let pools = movable(&[("research", &[]), ("arch", &["a-1", "a-2"])]);
        // No runnable work yet: the waiting tasks do not pull agents from arch.
        assert!(plan_moves(&[waiting_research, arch.clone()], &pools).is_empty());

        // Research's waiting tasks become ready: arch donates both idle agents.
        let research = demand("research", 2, 0, 2);
        let moves = plan_moves(&[research, arch.clone()], &pools);
        assert_eq!(moves.len(), 2, "{moves:?}");
        assert!(moves.iter().all(|m| m.from == "arch" && m.to == "research"), "{moves:?}");

        // After the move both clusters have work covered: another pass moves nobody back.
        let moved_research = demand("research", 2, 2, 2);
        let moved_arch = demand("arch", 2, 0, 0);
        assert!(plan_moves(&[moved_research, moved_arch], &pools).is_empty());

        // Once research's work finishes and arch's waiting tasks turn ready, agents move back.
        let arch_ready = demand("arch", 2, 0, 2);
        let finished_research = demand("research", 2, 2, 0);
        let pools = movable(&[("research", &["a-1", "a-2"]), ("arch", &[])]);
        let moves = plan_moves(&[finished_research, arch_ready], &pools);
        assert_eq!(moves.len(), 2, "{moves:?}");
        assert!(moves.iter().all(|m| m.from == "research" && m.to == "arch"), "{moves:?}");
    }
}
