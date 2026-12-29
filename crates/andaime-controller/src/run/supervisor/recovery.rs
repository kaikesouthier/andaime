mod claims;

use super::{Supervisor, SupervisorError};
use crate::run::{RunEvent, run_paused};
use andaime_store::{AgentRow, AgentState, Level, NewEvent, TaskRow, TaskState};
use std::collections::HashSet;

impl Supervisor {
    /// Carries on every session of the run that never ended (after a restart). A running task
    /// no agent holds (a crash between the claim and the agent's task, or a task whose agent is
    /// gone) goes back to the queue first, so it is dispatched again instead of being lost.
    ///
    /// The persisted lease claims are rebuilt and validated on every startup, even while the run
    /// is paused (so a paused restart can never leave two conflicting serial tasks to resume
    /// later): gate/sent-back reservations hold first, then running tasks in dispatch order; a
    /// later task whose lease hard-conflicts with an accepted holder goes back to the queue with
    /// its agent released. Agents that are paused or stopped wait for [`Supervisor::resume`].
    /// Returns the agents resumed.
    ///
    /// # Errors
    /// The store failed.
    pub async fn resume_all(&self) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        for id in ctx.store.release_unheld_tasks(ctx.run_id).await? {
            tracing::warn!(task = %id, "a running task no agent holds went back to the queue");
            ctx.emit(RunEvent::Task { id });
        }
        self.sync_and_validate_claims().await?;
        let mut resumed = Vec::new();
        // A run the owner left paused starts no session on a restart: they wait for its resume.
        if run_paused(ctx).await {
            return Ok(resumed);
        }
        for agent in ctx.store.agents(ctx.run_id).await? {
            if matches!(agent.state, AgentState::Paused | AgentState::Stopped) || self.live().contains_key(&agent.id) {
                continue;
            }
            if self.carry_on(&agent).await? {
                resumed.push(agent.id);
            }
        }
        Ok(resumed)
    }

    /// Puts running tasks that no agent holds back in the queue, as [`Supervisor::resume_all`]
    /// does at a start: their session is gone, so nothing would ever end them. `seen` is what the
    /// last call found. Nothing is released until every such task was there then too and no live
    /// session is on one: a session that starts or ends, or a task being taken off its agent, is
    /// between two writes for a moment. Returns the tasks released.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn release_lost(&self, seen: &mut HashSet<String>) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let gate = self.lease_gate();
        let _holding = gate.lock().await;
        let tasks = ctx.store.open_tasks(ctx.run_id).await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let holds = |t: &TaskRow| {
            agents.iter().any(|a| Some(a.id.as_str()) == t.owner.as_deref() && a.task_id.as_deref() == Some(&t.id))
        };
        let lost: HashSet<String> =
            tasks.iter().filter(|t| t.state == TaskState::Running && !holds(t)).map(|t| t.id.clone()).collect();
        let settled = lost.is_subset(seen) && lost.is_disjoint(&self.working_on());
        *seen = lost;
        if seen.is_empty() || !settled {
            return Ok(Vec::new());
        }
        let released = ctx.store.release_unheld_tasks(ctx.run_id).await?;
        for id in &released {
            tracing::warn!(task = %id, "a running task no agent holds went back to the queue");
            let event = NewEvent {
                level: Level::Warn,
                kind: "task",
                subject: id.clone(),
                title: format!("{id} went back to the queue"),
                detail: "It was marked running, but no agent held it.".into(),
                link: "tasks",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(task = %id, error = %e, "could not record a lost task's release");
            }
            ctx.emit(RunEvent::Task { id: id.clone() });
        }
        seen.clear();
        Ok(released)
    }

    /// Carries on every agent that holds a running task and has no live session: agents
    /// resumed while the run was paused, or left working by a stop, restart or lost session.
    /// Does nothing while the run is paused. `lease_gate` is held while it decides, as a
    /// dispatch pass does.
    ///
    /// # Errors
    /// The store failed.
    pub async fn resume_waiting(&self) -> Result<Vec<String>, SupervisorError> {
        if run_paused(&self.inner.ctx).await {
            return Ok(Vec::new());
        }
        let gate = self.lease_gate();
        let _holding = gate.lock().await;
        self.carry_waiting().await
    }

    /// [`Supervisor::resume_waiting`] with the caller holding the lease gate.
    pub(crate) async fn carry_waiting(&self) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        if run_paused(ctx).await {
            return Ok(Vec::new());
        }
        let mut resumed = Vec::new();
        for agent in ctx.store.agents(ctx.run_id).await? {
            if matches!(agent.state, AgentState::Paused | AgentState::Stopped)
                || agent.task_id.is_none()
                || self.live().contains_key(&agent.id)
            {
                continue;
            }
            if self.carry_on(&agent).await? {
                if matches!(agent.state, AgentState::Thinking | AgentState::Tool | AgentState::Queued)
                    && let Some(task) = agent.task_id.as_deref()
                {
                    self.record_recovery(&agent, task).await;
                    ctx.emit(RunEvent::Agent { id: agent.id.clone() });
                }
                resumed.push(agent.id);
            }
        }
        Ok(resumed)
    }

    /// Records that `agent`, stored in a working state with no live session, was carried on.
    async fn record_recovery(&self, agent: &AgentRow, task: &str) {
        let ctx = &self.inner.ctx;
        let doing = agent.doing.split_whitespace().collect::<Vec<_>>().join(" ");
        let doing = if doing.is_empty() { "nothing recorded".to_owned() } else { format!("doing {doing}") };
        let detail: String = format!("task {task}; prior state {}; {doing}", agent.state).chars().take(400).collect();
        tracing::info!(agent = %agent.id, %task, state = %agent.state, "resumed an agent whose session had no live process");
        let event = NewEvent {
            level: Level::Info,
            kind: "agent",
            subject: agent.id.clone(),
            title: format!("Resumed {}: its session had no live process", agent.id),
            detail,
            link: "agents",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(agent = %agent.id, error = %e, "could not record a recovery event");
        }
    }
}
