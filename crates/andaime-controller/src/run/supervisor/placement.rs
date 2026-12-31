//! On which worker each agent of a run works, and when it moves to another one.

mod choose;
mod extra;
mod leave;
#[cfg(test)]
mod testkit;

pub(crate) use choose::calls_at_once;
pub(super) use leave::LOST;

use super::packet::role_name;
use super::{Supervisor, SupervisorError};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::{Cluster, RunEvent};
use andaime_store::{AgentRow, AgentState, AgentsOn, StoreError, TaskState};
use choose::{WorkerLoad, best_worker, better_worker};
use std::collections::{BTreeMap, HashMap, HashSet};

impl Supervisor {
    /// The runs that share the workers: those at work, this one among them. Where nobody told the
    /// hub of this one, it may not know of others either: then every run that is not done.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn runs_at_work(&self) -> Result<Vec<i64>, StoreError> {
        let runs = self.inner.ctx.hub.runs_at_work();
        if runs.contains(&self.run_id()) { Ok(runs) } else { self.inner.ctx.store.unfinished_runs().await }
    }

    /// The agents each worker has of the other runs at work.
    async fn others_agents(&self) -> Result<BTreeMap<String, AgentsOn>, SupervisorError> {
        let mut others = self.runs_at_work().await?;
        others.retain(|run| *run != self.run_id());
        Ok(self.inner.ctx.store.agents_on_workers(Some(&others)).await?)
    }

    /// Positions every agent without a task on the online worker that can take it, preferring
    /// the least loaded one: slot pressure from assigned agents and active/queued calls over
    /// configured slots (or cores), then fewer agents and calls, then more configured capacity
    /// (slots/cores/memory). A worker short of disk, or under memory or processor pressure (more
    /// than three quarters of its memory in use, or load above twice its processors), is avoided
    /// while another can take the agent. One whose worker is gone or cannot take it moves there, and so
    /// does one whose worker is more loaded than another would be with it, so idle agents spread
    /// over workers that come online one after another, and then stay. Agents on a task stay: their checkout is
    /// on their worker, which they wait for. One whose finished work is in the gate or came back
    /// stays too, while its worker can take it. An agent no online worker can take is taken off its
    /// worker and reported (an event, and why in what it does) until one can. Returns the agents
    /// moved.
    ///
    /// # Errors
    /// The store failed.
    pub async fn place(&self) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let workers = self.workers();
        if workers.is_empty() {
            return Ok(Vec::new());
        }
        let _turn = ctx.hub.placing().await;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let hub = self.hub_workers();
        // A worker whose disk is nearly full or whose last write found it full takes no new
        // agents while there is another; with none, everyone waits on the workers they have.
        let workers: Vec<_> =
            workers.into_iter().filter(|(w, _)| !hub.get(w).is_some_and(|h| h.short_of_disk)).collect();
        if workers.is_empty() {
            return Ok(Vec::new());
        }
        let others = self.others_agents().await?;
        let mut load = self.loads(&workers, &hub, &others, &agents).await?;
        // Work an agent finished is still in its checkout there, and may come back to it.
        let tasks = ctx.store.open_tasks(ctx.run_id).await?;
        let left_work: HashSet<(&str, &str)> = tasks
            .iter()
            .filter(|t| matches!(t.state, TaskState::Gate | TaskState::SentBack))
            .filter_map(|t| Some((t.owner.as_deref()?, t.data.worker.as_deref()?)))
            .collect();
        let mut moved = Vec::new();
        // The center's agents run in the controller, on no worker; retired extras wait for the scaler.
        for a in agents.iter().filter(|a| a.task_id.is_none() && a.cluster != CONTROL_CLUSTER && !a.is_retired()) {
            let fitting = match self.fitting(a, &workers) {
                Ok(fitting) => fitting,
                Err(why) => {
                    if let Some(old) = a.worker_id.as_deref().and_then(|w| load.get_mut(w)) {
                        old.agents = old.agents.saturating_sub(1);
                    }
                    self.unplaceable(a, &why).await?;
                    continue;
                }
            };
            let Some(target) = best_worker(&fitting, &load) else {
                continue;
            };
            if let Some(here) = a.worker_id.as_deref().filter(|w| fitting.contains(w))
                && (left_work.contains(&(a.id.as_str(), here)) || !better_worker(here, target, &load))
            {
                // Its work is here, or no fitter worker is meaningfully less loaded: it stays.
                self.placed(a).await?;
                continue;
            }
            if let Some(old) = a.worker_id.as_deref().filter(|old| *old != target) {
                // It leaves a worker of its own: its sandbox there goes, and its load with it.
                self.inner.link.remove_sandbox(old, &a.id).await;
                if let Some(n) = load.get_mut(old) {
                    n.agents = n.agents.saturating_sub(1);
                }
            }
            ctx.store.set_agent_work(&a.id, None, Some(target)).await?;
            if let Some(n) = load.get_mut(target) {
                n.agents += 1;
            }
            self.placed(a).await?;
            ctx.emit(RunEvent::Agent { id: a.id.clone() });
            moved.push(a.id.clone());
        }
        Ok(moved)
    }

    /// Moves an idle agent to another cluster while the caller holds [`Supervisor::lease_gate`].
    /// Only an agent that is idle, holds no task and runs no session moves. Its old sandbox is
    /// removed from its worker (the next call builds the target cluster's profile), its stored
    /// checkout paths are cleared, and if its worker cannot run the target cluster's sandbox it
    /// is unplaced so the next [`Supervisor::place`] finds a fitting worker. Returns whether it
    /// moved; nothing moves when no online worker can take the target cluster.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn reassign_idle(&self, agent: &AgentRow, cluster: &Cluster) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(row) = ctx.store.agent(&agent.id).await? else { return Ok(false) };
        if row.cluster == cluster.id
            || row.state != AgentState::Idle
            || row.task_id.is_some()
            || self.live().contains_key(&row.id)
        {
            return Ok(false);
        }
        if !self.cluster_fits(&row.id, &cluster.id) {
            return Ok(false);
        }
        if row.worker_id.is_some() {
            self.remove_sandbox(&row).await;
        }
        let role = role_name(cluster.role);
        if !ctx.store.reassign_idle_agent(&row.id, &cluster.id, &role).await? {
            return Ok(false);
        }
        let keep_worker = row.worker_id.as_deref().is_some_and(|w| self.worker_fits(&row.id, &cluster.id, w));
        if row.worker_id.is_some() && !keep_worker {
            ctx.store.unplace_agent(&row.id).await?;
        }
        ctx.emit(RunEvent::Agent { id: row.id.clone() });
        Ok(true)
    }
}

/// The agents at work on each worker: those of the `others`, and those of `agents` with a task.
fn agents_at_work(others: &BTreeMap<String, AgentsOn>, agents: &[AgentRow]) -> HashMap<String, u32> {
    let mut working: HashMap<String, u32> = others.iter().map(|(w, on)| (w.clone(), on.on_a_task)).collect();
    for w in agents.iter().filter(|a| a.task_id.is_some()).filter_map(|a| a.worker_id.as_ref()) {
        *working.entry(w.clone()).or_default() += 1;
    }
    working
}

/// `load` with only the agents at work counted, for placing one that is. Idle agents keep a worker
/// from nothing, and there are many of them on one that was just emptied: counted, they sent
/// everyone at work to the other workers.
fn at_work<'a>(load: &HashMap<&'a str, WorkerLoad>, working: &HashMap<String, u32>) -> HashMap<&'a str, WorkerLoad> {
    load.iter()
        .map(|(w, load)| (*w, WorkerLoad { agents: working.get(*w).copied().unwrap_or_default(), ..*load }))
        .collect()
}

#[cfg(test)]
mod tests;
