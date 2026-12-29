//! Who is added in one pass, and where: a retired extra that is called back, or a new one.

use super::{
    Creation, ExtraAgent, PoolSettings, Reactivation, ScaleDecision, ScalePlan, ScaleView, WorkerHeadroom, room_sum,
};
use crate::config::MAX_CLUSTER_AGENTS;
use crate::run::SpendState;
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::pool::ClusterDemand;
use std::collections::BTreeMap;

/// Which places of the workers count for who comes.
#[derive(Clone, Copy)]
enum Seats {
    /// Those where nobody sits.
    Free,
    /// Those of agents that build nothing.
    Light,
    /// Those that no command takes, whoever sits there.
    Unused,
}

impl WorkerHeadroom {
    fn seats(&mut self, which: Seats) -> &mut BTreeMap<String, u32> {
        match which {
            Seats::Free => &mut self.rooms,
            Seats::Light => &mut self.light_rooms,
            Seats::Unused => &mut self.unused,
        }
    }
}

/// What a pass can still give, and the clusters as they are with what it gave.
pub(super) struct Growth<'a> {
    view: &'a ScaleView,
    pool: &'a PoolSettings,
    clusters: Vec<ClusterDemand>,
    headroom: WorkerHeadroom,
    retired: Vec<&'a ExtraAgent>,
    new_rows: u32,
    added: u32,
}

impl<'a> Growth<'a> {
    pub(super) fn new(view: &'a ScaleView, pool: &'a PoolSettings) -> Self {
        let rows = u32::try_from(view.extras.len()).unwrap_or(u32::MAX);
        let mut retired: Vec<&ExtraAgent> = view.extras.iter().filter(|e| e.retired).collect();
        retired.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            view,
            pool,
            clusters: view.clusters.clone(),
            headroom: view.worker_headroom.clone(),
            retired,
            new_rows: pool.max_extra.saturating_sub(rows),
            added: 0,
        }
    }

    /// Adds to `plan` who comes to the cluster at `at`, and says why so many. `None` for one that does not grow.
    pub(super) fn grow(&mut self, at: usize, plan: &mut ScalePlan) -> Option<ScaleDecision> {
        let current = self.clusters.get(at).filter(|c| c.cluster != CONTROL_CLUSTER && c.configured > 0)?.clone();
        let decided =
            |count, reason| Some(ScaleDecision { cluster: current.cluster.clone(), direction: "up", count, reason });
        let need = current.runnable.saturating_sub(current.idle);
        if need == 0 {
            return decided(0, if current.deferred_gate > 0 { "gate_wip_limit" } else { "no_shortage" });
        }
        let light = self.view.light.contains(&current.cluster);
        let streams = self.streams_left(light);
        let full = self.full(light, streams);
        // But what others wait for goes first in every queue, once somebody is at it. So who comes for it needs no
        // free seat either, only a worker that is not taken up by commands.
        let usual = if light { Seats::Light } else { Seats::Free };
        let urgent = current.urgent.saturating_sub(current.idle);
        let hurries = urgent > 0 && (full.is_some() || self.room(&current.cluster, usual) == 0);
        let seats = if hurries && !light { Seats::Unused } else { usual };
        let room = self.room(&current.cluster, seats);
        if let Some(reason) = self.held(&current, full.filter(|_| !hurries), room) {
            return decided(0, reason);
        }
        let (wanted, why) = if hurries { (urgent, "urgent") } else { (need.min(streams), "shortage") };
        let want = wanted
            .min(self.pool.step)
            .min(self.pool.max_extra_per_cluster.saturating_sub(current.extras))
            .min(MAX_CLUSTER_AGENTS.saturating_sub(active(&current)))
            .min(room);
        let mut came = 0u32;
        while came < want && self.add(at, seats, plan) {
            came += 1;
        }
        decided(came, if came > 0 { why } else { "global_cap" })
    }

    /// How many more agents the model has streams for. Many of all projects' agents may have nothing to do. Those that
    /// only wait for a model do not stay away for them.
    fn streams_left(&self, light: bool) -> u32 {
        let there = if light { self.view.at_work } else { self.view.active_worker_agents };
        self.view.capacity.agent_ceiling().saturating_sub(there.saturating_add(self.added))
    }

    /// The room for one of `cluster` on all workers that can take it.
    fn room(&mut self, cluster: &str, seats: Seats) -> u32 {
        let workers = self.view.worker_headroom.cluster_workers.get(cluster).map_or(&[][..], Vec::as_slice);
        room_sum(self.headroom.seats(seats), workers)
    }

    /// Why one more agent would only make the queue longer, if it would.
    fn full(&self, light: bool, streams: u32) -> Option<&'static str> {
        if self.view.gate_saturated && !light {
            Some("gate_backpressure")
        } else if self.view.capacity.congested(self.pool.max_queue_wait) {
            Some("provider_queue")
        } else if streams == 0 {
            Some("provider_streams")
        } else {
            None
        }
    }

    /// What keeps everybody away from `current`, if anything does.
    fn held(&self, current: &ClusterDemand, full: Option<&'static str>, room: u32) -> Option<&'static str> {
        if self.view.cluster_paused.contains(&current.cluster) {
            return Some("cluster_paused");
        }
        if let Some(reason) = no_model(self.view).or(full) {
            return Some(reason);
        }
        if room == 0 {
            Some("no_worker_headroom")
        } else if current.extras >= self.pool.max_extra_per_cluster {
            Some("per_cluster_cap")
        } else if active(current) >= MAX_CLUSTER_AGENTS {
            Some("cluster_hard_cap")
        } else if self.new_rows == 0 && self.retired.is_empty() {
            Some("global_cap")
        } else {
            None
        }
    }

    /// Adds one agent to the cluster at `at`: a retired one of its own, else of another cluster, else a new one. `false`
    /// when there is none, or no room.
    fn add(&mut self, at: usize, seats: Seats, plan: &mut ScalePlan) -> bool {
        let Some(cluster) = self.clusters.get(at).map(|c| c.cluster.clone()) else { return false };
        let workers = self.view.worker_headroom.cluster_workers.get(&cluster).map_or(&[][..], Vec::as_slice);
        if (self.retired.is_empty() && self.new_rows == 0) || !take_room(self.headroom.seats(seats), workers) {
            return false;
        }
        if self.retired.is_empty() {
            self.new_rows -= 1;
            self.joins(at, true);
            plan.create.push(Creation { cluster });
        } else {
            let own = self.retired.iter().position(|e| e.cluster == cluster);
            let back = self.retired.remove(own.unwrap_or(0));
            if own.is_none()
                && let Some(donor) = self.clusters.iter_mut().find(|c| c.cluster == back.cluster)
            {
                donor.agents = donor.agents.saturating_sub(1);
                donor.retired = donor.retired.saturating_sub(1);
            }
            self.joins(at, own.is_none());
            plan.reactivate.push(Reactivation { agent: back.id.clone(), cluster });
        }
        self.added = self.added.saturating_add(1);
        true
    }

    /// Counts one more active extra in the cluster at `at`. If it is not `new` there, its row was one of its retired.
    fn joins(&mut self, at: usize, new: bool) {
        let Some(target) = self.clusters.get_mut(at) else { return };
        target.extras = target.extras.saturating_add(1);
        if new {
            target.agents = target.agents.saturating_add(1);
        } else {
            target.retired = target.retired.saturating_sub(1);
        }
    }
}

/// The agents of a cluster that are not retired.
fn active(current: &ClusterDemand) -> u32 {
    current.agents.saturating_sub(current.retired)
}

/// Why no model answers a new agent, if none does. The budget is named first: without money no route is open either.
fn no_model(view: &ScaleView) -> Option<&'static str> {
    match view.capacity.spend {
        SpendState::Capped => Some("provider_capped"),
        SpendState::Warn => Some("provider_warn"),
        SpendState::Normal => (!view.capacity.available).then_some("no_worker_model"),
    }
}

/// Debits one unit from the fitting worker with the most room left (first on ties); false when
/// no fitting worker has room. Shared workers therefore cannot be spent twice across clusters.
fn take_room(rooms: &mut BTreeMap<String, u32>, workers: &[String]) -> bool {
    let mut chosen: Option<&String> = None;
    let mut best = 0u32;
    for w in workers {
        let room = rooms.get(w).copied().unwrap_or(0);
        if room > best {
            best = room;
            chosen = Some(w);
        }
    }
    let Some(room) = chosen.and_then(|w| rooms.get_mut(w)) else { return false };
    *room = room.saturating_sub(1);
    true
}
