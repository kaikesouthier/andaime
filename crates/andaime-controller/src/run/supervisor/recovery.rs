use super::{Supervisor, SupervisorError};
use crate::run::dispatch::priority_of;
use crate::run::{RunEvent, run_paused};
use andaime_store::lease::{Lease, hard_conflict};
use andaime_store::{AgentRow, AgentState, ClaimUpsert, Level, NewEvent, TaskRow, TaskState, now_ms};
use std::collections::{HashMap, HashSet};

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

    /// Rebuilds missing/stale active claims for the run's live work, releases claims of tasks
    /// that no longer hold, and releases any later conflicting task back to the queue. Runs on
    /// every startup regardless of the run's paused flag; repeating it changes nothing.
    async fn sync_and_validate_claims(&self) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let tasks = ctx.store.tasks(ctx.run_id).await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let policy = ctx.settings.lease_policy;
        let paused: HashSet<String> = agents
            .iter()
            .filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped))
            .map(|a| a.id.clone())
            .collect();
        // A running task whose owner is paused or stopped holds nothing now (the oracle's rule):
        // it is left out of the sync, so its stale claim is released, and out of the conflict
        // validation. Gate and sent-back tasks always hold their reservation.
        let claimable = |t: &TaskRow| match t.state {
            TaskState::Gate | TaskState::SentBack => true,
            TaskState::Running => !t.owner.as_deref().is_some_and(|owner| paused.contains(owner)),
            _ => false,
        };
        let leases: HashMap<&str, Lease> = tasks.iter().map(|t| (t.id.as_str(), Lease::of_task(t, policy))).collect();
        let mut upserts = Vec::new();
        let mut upsert_ids: HashSet<&str> = HashSet::new();
        for t in tasks.iter().filter(|t| claimable(t)) {
            let lease = leases.get(t.id.as_str()).cloned().unwrap_or_else(|| Lease::of_task(t, policy));
            upserts.push(ClaimUpsert {
                task_id: t.id.clone(),
                agent_id: t.owner.clone().unwrap_or_default(),
                claim: lease.claim(t.data.claims),
            });
            upsert_ids.insert(t.id.as_str());
        }
        let active = ctx.store.claim_rows(ctx.run_id).await?;
        let release: Vec<String> = active
            .iter()
            .filter(|row| !upsert_ids.contains(row.task_id.as_str()))
            .map(|row| row.task_id.clone())
            .collect();
        ctx.store.sync_claims(ctx.run_id, &upserts, &release).await?;

        let mut accepted: Vec<&TaskRow> =
            tasks.iter().filter(|t| matches!(t.state, TaskState::Gate | TaskState::SentBack)).collect();
        accepted.sort_by(|a, b| a.id.cmp(&b.id));
        let mut running: Vec<&TaskRow> =
            tasks.iter().filter(|t| t.state == TaskState::Running && claimable(t)).collect();
        running.sort_by(|a, b| {
            priority_of(&a.priority)
                .cmp(&priority_of(&b.priority))
                .then(a.seq.cmp(&b.seq))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut losers: Vec<(&TaskRow, &TaskRow)> = Vec::new();
        for task in running {
            let lease = leases.get(task.id.as_str()).cloned().unwrap_or_else(|| Lease::of_task(task, policy));
            if lease.read_only {
                accepted.push(task);
                continue;
            }
            let holder = accepted.iter().copied().find(|holder| {
                let other = leases.get(holder.id.as_str()).cloned().unwrap_or_else(|| Lease::of_task(holder, policy));
                !other.read_only && hard_conflict(&other, &lease)
            });
            if let Some(holder) = holder {
                losers.push((task, holder));
            } else {
                accepted.push(task);
            }
        }
        for (loser, holder) in losers {
            let Some(owner) = loser.owner.clone() else { continue };
            if !ctx.store.release_task(&loser.id, &owner).await? {
                continue;
            }
            if let Some(agent) = ctx.store.agent(&owner).await?
                && agent.task_id.as_deref() == Some(loser.id.as_str())
            {
                ctx.store.set_agent_work(&owner, None, None).await?;
                if !matches!(agent.state, AgentState::Paused | AgentState::Stopped) {
                    ctx.store.set_agent_activity(&owner, AgentState::Idle, "").await?;
                }
            }
            let event = NewEvent {
                level: Level::Warn,
                kind: "lease",
                subject: loser.id.clone(),
                title: format!("{} went back to the queue on restart", loser.id),
                detail: format!("its lease overlaps {}'s", holder.id),
                link: "tasks",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(task = %loser.id, error = %e, "could not record the restart lease release");
            }
            tracing::warn!(
                task = %loser.id,
                holder = %holder.id,
                "a conflicting task went back to the queue on restart"
            );
            ctx.emit(RunEvent::Task { id: loser.id.clone() });
            ctx.emit(RunEvent::Agent { id: owner });
        }
        // Observable marker of this startup's validation; a retry runs the idempotent steps again.
        let marker = format!("claims_validated.{}", ctx.run_id);
        ctx.store.set_meta(&marker, &now_ms().to_string()).await?;
        Ok(())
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
