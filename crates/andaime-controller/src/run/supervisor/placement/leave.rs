//! Agents leave a worker that goes, and go on elsewhere where their work was left.

use super::agents_at_work;
use crate::run::host::{evacuated_from, gone_with};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::prove::ahead;
use crate::run::supervisor::{EVACUATION_PAUSED_PREFIX, Evacuation, Mode, Supervisor, SupervisorError};
use crate::run::{RunEvent, repo, run_paused};
use andaime_proto::SandboxCaps;
use andaime_store::{AgentRow, AgentState, Level, NewEvent, StoreError};
use std::collections::BTreeSet;

impl Supervisor {
    /// Evacuates every agent off `worker` before a drain or repair: stops each live session,
    /// checkpoints a task-pinned agent's work with a recovery commit and push, abandons its open
    /// calls on the old worker, moves it to the least loaded healthy alternative worker (keeping
    /// its task and lease), and carries the sessions on there. An agent with no alternative is
    /// held paused with an explicit reason and its checkout is left untouched; a failed
    /// checkpoint also keeps the agent on the old worker (paused), never losing work. When no
    /// healthy alternative exists an owner-facing worker event is recorded.
    ///
    /// # Errors
    /// The store failed, or the run stopped while checkpointing.
    pub async fn evacuate_worker(&self, worker: &str) -> Result<Evacuation, SupervisorError> {
        self.evacuate_all_but(worker, &BTreeSet::new()).await
    }

    /// The same for all but the agents of `busy`, who stay with what they run there.
    ///
    /// # Errors
    /// The store failed, or the run stopped while checkpointing.
    pub(crate) async fn evacuate_all_but(
        &self,
        worker: &str,
        busy: &BTreeSet<String>,
    ) -> Result<Evacuation, SupervisorError> {
        let ctx = &self.inner.ctx;
        let gate = self.lease_gate();
        let _holding = gate.lock().await;
        let mut report = Evacuation::default();
        // Healthy alternatives: self.workers() excludes draining, quarantined and excluded ones.
        let alternatives: Vec<(String, SandboxCaps)> =
            self.workers().into_iter().filter(|(w, _)| w != worker).collect();
        let hub = self.hub_workers();
        let others = self.others_agents().await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let mut load = self.loads(&alternatives, &hub, &others, &agents).await?;
        let mut working = agents_at_work(&others, &agents);
        let on_worker: Vec<AgentRow> = agents
            .into_iter()
            .filter(|a| a.worker_id.as_deref() == Some(worker) && a.cluster != CONTROL_CLUSTER && !a.is_retired())
            .filter(|a| !busy.contains(&a.id))
            .collect();
        for agent in on_worker {
            let Some(target) = self.target(&agent, &alternatives, &hub, &working, &load) else {
                self.stay_without_alternative(&agent, worker, &mut report).await?;
                continue;
            };
            if !self.checkpoint(&agent, worker, &mut report).await? {
                continue;
            }
            self.move_checkpointed(&agent, worker, target).await?;
            report.moved = report.moved.saturating_add(1);
            if agent.task_id.is_some() {
                *working.entry(target.to_owned()).or_default() += 1;
            }
            if let Some(n) = load.get_mut(worker) {
                n.agents = n.agents.saturating_sub(1);
            }
            if let Some(n) = load.get_mut(target) {
                n.agents = n.agents.saturating_add(1);
            }
        }
        self.end_evacuation(worker, &report).await;
        Ok(report)
    }

    /// Says how it went, and lets those that moved go on.
    async fn end_evacuation(&self, worker: &str, report: &Evacuation) {
        if report.no_alternative > 0 {
            self.say_no_alternative(worker, report.no_alternative).await;
        }
        if report.moved > 0 {
            // Carry on the sessions we stopped on their new workers (the caller holds the gate).
            if let Err(e) = self.carry_waiting().await {
                tracing::warn!(worker, error = %e, "could not carry on evacuated agents");
            }
        }
        tracing::info!(
            worker,
            moved = report.moved,
            paused = report.paused,
            skipped = report.skipped,
            no_alternative = report.no_alternative,
            "worker evacuation finished"
        );
    }

    /// Stops an agent that no other worker can take: with a task it is held where its checkout is, without one it
    /// has no worker any more.
    async fn stay_without_alternative(
        &self,
        agent: &AgentRow,
        worker: &str,
        report: &mut Evacuation,
    ) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        report.no_alternative = report.no_alternative.saturating_add(1);
        let live = self.live().contains_key(&agent.id);
        if live {
            self.stop_session(&agent.id).await;
        }
        if agent.task_id.is_some() || live {
            let reason = format!("{EVACUATION_PAUSED_PREFIX}{worker}: no healthy alternative worker can take it");
            self.hold_here(agent, &reason, report).await?;
        } else if ctx.store.unplace_agent(&agent.id).await? {
            report.skipped = report.skipped.saturating_add(1);
            ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        }
        Ok(())
    }

    async fn hold_here(&self, agent: &AgentRow, reason: &str, report: &mut Evacuation) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        ctx.store.set_agent_hold(&agent.id, AgentState::Paused, reason).await?;
        report.paused = report.paused.saturating_add(1);
        ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        Ok(())
    }

    /// Stops the session of `agent` and pushes what its task has so far. Returns whether it may leave: if that fails
    /// it is held where its work is.
    async fn checkpoint(
        &self,
        agent: &AgentRow,
        worker: &str,
        report: &mut Evacuation,
    ) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        if self.live().contains_key(&agent.id) {
            self.stop_session(&agent.id).await;
        }
        self.give_up_calls(worker, &agent.id, &evacuated_from(worker)).await?;
        let Some(task_id) = agent.task_id.as_deref() else { return Ok(true) };
        let Some(task) = ctx.store.task(task_id).await? else { return Ok(false) };
        let exec = repo::commit_exec(
            format!("evac.{}", repo::new_ulid()),
            worker,
            &crate::run::host::task_dir(&agent.id, task_id),
            &repo::task_branch(&task),
            "worker evacuation checkpoint",
            "andaime-recovery",
            "controller",
        );
        let cancel = ctx.shutdown.child_token();
        match repo::run(self.inner.link.as_ref(), exec, None, &cancel).await {
            Ok(_) => Ok(true),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            Err(e) => {
                let failed = repo::first_line(&e.to_string());
                let reason = format!("{EVACUATION_PAUSED_PREFIX}{worker}: checkpoint failed: {failed}");
                self.hold_here(agent, &reason, report).await?;
                if report.errors.len() < 10 {
                    report.errors.push(format!("{}: {reason}", agent.id));
                }
                Ok(false)
            }
        }
    }

    /// Places `agent`, whose work is pushed, on `target`, and says so.
    async fn move_checkpointed(&self, agent: &AgentRow, worker: &str, target: &str) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        ctx.store.set_agent_worker(&agent.id, Some(target)).await?;
        self.inner.link.remove_sandbox(worker, &agent.id).await;
        ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        let detail = agent
            .task_id
            .as_deref()
            .map_or_else(|| "no task".to_owned(), |t| format!("task {t} checkpointed and moved"));
        let event = NewEvent {
            level: Level::Info,
            kind: "worker",
            subject: worker.to_owned(),
            title: format!("Evacuated {} from {worker} to {target}", agent.id),
            detail,
            link: "fleet",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(worker, error = %e, "could not record an evacuation event");
        }
        Ok(())
    }

    /// Tells the owner that `agents` of `worker` can go nowhere else.
    async fn say_no_alternative(&self, worker: &str, agents: u32) {
        let event = NewEvent {
            level: Level::Warn,
            kind: "worker",
            subject: worker.to_owned(),
            title: format!("Worker {worker} needs the owner: no alternative worker for {agents} agent(s)"),
            detail: "They stay paused with their tasks and checkouts until the worker is repaired and undrained, \
                     or another healthy worker connects."
                .into(),
            link: "fleet",
        };
        if let Err(e) = self.inner.ctx.store.add_event(event).await {
            tracing::warn!(worker, error = %e, "could not record the no-alternative worker event");
        }
    }

    /// Lets the agents at work on `worker` go on elsewhere, although it is away with all they have
    /// there: each goes on from what it last pushed, and is told so. Nothing is asked of `worker`.
    ///
    /// `just_back` are workers that take none of them yet. An agent that no other can take stays as
    /// it is, not even paused: its own may still come back. So does one that is held, which goes on
    /// nowhere and would lose its work for nothing. Returns who left.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn leave_gone(
        &self,
        worker: &str,
        just_back: &BTreeSet<String>,
    ) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let gate = self.lease_gate();
        let _holding = gate.lock().await;
        let mut workers = self.workers();
        workers.retain(|(w, _)| w != worker && !just_back.contains(w));
        if workers.is_empty() || run_paused(ctx).await {
            return Ok(Vec::new());
        }
        let hub = self.hub_workers();
        let others = self.others_agents().await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let mut load = self.loads(&workers, &hub, &others, &agents).await?;
        let mut working = agents_at_work(&others, &agents);
        let mut left = Vec::new();
        let mut stopped = false;
        for agent in agents.iter().filter(|a| goes_on_at(a, worker)) {
            let Some(target) = self.target(agent, &workers, &hub, &working, &load) else { continue };
            if ctx.hub.is_connected(worker) {
                break;
            }
            stopped = true;
            match self.leave(agent, worker, target).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    tracing::warn!(agent = %agent.id, %worker, error = %e, "an agent could not leave a worker that is gone");
                    continue;
                }
            }
            *working.entry(target.to_owned()).or_default() += 1;
            if let Some(n) = load.get_mut(target) {
                n.agents = n.agents.saturating_add(1);
            }
            left.push(agent.id.clone());
        }
        if stopped && let Err(e) = self.carry_waiting().await {
            tracing::warn!(%worker, error = %e, "could not carry on the agents of a worker that is gone");
        }
        Ok(left)
    }

    /// Moves `agent` from `worker`, which is gone, to `target`. Returns whether it did: its session
    /// may have ended as it was stopped, with its task or with a hold.
    async fn leave(&self, agent: &AgentRow, worker: &str, target: &str) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(task_id) = agent.task_id.as_deref() else { return Ok(false) };
        let Some(task) = ctx.store.task(task_id).await? else { return Ok(false) };
        let branch = repo::task_branch(&task);
        let pushed = match ctx.repos.rev(&ctx.settings.project, &branch).await {
            Ok(pushed) => pushed,
            Err(e) => return Err(SupervisorError::Checkout { branch, reason: e.to_string() }),
        };
        let base = ahead::starts_from(ctx, &task).await?;
        self.stop_session(&agent.id).await;
        let now = ctx.store.agent(&agent.id).await?;
        if now.is_none_or(|now| !goes_on_at(&now, worker) || now.task_id != agent.task_id) {
            return Ok(false);
        }
        self.give_up_calls(worker, &agent.id, &gone_with(worker)).await?;
        // Told before it moves: it must not find an older checkout without knowing why. A session
        // that has not begun, or that goes on from work it finished, has lost nothing.
        if let Mode::Resume(_) = self.mode(&agent.id, task_id).await? {
            self.tell(&agent.id, &lost(&branch, pushed.as_deref(), &base)).await;
        }
        ctx.store.set_agent_worker(&agent.id, Some(target)).await?;
        // It waits for its session now, which nobody has to be told as a recovery.
        ctx.store.set_agent_activity(&agent.id, AgentState::Idle, "").await?;
        ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        tracing::info!(agent = %agent.id, task = %task.id, %worker, %target, "an agent goes on without its worker");
        Ok(true)
    }

    /// Fails the open calls of `agent` on `worker` with `reason`: nobody answers them there any
    /// more, and its session would go on waiting for them on the worker it moves to.
    async fn give_up_calls(&self, worker: &str, agent: &str, reason: &str) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        for row in ctx.store.open_execs(worker).await?.iter().filter(|row| row.requested_by == agent) {
            if let Err(e) = ctx.hub.abandon_exec(&row.id, reason).await {
                tracing::warn!(exec = %row.id, error = %e, "could not give up a call of an agent that moves");
            }
        }
        Ok(())
    }

    /// Resumes the agents that [`Supervisor::evacuate_worker`] paused only because no healthy
    /// alternative worker existed (after the worker is repaired and undrained). Agents paused
    /// for other reasons are left untouched.
    ///
    /// # Errors
    /// The store failed.
    pub async fn resume_evacuation_paused(&self, worker: &str) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let mut resumed = Vec::new();
        for agent in agents.into_iter().filter(|a| {
            a.worker_id.as_deref() == Some(worker)
                && a.state == AgentState::Paused
                && a.paused_reason.starts_with(EVACUATION_PAUSED_PREFIX)
        }) {
            match self.resume(&agent.id).await {
                Ok(true) => resumed.push(agent.id),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(agent = %agent.id, worker, error = %e, "could not resume an evacuation-paused agent");
                }
            }
        }
        Ok(resumed)
    }
}

/// Whether `agent` is at work on `worker`: it has a task and nobody holds it.
fn goes_on_at(agent: &AgentRow, worker: &str) -> bool {
    agent.worker_id.as_deref() == Some(worker)
        && agent.task_id.is_some()
        && agent.cluster != CONTROL_CLUSTER
        && !matches!(agent.state, AgentState::Paused | AgentState::Stopped)
}

/// How what an agent is told begins that went on without what it had on its worker.
pub(in crate::run::supervisor) const LOST: &str = "Your worker is gone";

/// What an agent is told that goes on without what it had on its worker: `pushed` is the last commit
/// of its `branch`, which starts from `base` when there is none.
fn lost(branch: &str, pushed: Option<&str>, base: &str) -> String {
    let at = match pushed {
        Some(commit) => format!(
            "Your checkout there is at the last commit that was pushed to `{branch}` ({}): whatever you changed after \
             it is lost",
            repo::short_commit(commit)
        ),
        None => format!(
            "Nothing had been pushed to `{branch}`, so your checkout there starts from `{base}` again: whatever you \
             changed is lost"
        ),
    };
    format!(
        "{LOST}: it has been away for too long, so you go on on another one. {at}. So is everything that git ignores \
         or that lay outside the checkout: installed packages (`node_modules`, a virtual environment), build results, \
         files in `/tmp`, servers you started. Look at what is on the branch (`git log`, `git status`, the files) \
         before you do any of it again."
    )
}

#[cfg(test)]
#[path = "leave_tests.rs"]
mod tests;
