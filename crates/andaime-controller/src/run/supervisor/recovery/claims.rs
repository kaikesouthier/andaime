//! The lease claims at a start: made to fit the tasks again, and of two that collide one goes back to the queue.

use crate::run::RunEvent;
use crate::run::dispatch::priority_of;
use crate::run::supervisor::{Supervisor, SupervisorError};
use andaime_store::lease::{Lease, hard_conflict};
use andaime_store::{AgentRow, AgentState, ClaimUpsert, LeasePolicy, Level, NewEvent, TaskRow, TaskState, now_ms};
use std::collections::{HashMap, HashSet};

/// The run's tasks with their leases, and who holds nothing now.
struct Claims<'a> {
    tasks: &'a [TaskRow],
    policy: LeasePolicy,
    leases: HashMap<&'a str, Lease>,
    /// The agents that are paused or stopped.
    paused: HashSet<&'a str>,
}

impl<'a> Claims<'a> {
    fn new(tasks: &'a [TaskRow], agents: &'a [AgentRow], policy: LeasePolicy) -> Self {
        let paused = agents.iter().filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped));
        Self {
            tasks,
            policy,
            leases: tasks.iter().map(|t| (t.id.as_str(), Lease::of_task(t, policy))).collect(),
            paused: paused.map(|a| a.id.as_str()).collect(),
        }
    }

    fn lease(&self, task: &TaskRow) -> Lease {
        self.leases.get(task.id.as_str()).cloned().unwrap_or_else(|| Lease::of_task(task, self.policy))
    }

    /// Whether `task` holds its lease now.
    ///
    /// A running task whose owner is paused or stopped holds nothing now (the oracle's rule):
    /// it is left out of the sync, so its stale claim is released, and out of the conflict
    /// validation. Gate and sent-back tasks always hold their reservation.
    fn holds(&self, task: &TaskRow) -> bool {
        match task.state {
            TaskState::Gate | TaskState::SentBack => true,
            TaskState::Running => !task.owner.as_deref().is_some_and(|owner| self.paused.contains(owner)),
            _ => false,
        }
    }

    /// The claims there have to be.
    fn wanted(&self) -> Vec<ClaimUpsert> {
        let holders = self.tasks.iter().filter(|t| self.holds(t));
        holders
            .map(|t| ClaimUpsert {
                task_id: t.id.clone(),
                agent_id: t.owner.clone().unwrap_or_default(),
                claim: self.lease(t).claim(t.data.claims),
            })
            .collect()
    }

    /// Every running task whose lease hard-conflicts with that of one before it, and that one. Those at the
    /// gate or sent back come first, then the running ones in the order of dispatch.
    fn losers(&self) -> Vec<(&'a TaskRow, &'a TaskRow)> {
        let tasks = self.tasks.iter();
        let mut accepted: Vec<&TaskRow> =
            tasks.filter(|t| matches!(t.state, TaskState::Gate | TaskState::SentBack)).collect();
        accepted.sort_by(|a, b| a.id.cmp(&b.id));
        let mut losers = Vec::new();
        for task in self.running_in_order() {
            let lease = self.lease(task);
            if lease.read_only {
                accepted.push(task);
                continue;
            }
            let holder = accepted.iter().copied().find(|holder| {
                let other = self.lease(holder);
                !other.read_only && hard_conflict(&other, &lease)
            });
            if let Some(holder) = holder {
                losers.push((task, holder));
            } else {
                accepted.push(task);
            }
        }
        losers
    }

    /// The running tasks that hold their lease, in the order of dispatch.
    fn running_in_order(&self) -> Vec<&'a TaskRow> {
        let mut running: Vec<&TaskRow> =
            self.tasks.iter().filter(|t| t.state == TaskState::Running && self.holds(t)).collect();
        running.sort_by(|a, b| {
            priority_of(&a.priority)
                .cmp(&priority_of(&b.priority))
                .then(a.seq.cmp(&b.seq))
                .then_with(|| a.id.cmp(&b.id))
        });
        running
    }
}

impl Supervisor {
    /// Rebuilds missing/stale active claims for the run's live work, releases claims of tasks
    /// that no longer hold, and releases any later conflicting task back to the queue. Runs on
    /// every startup regardless of the run's paused flag; repeating it changes nothing.
    pub(super) async fn sync_and_validate_claims(&self) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let tasks = ctx.store.open_tasks(ctx.run_id).await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let claims = Claims::new(&tasks, &agents, ctx.settings.lease_policy);
        let wanted = claims.wanted();
        let kept: HashSet<&str> = wanted.iter().map(|claim| claim.task_id.as_str()).collect();
        let active = ctx.store.claim_rows(ctx.run_id).await?;
        let release: Vec<String> =
            active.iter().filter(|row| !kept.contains(row.task_id.as_str())).map(|row| row.task_id.clone()).collect();
        ctx.store.sync_claims(ctx.run_id, &wanted, &release).await?;

        for (loser, holder) in claims.losers() {
            self.requeue_loser(loser, holder).await?;
        }
        // Observable marker of this startup's validation; a retry runs the idempotent steps again.
        let marker = format!("claims_validated.{}", ctx.run_id);
        ctx.store.set_meta(&marker, &now_ms().to_string()).await?;
        Ok(())
    }

    /// Puts `loser` back in the queue and releases its agent: its lease collides with that of `holder`.
    async fn requeue_loser(&self, loser: &TaskRow, holder: &TaskRow) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(owner) = loser.owner.clone() else { return Ok(()) };
        if !ctx.store.release_task(&loser.id, &owner).await? {
            return Ok(());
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
        Ok(())
    }
}
