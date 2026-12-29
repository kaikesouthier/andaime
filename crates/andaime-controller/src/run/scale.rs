//! The dynamic pool planner: when a configured worker cluster needs extra agents, when a
//! retired extra can be re-activated instead of creating a row, and when idle extras may be
//! retired after a quiet period. Pure: no I/O, all times passed in.

use super::Capacity;
use super::pool::ClusterDemand;
use crate::run::plan::CONTROL_CLUSTER;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use up::Growth;

mod up;

/// The most extra rows one run may ever create.
pub const MAX_POOL_EXTRA: u32 = 256;
/// The most agents one cluster may add or retire in one pass.
pub const MAX_POOL_SCALE_STEP: u32 = 64;
pub const DEFAULT_POOL_MAX_EXTRA: u32 = 8;
pub const DEFAULT_POOL_MAX_EXTRA_PER_CLUSTER: u32 = 2;
pub const DEFAULT_POOL_SCALE_STEP: u32 = 1;
pub const DEFAULT_POOL_SCALE_EVERY_SECS: u32 = 30;
pub const DEFAULT_POOL_SCALE_DOWN_AFTER_SECS: u32 = 180;
pub const DEFAULT_POOL_MAX_QUEUE_WAIT_MS: u32 = 60_000;

/// The dynamic pool's limits. It adds nobody unless `autoscale` is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolSettings {
    /// Idle agents move to the clusters that have work (`rebalance_agents`).
    pub moves: bool,
    pub autoscale: bool,
    pub max_extra: u32,
    pub max_extra_per_cluster: u32,
    pub step: u32,
    pub scale_every: Duration,
    pub scale_down_after: Duration,
    pub max_queue_wait: Duration,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            moves: false,
            autoscale: false,
            max_extra: DEFAULT_POOL_MAX_EXTRA,
            max_extra_per_cluster: DEFAULT_POOL_MAX_EXTRA_PER_CLUSTER,
            step: DEFAULT_POOL_SCALE_STEP,
            scale_every: Duration::from_secs(u64::from(DEFAULT_POOL_SCALE_EVERY_SECS)),
            scale_down_after: Duration::from_secs(u64::from(DEFAULT_POOL_SCALE_DOWN_AFTER_SECS)),
            max_queue_wait: Duration::from_millis(u64::from(DEFAULT_POOL_MAX_QUEUE_WAIT_MS)),
        }
    }
}

/// One extra row of the run (active or retired), as the planner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraAgent {
    pub id: String,
    pub cluster: String,
    pub retired: bool,
    /// Idle now by the pool's rule: state Idle, no task, no live session, not held.
    pub idle: bool,
    /// Owner of a SentBack task (same `pinned` predicate as `pool.rs`).
    pub pinned: bool,
    /// Row update time (`agents.updated_at`), for the "touched within cooldown" guard.
    pub updated_at: i64,
}

/// So many agents that only read, look things up and write fit where one that builds does: a model
/// answers them nearly all the time, and what they run on a worker is short. They have this room beside
/// those that build, and only those with something to do take any of it.
pub const LIGHT_PER_ROOM: u32 = 4;

/// Free agent room per online worker and the workers that fit each configured cluster's
/// sandbox. Shared workers are accounted once: allocating room for one cluster debits the same
/// worker's room for every other cluster that fits it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkerHeadroom {
    /// Online, non-excluded worker id -> free agent room now (same accounting as `place`).
    pub rooms: BTreeMap<String, u32>,
    /// The same workers -> how many more agents that build nothing they can have ([`LIGHT_PER_ROOM`]).
    pub light_rooms: BTreeMap<String, u32>,
    /// The same workers -> how many of their places no command takes now, whoever sits there. Most agents wait for a
    /// model or for work, and those of all projects together sit on more places than there are.
    pub unused: BTreeMap<String, u32>,
    /// Configured cluster id -> worker ids (keys of `rooms`) that can run its sandbox.
    pub cluster_workers: BTreeMap<String, Vec<String>>,
}

impl WorkerHeadroom {
    /// The free room for `cluster` now, which builds nothing if it is `light`: the sum over the online
    /// workers that fit its sandbox.
    #[must_use]
    pub fn room_for(&self, cluster: &str, light: bool) -> u32 {
        let rooms = if light { &self.light_rooms } else { &self.rooms };
        self.cluster_workers.get(cluster).map_or(0, |workers| room_sum(rooms, workers))
    }
}

/// Everything the planner may read about the run at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScaleView {
    /// Configured worker clusters with demand from `pool::gather` (control excluded, configured=0 included).
    pub clusters: Vec<ClusterDemand>,
    pub extras: Vec<ExtraAgent>,
    /// Clusters where some agent is `Paused` with reason `CLUSTER_PAUSED` (owner paused the cluster).
    pub cluster_paused: BTreeSet<String>,
    /// Per-worker free room and per-cluster fitting workers; shared room is spent once.
    pub worker_headroom: WorkerHeadroom,
    /// `Models::capacity(ModelRole::Worker)`.
    pub capacity: Capacity,
    /// Non-control, non-retired rows of every run at work: they share the model's streams.
    pub active_worker_agents: u32,
    /// Those of them that have something to do: only they ask a model.
    pub at_work: u32,
    /// `sum(c.configured)` over configured worker clusters: the floor.
    pub base_total: u32,
    /// The gate is saturated (queue/WIP limit or ETA past target): do not scale up workers.
    pub gate_saturated: bool,
    /// The clusters whose agents build nothing: they have room of their own ([`LIGHT_PER_ROOM`]), and a
    /// full gate does not hold them up.
    pub light: BTreeSet<String>,
    pub now_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reactivation {
    pub agent: String,
    pub cluster: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Creation {
    pub cluster: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retirement {
    pub agent: String,
    pub cluster: String,
}

/// Per-cluster decision line for logs, events and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScaleDecision {
    pub cluster: String,
    /// `"up"` or `"down"`.
    pub direction: &'static str,
    /// Units the planner would add/retire; 0 when held.
    pub count: u32,
    /// `"shortage"`/`"urgent"`/`"hysteresis"` when count > 0, else the hold reason.
    pub reason: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScalePlan {
    pub reactivate: Vec<Reactivation>,
    pub create: Vec<Creation>,
    pub retire: Vec<Retirement>,
    pub decisions: Vec<ScaleDecision>,
}

/// Hysteresis memory; `last_scale` is owned by the runner (pool.rs).
#[derive(Clone, Debug, Default)]
pub struct ScaleState {
    pub last_scale: Option<Instant>,
    /// Per cluster: when it continuously had a structurally eligible idle extra and idle > runnable.
    pub quiet_since: BTreeMap<String, Instant>,
}

/// Decide this pass's scale actions. Pure: mutates only `state.quiet_since` and reads `view`,
/// `pool`, `now` and `view.now_ms`.
#[must_use]
pub fn plan_scale(view: &ScaleView, pool: &PoolSettings, now: Instant, state: &mut ScaleState) -> ScalePlan {
    let mut plan = ScalePlan::default();
    scale_up(view, pool, &mut plan);
    scale_down(view, pool, now, state, &mut plan);
    plan
}

fn scale_up(view: &ScaleView, pool: &PoolSettings, plan: &mut ScalePlan) {
    let mut growth = Growth::new(view, pool);
    for at in 0..view.clusters.len() {
        let decided = growth.grow(at, plan);
        plan.decisions.extend(decided);
    }
}

/// The remaining room across `workers`.
fn room_sum(rooms: &BTreeMap<String, u32>, workers: &[String]) -> u32 {
    workers.iter().fold(0u32, |total, w| total.saturating_add(rooms.get(w).copied().unwrap_or(0)))
}

fn scale_down(view: &ScaleView, pool: &PoolSettings, now: Instant, state: &mut ScaleState, plan: &mut ScalePlan) {
    let active_total = view
        .clusters
        .iter()
        .filter(|d| d.cluster != CONTROL_CLUSTER && d.configured > 0)
        .fold(0u32, |total, d| total.saturating_add(d.agents.saturating_sub(d.retired)));
    let mut remaining_active = active_total;
    let cooldown_ms = i64::try_from(pool.scale_every.as_millis()).unwrap_or(i64::MAX);
    for d in view.clusters.iter().filter(|d| d.cluster != CONTROL_CLUSTER && d.configured > 0) {
        let cluster = d.cluster.clone();
        if view.cluster_paused.contains(&cluster) {
            state.quiet_since.remove(&cluster);
            plan.decisions.push(ScaleDecision { cluster, direction: "down", count: 0, reason: "cluster_paused" });
            continue;
        }
        let mut structural: Vec<&ExtraAgent> =
            view.extras.iter().filter(|e| !e.retired && e.cluster == cluster && e.idle && !e.pinned).collect();
        structural.sort_by(|a, b| a.id.cmp(&b.id));
        // Retire only idle extras beyond all pending work. Work in the gate or waiting on
        // dependencies will need agents again soon: one extra stays for each piece of it, and with
        // none beyond those the quiet clock starts anew.
        let gate_work = d.gate.saturating_add(d.waiting);
        let pending = d.pending_agent_work();
        let extras = u32::try_from(structural.len()).unwrap_or(u32::MAX);
        let surplus = d.idle.saturating_sub(pending).min(extras.saturating_sub(gate_work));
        if surplus == 0 {
            state.quiet_since.remove(&cluster);
            let reason = if gate_work > 0 {
                "gate_work"
            } else if d.idle > pending {
                "no_idle_extra"
            } else {
                "no_surplus"
            };
            plan.decisions.push(ScaleDecision { cluster, direction: "down", count: 0, reason });
            continue;
        }
        let since = *state.quiet_since.entry(cluster.clone()).or_insert(now);
        let quiet_for = now.saturating_duration_since(since);
        if quiet_for < pool.scale_down_after {
            plan.decisions.push(ScaleDecision { cluster, direction: "down", count: 0, reason: "quiet_hysteresis" });
            continue;
        }
        let candidates: Vec<&ExtraAgent> =
            structural.into_iter().filter(|e| view.now_ms.saturating_sub(e.updated_at) >= cooldown_ms).collect();
        if candidates.is_empty() {
            plan.decisions.push(ScaleDecision { cluster, direction: "down", count: 0, reason: "cooldown" });
            continue;
        }
        let floor_room = remaining_active.saturating_sub(view.base_total);
        let count = u32::try_from(candidates.len()).unwrap_or(u32::MAX).min(surplus).min(pool.step).min(floor_room);
        if count == 0 {
            plan.decisions.push(ScaleDecision { cluster, direction: "down", count: 0, reason: "base_floor" });
            continue;
        }
        for e in candidates.into_iter().take(usize::try_from(count).unwrap_or(usize::MAX)) {
            plan.retire.push(Retirement { agent: e.id.clone(), cluster: cluster.clone() });
        }
        remaining_active = remaining_active.saturating_sub(count);
        plan.decisions.push(ScaleDecision { cluster, direction: "down", count, reason: "hysteresis" });
    }
}

#[cfg(test)]
#[path = "scale_tests.rs"]
mod tests;
