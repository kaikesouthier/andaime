//! One pass: the tasks that are ready go to the agents that are idle, and each begins its session.

use super::across::{Now, goes_over};
use super::assign::{Pick, assign_with_limits, least_busy_first};
use super::{DispatchError, Dispatcher, Heard};
use crate::run::RunEvent;
use crate::run::flow::FlowLimits;
use crate::run::plan::CONTROL_CLUSTER;
use andaime_proto::SandboxCaps;
use andaime_store::{AgentRow, AgentState, DispatchOutcome, TaskRow};
use std::collections::HashSet;

impl Dispatcher {
    /// One pass: claims what [`assign`](super::assign) picks and starts the sessions. Returns what it gave.
    ///
    /// # Errors
    /// The store failed.
    pub async fn pass(&self) -> Result<Vec<Pick>, DispatchError> {
        self.pass_hearing(&mut Heard::new(self.ctx.events.subscribe())).await
    }

    /// [`Dispatcher::pass`] for the loop: `heard` drops the events the pass covers, and learns
    /// the pass's own.
    pub(super) async fn pass_hearing(&self, heard: &mut Heard) -> Result<Vec<Pick>, DispatchError> {
        // Also for a paused run: its resume must not wait behind the events of the pause.
        heard.catch_up();
        if self.hands_out_nothing().await? {
            return Ok(Vec::new());
        }
        // One pass at a time with an agent resuming its paused task: a task whose paused
        // owner's lease is free must not be handed out as that owner resumes on it.
        let gate = self.supervisor.lease_gate();
        let _holding = gate.lock().await;
        // A pause may have landed while this pass waited for the gate.
        if self.hands_out_nothing().await? {
            return Ok(Vec::new());
        }
        // Agents the owner resumed while the run was paused stay idle with their task; carry
        // them on now, under the same gate as the claims below.
        if let Err(e) = self.supervisor.carry_waiting().await {
            tracing::warn!(error = %e, "could not carry on the waiting agents");
        }
        heard.catch_up();
        let workers = self.workers();
        let live = self.ctx.hub.live_workers();
        let short: HashSet<String> = live.iter().filter(|w| w.short_of_disk()).map(|w| w.id.clone()).collect();
        let all = self.placed_agents(heard).await?;
        // Only open tasks can be handed out or hold a lease: a run's closed ones are nearly all of it.
        let tasks = self.ctx.store.open_tasks(self.ctx.run_id).await?;
        let agents = self.able(all, &workers);
        // No new task, session or checkout starts on a worker whose disk is full.
        let online = workers.into_iter().map(|(w, _)| w).filter(|w| !short.contains(w)).collect();
        let mut given = Vec::new();
        for pick in self.picks(&tasks, agents, &online).await? {
            let Some(task) = tasks.iter().find(|t| t.id == pick.task) else { continue };
            if self.give(&pick, task, heard).await? {
                given.push(pick);
            }
        }
        Ok(given)
    }

    /// Whether the run is paused or done. A done run hands out nothing; nothing is open in it anyway.
    async fn hands_out_nothing(&self) -> Result<bool, DispatchError> {
        let run = self.ctx.store.current_run(&self.ctx.settings.project).await?;
        Ok(run.id == self.ctx.run_id && (run.paused || run.is_done()))
    }

    /// The online workers agents may work on, with what their sandboxes can do.
    fn workers(&self) -> Vec<(String, SandboxCaps)> {
        let exclude = &self.ctx.settings.exclude_workers;
        self.link.sandbox_caps().into_iter().filter(|(w, _)| !exclude.contains(w)).collect()
    }

    /// The agents of the run, once those that are too many are retired and those without a worker have one.
    async fn placed_agents(&self, heard: &mut Heard) -> Result<Vec<AgentRow>, DispatchError> {
        let ctx = &self.ctx;
        let mut all = ctx.store.agents(ctx.run_id).await?;
        if self.supervisor.retire_surplus(&all).await? {
            heard.catch_up();
            all = ctx.store.agents(ctx.run_id).await?;
        }
        // An idle agent without a worker (API-created, re-activated by the pool, or one that lost
        // its worker) is placed here so the dispatcher can hand it work in this same pass.
        if all.iter().any(|a| {
            a.state == AgentState::Idle
                && a.task_id.is_none()
                && a.worker_id.is_none()
                && !a.is_retired()
                && a.cluster != CONTROL_CLUSTER
        }) {
            if let Err(e) = self.supervisor.place().await {
                tracing::warn!(error = %e, "could not place the unplaced idle agents");
            }
            heard.catch_up();
            all = ctx.store.agents(ctx.run_id).await?;
        }
        Ok(all)
    }

    /// Those of `all` that count in this pass, the ones on the least busy workers first.
    fn able(&self, all: Vec<AgentRow>, workers: &[(String, SandboxCaps)]) -> Vec<AgentRow> {
        let live = self.ctx.hub.live_workers();
        let short: HashSet<String> = live.iter().filter(|w| w.short_of_disk()).map(|w| w.id.clone()).collect();
        // An idle agent gets work only where it can run: on a worker that runs its sandbox, with
        // room on its disk. Held agents stay in the list: `assign` reads from it whose running
        // task holds no lease.
        let mut agents: Vec<AgentRow> = all
            .into_iter()
            .filter(|a| {
                a.task_id.is_some()
                    || matches!(a.state, AgentState::Paused | AgentState::Stopped)
                    || (self.supervisor.may_work(a, workers)
                        && !a.worker_id.as_deref().is_some_and(|w| short.contains(w)))
            })
            .collect();
        let slots = live.into_iter().map(|w| (w.id, w.capabilities.slots)).collect();
        least_busy_first(&mut agents, &slots, &short);
        agents
    }

    /// Which of `tasks` go to which of `agents` now. One that work of another cluster waits for goes over to it first.
    async fn picks(
        &self,
        tasks: &[TaskRow],
        mut agents: Vec<AgentRow>,
        online: &HashSet<String>,
    ) -> Result<Vec<Pick>, DispatchError> {
        let (busy, working) = (self.supervisor.running(), self.supervisor.working_on());
        let now = Now { online, busy: &busy, working: &working };
        if let Some(moved) = self.send_over(tasks, &agents, now).await? {
            // The next pass, which its move calls for, gives it its task: it may need another worker.
            agents.retain(|a| a.id != moved);
        }
        let settings = &self.ctx.settings;
        let limits = FlowLimits::for_settings(settings);
        Ok(assign_with_limits(tasks, &agents, online, &busy, &working, settings.lease_policy, &limits))
    }

    /// Gives `task` to the agent of `pick` and starts its session. Returns whether it is at work on it.
    async fn give(&self, pick: &Pick, task: &TaskRow, heard: &mut Heard) -> Result<bool, DispatchError> {
        let ctx = &self.ctx;
        let mut data = task.data.clone();
        if data.branch.is_empty() {
            data.branch = format!("task/{}", task.id);
        }
        data.worker = Some(pick.worker.clone());
        data.claims = data.claims.saturating_add(1);
        // `dispatch_task` refuses an agent that is no longer idle or already has a task, so a
        // pause or resume between this snapshot and the claim cannot assign a held agent.
        // Claiming the task, giving it to the agent and writing its lease claim are one write.
        // The claim is re-checked against every active serial/exclusive claim inside that
        // transaction, so two racing dispatches cannot double-claim a conflicting lease.
        let policy = ctx.settings.lease_policy;
        match ctx.store.dispatch_task_leased(&pick.task, &pick.agent, &pick.worker, data, policy).await? {
            DispatchOutcome::Claimed => {}
            DispatchOutcome::NotAvailable => return Ok(false),
            DispatchOutcome::Conflict { holder } => {
                tracing::debug!(task = %pick.task, %holder, "a lease claim conflicts with an active holder");
                heard.announce(ctx, RunEvent::Task { id: pick.task.clone() });
                return Ok(false);
            }
        }
        heard.announce(ctx, RunEvent::Task { id: pick.task.clone() });
        heard.announce(ctx, RunEvent::Agent { id: pick.agent.clone() });
        if let Err(e) = self.supervisor.start(&pick.agent, &pick.task).await {
            tracing::warn!(agent = %pick.agent, task = %pick.task, error = %e, "could not start a session");
            self.take_back(pick).await?;
            heard.announce(ctx, RunEvent::Task { id: pick.task.clone() });
            return Ok(false);
        }
        tracing::info!(task = %pick.task, agent = %pick.agent, worker = %pick.worker, "task dispatched");
        Ok(true)
    }

    /// Puts a task whose session did not start back into the queue.
    async fn take_back(&self, pick: &Pick) -> Result<(), DispatchError> {
        let store = &self.ctx.store;
        store.release_task(&pick.task, &pick.agent).await?;
        // Only clear the task this pass gave; an agent paused meanwhile stays held.
        let row = store.agent(&pick.agent).await?;
        if row.is_some_and(|a| a.task_id.as_deref() == Some(pick.task.as_str())) {
            store.set_agent_work(&pick.agent, None, None).await?;
        }
        Ok(())
    }

    /// Moves an idle agent to a cluster where work waits and nobody is ([`goes_over`]), if this project moves agents.
    /// Returns which one. The caller holds the lease gate.
    async fn send_over(
        &self,
        tasks: &[TaskRow],
        agents: &[AgentRow],
        now: Now<'_>,
    ) -> Result<Option<String>, DispatchError> {
        let settings = &self.ctx.settings;
        if !settings.pool.moves {
            return Ok(None);
        }
        let limits = FlowLimits::for_settings(settings);
        let Some((agent, to)) = goes_over(tasks, agents, now, settings.lease_policy, &limits) else { return Ok(None) };
        let Some(cluster) = settings.clusters.iter().find(|c| c.id == to) else { return Ok(None) };
        if !self.supervisor.reassign_idle(agent, cluster).await? {
            return Ok(None);
        }
        tracing::info!(agent = %agent.id, from = %agent.cluster, %to, "work waited where nobody was: an agent goes over");
        Ok(Some(agent.id.clone()))
    }
}
