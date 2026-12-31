//! How a session ends: what becomes of its agent, its task and its work.

use crate::run::supervisor::{FINISHED, MOVED_ON, Mode, Supervisor, SupervisorError, WORKER_UNAVAILABLE_PREFIX};
use crate::run::{RunEvent, repo};
use andaime_agent::Ended;
use andaime_store::{AgentRow, AgentState, OutOfTurns, StoreError, TaskState};
use std::time::Duration;

/// How long pushing the work of a session that ended early may take: the task waits for it.
const KEEP_TIMEOUT: Duration = Duration::from_secs(30);

/// So many sessions may use all their turns on one task before it is held.
const WORN_OUT: u32 = 3;

impl Supervisor {
    /// A session that could not start because its worker had no room (a full disk or a
    /// quarantine): a new task goes back to the queue and the agent stays free, so it is tried
    /// again once a worker with room exists; a session going on keeps its task and waits paused
    /// with a resumable hold. Real task errors keep going through [`Self::not_started`].
    pub(in crate::run::supervisor) async fn worker_unavailable(
        &self,
        agent: &str,
        task: &str,
        mode: Mode,
        error: &SupervisorError,
    ) {
        let ctx = &self.inner.ctx;
        match mode {
            Mode::Fresh => {
                if let Err(e) = ctx.store.release_agent_task(agent, task).await {
                    tracing::error!(%agent, %task, error = %e, "could not requeue a task whose worker had no room");
                }
                tracing::info!(%agent, %task, error = %error, "the task goes back to the queue: its worker had no room");
                ctx.emit(RunEvent::Task { id: task.to_owned() });
                ctx.emit(RunEvent::Agent { id: agent.to_owned() });
            }
            Mode::Resume(_) | Mode::SentBack(_) => {
                let reason: String = format!("{WORKER_UNAVAILABLE_PREFIX}{error}").chars().take(300).collect();
                if let Err(e) = ctx.store.set_agent_hold(agent, AgentState::Paused, &reason).await {
                    tracing::error!(%agent, %task, error = %e, "could not hold a session waiting for a worker");
                }
                ctx.emit(RunEvent::Agent { id: agent.to_owned() });
            }
        }
    }

    /// A session that could not start: a new task goes back to the queue (if it is still the
    /// agent's), and the agent is paused so the same failure does not repeat on every task.
    /// Work that goes on keeps its task: the agent tries again when it is resumed.
    pub(super) async fn not_started(&self, agent: &str, task: &str, mode: Mode, reason: &str) {
        let ctx = &self.inner.ctx;
        let reason = format!("could not start on {task}: {reason}");
        let result = if mode == Mode::Fresh {
            ctx.store.park_agent(agent, task, None, &reason).await.map(drop)
        } else {
            ctx.store.set_agent_hold(agent, AgentState::Paused, &reason).await
        };
        if let Err(e) = result {
            tracing::error!(%agent, %task, error = %e, "could not release a task");
        }
        ctx.emit(RunEvent::Task { id: task.to_owned() });
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        ctx.emit(RunEvent::Escalation { agent: agent.to_owned(), reason });
    }

    pub(super) async fn ended(&self, agent: &str, task: &str, session: u32, ended: &Ended) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        match ended {
            Ended::Finished => {
                // Only work that is still the agent's can come back to this conversation. A task
                // that was handed back or taken away starts afresh, whoever gets it next.
                let row = ctx.store.task(task).await?;
                let delivered = row.is_some_and(|t| {
                    t.owner.as_deref() == Some(agent)
                        && matches!(t.state, TaskState::Gate | TaskState::Merged | TaskState::SentBack)
                });
                let how = if delivered { FINISHED } else { MOVED_ON };
                ctx.store.end_agent_session(agent, session, how).await?;
                self.let_go(agent, task).await?;
            }
            Ended::Parked { reason } => self.park(agent, task, session, "parked", reason).await?,
            Ended::OutOfTurns => self.out_of_turns(agent, task, session).await?,
            // Open: it resumes from the journal (after a restart, or when resumed).
            Ended::Stopped => {}
            Ended::Failed { reason } => {
                let reason = format!("the session failed: {reason}");
                ctx.store.set_agent_hold(agent, AgentState::Paused, &reason).await?;
                ctx.emit(RunEvent::Agent { id: agent.to_owned() });
                ctx.emit(RunEvent::Escalation { agent: agent.to_owned(), reason });
            }
        }
        Ok(())
    }

    /// Ends a session that used all its turns. That says something about the task and nothing about the
    /// agent, which is free at once. What it made is pushed, so whoever takes the task next goes on from
    /// there; a task that wears out one session after the other is held.
    pub(in crate::run::supervisor) async fn out_of_turns(
        &self,
        agent: &str,
        task: &str,
        session: u32,
    ) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        if let Some(row) = ctx.store.agent(agent).await?
            && let Some(worker) = row.worker_id.as_deref()
        {
            self.keep_work(&row, worker, task, "out_of_turns").await;
        }
        let reason = format!("used {} turns on {task} without finishing", ctx.settings.max_turns);
        let reason = match ctx.store.out_of_turns(agent, task, session, &reason, WORN_OUT).await? {
            OutOfTurns::MovedOn => reason,
            OutOfTurns::Queued => format!("{reason}; another session goes on from its work"),
            OutOfTurns::Held => format!(
                "{reason}, as others did before. The task is held: it may be too large, or not possible as it is written"
            ),
        };
        tracing::info!(%agent, %task, %reason, "a session used all its turns");
        ctx.emit(RunEvent::Task { id: task.to_owned() });
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        ctx.emit(RunEvent::Escalation { agent: agent.to_owned(), reason });
        Ok(())
    }

    /// Frees `agent` of `task`, unless it has another task by now.
    pub(super) async fn let_go(&self, agent: &str, task: &str) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        let row = ctx.store.agent(agent).await?;
        if row.is_some_and(|a| a.task_id.is_some_and(|t| t != task)) {
            return Ok(());
        }
        ctx.store.set_agent_work(agent, None, None).await?;
        ctx.store.set_agent_activity(agent, AgentState::Idle, "").await?;
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok(())
    }

    /// Ends a session that gave up, pauses its agent and puts its task back in the queue: only
    /// if the task is still the agent's, so a session that outlived its claim never takes the
    /// task from the agent that has it now.
    ///
    /// The work so far is pushed first: once the task is back in the queue, another agent starts
    /// from its branch.
    pub(in crate::run::supervisor) async fn park(
        &self,
        agent: &str,
        task: &str,
        session: u32,
        how: &str,
        reason: &str,
    ) -> Result<(), StoreError> {
        let ctx = &self.inner.ctx;
        if let Some(row) = ctx.store.agent(agent).await?
            && let Some(worker) = row.worker_id.as_deref()
        {
            self.keep_work(&row, worker, task, how).await;
        }
        if !ctx.store.park_agent(agent, task, Some((session, how)), reason).await? {
            tracing::info!(%agent, %task, "a parked session's task had moved on; it stays where it is");
        }
        ctx.emit(RunEvent::Task { id: task.to_owned() });
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        ctx.emit(RunEvent::Escalation { agent: agent.to_owned(), reason: reason.to_owned() });
        Ok(())
    }

    /// Commits and pushes what `agent` has of `task` in its checkout on `worker`, while the task
    /// is still its own: an agent whose task went to another must not write to the branch. `how`
    /// says in the commit why. Nothing depends on it: a worker that is away holds nobody up.
    pub(in crate::run::supervisor) async fn keep_work(&self, agent: &AgentRow, worker: &str, task: &str, how: &str) {
        let ctx = &self.inner.ctx;
        let (agent, cluster) = (agent.id.as_str(), agent.cluster.as_str());
        let row = match ctx.store.task(task).await {
            Ok(row) => row.filter(|t| t.state == TaskState::Running && t.owner.as_deref() == Some(agent)),
            Err(e) => {
                tracing::warn!(%agent, %task, error = %e, "could not read a task to keep its work");
                return;
            }
        };
        let Some(row) = row else { return };
        if !self.inner.link.online().iter().any(|w| w == worker) {
            tracing::warn!(%agent, %task, %worker, "the worker is away, so the work so far stays in its checkout");
            return;
        }
        // In the agent's sandbox: nothing it left running writes while its work is committed.
        let sandbox = match self.sandbox_on(agent, cluster, worker) {
            Ok(sandbox) => sandbox,
            Err(e) => {
                tracing::warn!(%agent, %task, how, error = %e, "the work of a session was not kept");
                return;
            }
        };
        let id = format!("keep.{}", repo::new_ulid());
        let exec = repo::commit_exec(
            id.clone(),
            worker,
            &crate::run::host::task_dir(agent, task),
            &repo::task_branch(&row),
            &format!("{task}: work so far ({how})"),
            agent,
            agent,
        );
        let kept = repo::run(self.inner.link.as_ref(), exec, sandbox, &ctx.shutdown);
        match tokio::time::timeout(KEEP_TIMEOUT, kept).await {
            Ok(Ok(_)) => tracing::info!(%agent, %task, how, "kept the work of a session that ended early"),
            Ok(Err(e)) => tracing::warn!(%agent, %task, how, error = %e, "the work of a session was not kept"),
            Err(_) => {
                self.inner.link.cancel_exec(&id).await;
                tracing::warn!(%agent, %task, how, "keeping the work of a session took too long");
            }
        }
    }
}
