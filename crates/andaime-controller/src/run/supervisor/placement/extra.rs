//! Agents beyond the number in the settings: made, called back, and let go.

use super::choose::WorkerLoad;
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::scale::{LIGHT_PER_ROOM, WorkerHeadroom};
use crate::run::supervisor::packet::role_name;
use crate::run::supervisor::{Supervisor, SupervisorError};
use crate::run::{Cluster, RunEvent};
use crate::sandbox::fit;
use andaime_proto::SandboxCaps;
use andaime_store::{AgentOrigin, AgentRow, AgentState};
use std::collections::BTreeMap;

impl Supervisor {
    /// Per online, non-excluded worker its free agent room now, and per configured worker
    /// cluster with `agents > 0` the workers that can fit its sandbox; the assigned agents of all
    /// runs at work and open calls on each worker are subtracted (same accounting as
    /// [`Supervisor::place`], but [`LIGHT_PER_ROOM`] agents that build nothing count as one). A
    /// worker at more than three quarters of its memory in use, or with a load above twice its
    /// processors, advertises no free room for agents that build and no unclaimed place for them;
    /// the light seats of agents that build nothing stay as designed. Agents
    /// that build nothing have room of their own, of which only those with something to do take any:
    /// the many of all projects that wait for work do not keep a new one away. What no command takes is told beside
    /// it, for what is urgent. Control clusters and clusters with no configured agents are omitted.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn cluster_headrooms(&self, clusters: &[Cluster]) -> Result<WorkerHeadroom, SupervisorError> {
        let ctx = &self.inner.ctx;
        let workers = self.workers();
        let hub = self.hub_workers();
        let assigned = ctx.store.agents_on_workers(Some(&self.runs_at_work().await?)).await?;
        let open_calls = ctx.store.open_exec_counts().await?;
        let (mut rooms, mut light_rooms, mut unused) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
        let mut fitting_caps: Vec<(String, SandboxCaps)> = Vec::new();
        for (w, caps) in workers {
            let last = hub.get(&w);
            let (running, slots, cpus, memory_mb, memory_used_mb, load_avg_1m) = if let Some(h) = last {
                (h.running, h.slots, h.cpus, h.memory_mb, h.memory_used_mb, h.load_avg_1m)
            } else {
                (0, 0, 0, 0, 0, 0.0)
            };
            let calls = if last.is_some() { running.max(open_calls.get(&w).copied().unwrap_or_default()) } else { 0 };
            let on = assigned.get(&w).copied().unwrap_or_default();
            let agents = on.agents.saturating_sub(on.light).saturating_add(on.light.div_ceil(LIGHT_PER_ROOM));
            let load = WorkerLoad {
                agents,
                calls,
                slots,
                cpus,
                memory_mb,
                memory_used_mb,
                load_avg_1m,
                ..WorkerLoad::default()
            };
            let pressured = load.pressured();
            // A worker short of disk takes no new agent of any kind: a checkout needs room.
            let short = last.is_some_and(|h| h.short_of_disk);
            let room = if pressured || short {
                0
            } else {
                load.capacity().saturating_sub(load.agents.saturating_add(load.calls))
            };
            rooms.insert(w.clone(), room);
            let light =
                if short { 0 } else { load.capacity().saturating_mul(LIGHT_PER_ROOM).saturating_sub(on.light_at_work) };
            light_rooms.insert(w.clone(), light);
            let free = if pressured || short { 0 } else { load.capacity().saturating_sub(load.calls) };
            unused.insert(w.clone(), free);
            fitting_caps.push((w, caps));
        }
        let mut cluster_workers = BTreeMap::new();
        for cluster in clusters {
            if cluster.id == CONTROL_CLUSTER || cluster.agents == 0 {
                continue;
            }
            let probe = ctx.names.worker_agent(cluster.role, 1);
            let Ok(sandbox) = ctx.settings.agent_sandbox(&probe, &cluster.id) else {
                cluster_workers.insert(cluster.id.clone(), Vec::new());
                continue;
            };
            let fitting: Vec<String> = fitting_caps
                .iter()
                .filter(|(_, caps)| sandbox.as_ref().is_none_or(|s| fit(caps, s).is_ok()))
                .map(|(w, _)| w.clone())
                .collect();
            cluster_workers.insert(cluster.id.clone(), fitting);
        }
        Ok(WorkerHeadroom { rooms, light_rooms, unused, cluster_workers })
    }

    /// Creates one extra row in `cluster` unless the run already has `max_extra` extra rows.
    /// Emits [`RunEvent::Agent`] when a row was created.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn create_extra(
        &self,
        cluster: &Cluster,
        max_extra: u32,
    ) -> Result<Option<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let id = ctx
            .store
            .create_extra_agent(
                ctx.run_id,
                &cluster.id,
                &role_name(cluster.role),
                &ctx.names.crew(cluster.role),
                max_extra,
            )
            .await?;
        if let Some(id) = &id {
            ctx.emit(RunEvent::Agent { id: id.clone() });
        }
        Ok(id)
    }

    /// Re-activates a retired extra of the run into `cluster`, when a worker can run the target
    /// cluster's sandbox. Emits [`RunEvent::Agent`] when it moved.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn reactivate_extra(&self, agent: &str, cluster: &Cluster) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(row) = ctx.store.agent(agent).await? else { return Ok(false) };
        if row.run_id != ctx.run_id || !row.is_retired() || !self.cluster_fits(&row.id, &cluster.id) {
            return Ok(false);
        }
        if row.worker_id.is_some() {
            self.remove_sandbox(&row).await;
        }
        if !ctx.store.reactivate_extra_agent(&row.id, &cluster.id, &role_name(cluster.role)).await? {
            return Ok(false);
        }
        ctx.emit(RunEvent::Agent { id: row.id.clone() });
        Ok(true)
    }

    /// Without autoscaling nobody asked for extras: they are agents beyond a number the owner
    /// lowered. Retires those of `agents` that hold nothing any more; whether one did. The caller
    /// holds the lease gate, so none is given work meanwhile.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn retire_surplus(&self, agents: &[AgentRow]) -> Result<bool, SupervisorError> {
        if self.inner.ctx.settings.pool.autoscale {
            return Ok(false);
        }
        let mut retired = false;
        for a in agents.iter().filter(|a| a.origin == AgentOrigin::Extra && a.state == AgentState::Idle) {
            retired |= self.retire_extra(&a.id).await?;
        }
        Ok(retired)
    }

    /// Retires an idle, taskless extra of the run with no live session. Emits [`RunEvent::Agent`]
    /// and removes the old sandbox when it retired.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn retire_extra(&self, agent: &str) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(row) = ctx.store.agent(agent).await? else { return Ok(false) };
        if row.run_id != ctx.run_id
            || row.origin != AgentOrigin::Extra
            || row.state != AgentState::Idle
            || row.task_id.is_some()
            || self.live().contains_key(&row.id)
        {
            return Ok(false);
        }
        if !ctx.store.retire_extra_agent(&row.id).await? {
            return Ok(false);
        }
        self.remove_sandbox(&row).await;
        ctx.emit(RunEvent::Agent { id: row.id.clone() });
        Ok(true)
    }
}

#[cfg(test)]
#[path = "extra_tests.rs"]
mod tests;
