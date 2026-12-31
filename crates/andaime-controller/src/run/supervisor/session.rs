mod end;
mod follow;
mod helpers;
mod mail;

use super::{FINISHED, INBOX, Live, Mode, RETIRED, Supervisor, SupervisorError, TASK_SESSION};
use crate::run::lease::Occupancy;
use crate::run::{PauseGate, RunEvent, run_paused};
use andaime_agent::Ctl;
use andaime_store::lease::Lease;
use andaime_store::{AgentRow, AgentState, ClaimUpsert, TaskState};
use std::collections::HashSet;
use std::sync::{Arc, PoisonError};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

impl Supervisor {
    /// Starts `agent`'s session on `task`, which it has just claimed. Work the agent finished
    /// that came back (the merge gate sent it back) goes on from the agent's last session on
    /// the task, even when it did other tasks since, told why. Returns at once; the session
    /// runs in the background.
    ///
    /// # Errors
    /// The store failed, or the agent already runs a session.
    pub async fn start(&self, agent: &str, task: &str) -> Result<(), SupervisorError> {
        let row =
            self.inner.ctx.store.agent(agent).await?.ok_or_else(|| SupervisorError::NoSuchAgent(agent.to_owned()))?;
        // The dispatcher claimed the task for an idle agent; a pause, a stop or another task
        // landing between that claim and this start means no session may run.
        if row.state != AgentState::Idle || row.task_id.as_deref() != Some(task) {
            return Err(SupervisorError::NotReady {
                agent: agent.to_owned(),
                task: task.to_owned(),
                why: format!("it is {} on {:?}", row.state, row.task_id),
            });
        }
        if run_paused(&self.inner.ctx).await {
            return Err(SupervisorError::RunPaused);
        }
        let mode = self.mode(agent, task).await?;
        self.launch(agent, task, mode)
    }

    /// How `agent`'s session on `task` starts, from its last session on that task: an open one
    /// goes on, one that finished goes on told why the work came back, and otherwise (none, or
    /// it was parked or taken away) a new one starts.
    pub(super) async fn mode(&self, agent: &str, task: &str) -> Result<Mode, SupervisorError> {
        let last = self.inner.ctx.store.last_task_session(agent, TASK_SESSION, task).await?;
        Ok(match last {
            Some((n, ended)) if ended.is_empty() => Mode::Resume(n),
            Some((n, ended)) if ended == FINISHED => Mode::SentBack(n),
            _ => Mode::Fresh,
        })
    }

    /// Picks up the task `agent` holds, the way [`Supervisor::start`] would: its open session,
    /// the task it claimed before a session began, or work that came back and was claimed but
    /// not yet carried on. An agent whose task moved on is set free. Returns whether a session
    /// started.
    pub(super) async fn carry_on(&self, agent: &AgentRow) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        if run_paused(ctx).await {
            return Ok(false);
        }
        let Some(task_id) = agent.task_id.as_deref() else { return Ok(false) };
        let task = ctx.store.task(task_id).await?;
        let ours = task
            .as_ref()
            .is_some_and(|t| t.owner.as_deref() == Some(agent.id.as_str()) && matches!(t.state, TaskState::Running));
        if !ours {
            self.set_free(&agent.id).await?;
            return Ok(false);
        }
        let mode = self.mode(&agent.id, task_id).await?;
        self.launch(&agent.id, task_id, mode)?;
        Ok(true)
    }

    /// Pauses an agent now, with a reason: its session stops (it resumes from the journal
    /// later) and its task stays its own.
    ///
    /// # Errors
    /// The store failed.
    pub async fn pause(&self, agent: &str, reason: &str) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        if ctx.store.agent(agent).await?.is_none() {
            return Err(SupervisorError::NoSuchAgent(agent.to_owned()));
        }
        ctx.store.set_agent_hold(agent, AgentState::Paused, reason).await?;
        if let Some(live) = self.live().get(agent) {
            live.ctl.abort.cancel();
        }
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok(())
    }

    /// Resumes a paused or stopped agent: it carries on its task if it has one, else it is
    /// idle and the dispatcher gives it work. Returns whether it was held.
    ///
    /// A task of the agent that is still running holds its file lease again from now on:
    /// while the agent was paused the lease did not block other work, so another task whose
    /// lease overlaps it may have run meanwhile. Resume refuses with
    /// [`SupervisorError::LeaseConflict`] until no other task occupies an overlapping lease;
    /// the agent stays paused with its task and checkpoint.
    ///
    /// # Errors
    /// The store failed, or the agent's task overlaps another's lease now.
    pub async fn resume(&self, agent: &str) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(row) = ctx.store.agent(agent).await? else {
            return Err(SupervisorError::NoSuchAgent(agent.to_owned()));
        };
        if !matches!(row.state, AgentState::Paused | AgentState::Stopped) {
            return Ok(false);
        }
        // A session paused a moment ago may still be winding down.
        let gone = self.live().get(agent).map(|l| l.gone.clone());
        if let Some(gone) = gone {
            gone.cancelled().await;
        }
        let gate = self.lease_gate();
        let _holding = gate.lock().await;
        // The row may have changed while waiting.
        let Some(row) = ctx.store.agent(agent).await? else {
            return Err(SupervisorError::NoSuchAgent(agent.to_owned()));
        };
        if !matches!(row.state, AgentState::Paused | AgentState::Stopped) {
            return Ok(false);
        }
        if let Some(task_id) = row.task_id.as_deref() {
            let tasks = ctx.store.open_tasks(ctx.run_id).await?;
            let ours = tasks
                .iter()
                .find(|t| t.id == task_id && t.state == TaskState::Running && t.owner.as_deref() == Some(agent));
            if let Some(ours) = ours {
                let agents = ctx.store.agents(ctx.run_id).await?;
                let paused: HashSet<&str> = agents
                    .iter()
                    .filter(|a| a.id != agent && matches!(a.state, AgentState::Paused | AgentState::Stopped))
                    .map(|a| a.id.as_str())
                    .collect();
                let working = self.working_on();
                let occ = Occupancy::of_paused(&tasks, paused, &working, ctx.settings.lease_policy);
                if let Some(other) = occ.conflict(ours) {
                    return Err(SupervisorError::LeaseConflict {
                        agent: agent.to_owned(),
                        task: ours.id.clone(),
                        other: other.id.clone(),
                    });
                }
                // The task holds its lease again from now on: make sure its persisted claim is
                // active (a paused restart released/omitted paused-owner claims).
                let lease = Lease::of_task(ours, ctx.settings.lease_policy);
                ctx.store
                    .sync_claims(
                        ctx.run_id,
                        &[ClaimUpsert {
                            task_id: ours.id.clone(),
                            agent_id: agent.to_owned(),
                            claim: lease.claim(ours.data.claims),
                        }],
                        &[],
                    )
                    .await?;
            }
        }
        ctx.store.set_agent_hold(agent, AgentState::Idle, "").await?;
        let row = AgentRow { state: AgentState::Idle, ..row };
        // While the run is paused the agent stays idle with its task: no session starts until
        // the owner resumes the run, which carries on its task then.
        if !run_paused(ctx).await {
            self.carry_on(&row).await?;
        }
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok(true)
    }

    /// Stops `agent`'s session on `task` now, if it runs one, and takes `task` off it for
    /// good: an open session on the task is ended as `ended` so it never resumes, the agent no
    /// longer holds the task, and a pause or stop it has stays (otherwise it is idle). Used
    /// when a task is split or retired. Returns whether anything changed.
    ///
    /// Takes the lease gate for the whole operation so the dispatcher cannot observe the agent
    /// still holding the task between the session stopping and its rows being cleared.
    ///
    /// # Errors
    /// The store failed.
    pub async fn take_task(&self, agent: &str, task: &str, ended: &str) -> Result<bool, SupervisorError> {
        let gate = self.lease_gate();
        let _holding = gate.lock().await;
        self.take_task_under_gate(agent, task, ended).await
    }

    /// [`Supervisor::take_task`] for a caller that already holds [`Supervisor::lease_gate`]
    /// (the owner's reassign/retire handlers).
    ///
    /// # Errors
    /// The store failed.
    pub async fn take_task_under_gate(&self, agent: &str, task: &str, ended: &str) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(row) = ctx.store.agent(agent).await? else { return Ok(false) };
        let row_on_task = row.task_id.as_deref() == Some(task);
        let live_on_task = self.live().get(agent).is_some_and(|l| l.task == task);
        if !row_on_task && !live_on_task && row.session == 0 {
            return Ok(false);
        }
        // Clear the agent's task and end its open session BEFORE stopping the session. The
        // session's end emits an Agent event that wakes the dispatcher; if the agent still named
        // the task then, `carry_on` would see the Running task owned by it and relaunch a ghost
        // session on work that was split or retired (the builder-03 race).
        let mut changed = false;
        if row_on_task {
            ctx.store.set_agent_work(agent, None, None).await?;
            if !matches!(row.state, AgentState::Paused | AgentState::Stopped) {
                ctx.store.set_agent_activity(agent, AgentState::Idle, "").await?;
            }
            changed = true;
        }
        if row.session > 0
            && let Some(s) = ctx.store.agent_session(agent, row.session).await?
            && s.task_id.as_deref() == Some(task)
            && s.ended.is_empty()
        {
            ctx.store.end_agent_session(agent, row.session, ended).await?;
            changed = true;
        }
        if changed {
            ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        }
        if live_on_task {
            self.stop_session(agent).await;
        }
        // Whoever gets the task next starts from what this agent has. Nobody gets a retired one.
        if ended != RETIRED
            && let Some(worker) = row.worker_id.as_deref()
        {
            self.keep_work(&row, worker, task, ended).await;
        }
        // Re-read: a session that was still setting up as it stopped may have written its rows
        // after the first clear. Clear them again so nothing can resume on the taken task.
        let Some(row) = ctx.store.agent(agent).await? else { return Ok(changed) };
        let mut after = false;
        if row.task_id.as_deref().is_none_or(|t| t == task) {
            if row.task_id.is_some() {
                ctx.store.set_agent_work(agent, None, None).await?;
                after = true;
            }
            if !matches!(row.state, AgentState::Idle | AgentState::Paused | AgentState::Stopped) {
                ctx.store.set_agent_activity(agent, AgentState::Idle, "").await?;
                after = true;
            }
        }
        if row.session > 0
            && let Some(s) = ctx.store.agent_session(agent, row.session).await?
            && s.task_id.as_deref() == Some(task)
            && s.ended.is_empty()
        {
            ctx.store.end_agent_session(agent, row.session, ended).await?;
            after = true;
        }
        if after {
            ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        }
        Ok(changed || after)
    }

    /// Holds an agent for the owner: paused or stopped, with a reason. Its session, if it runs
    /// one, stops at its next turn boundary and resumes from the journal when the agent is
    /// resumed; its task stays its own. An agent the supervisor does not run (the center's)
    /// learns of the hold from the store and the event. Returns whether a session runs.
    ///
    /// # Errors
    /// There is no such agent, or the store failed.
    pub async fn hold(&self, agent: &str, state: AgentState, reason: &str) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        if ctx.store.agent(agent).await?.is_none() {
            return Err(SupervisorError::NoSuchAgent(agent.to_owned()));
        }
        ctx.store.set_agent_hold(agent, state, reason).await?;
        let stop = self.live().get(agent).map(|l| l.ctl.stop.clone());
        if let Some(stop) = &stop {
            stop.cancel();
        }
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok(stop.is_some())
    }

    /// Stops `agent`'s session now, if it runs one, and waits until it has ended. Its rows stay
    /// as they are.
    pub async fn stop_session(&self, agent: &str) {
        let gone = self.live().get(agent).map(|l| {
            l.ctl.abort.cancel();
            l.gone.clone()
        });
        if let Some(gone) = gone {
            gone.cancelled().await;
        }
    }

    /// Waits until `agent` runs no session.
    pub async fn session_ended(&self, agent: &str) {
        let gone = self.live().get(agent).map(|l| l.gone.clone());
        if let Some(gone) = gone {
            gone.cancelled().await;
        }
    }

    async fn set_free(&self, agent: &str) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        ctx.store.set_agent_work(agent, None, None).await?;
        ctx.store.set_agent_activity(agent, AgentState::Idle, "").await?;
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok(())
    }

    /// Registers the session and runs it in the background.
    fn launch(&self, agent: &str, task: &str, mode: Mode) -> Result<(), SupervisorError> {
        // Subscribe synchronously, before the session runs, so no close event is missed.
        let notify_events = self.inner.ctx.events.subscribe();
        let generation = {
            let mut g = self.inner.next_generation.lock().unwrap_or_else(PoisonError::into_inner);
            *g += 1;
            *g
        };
        if self.inner.closing.is_cancelled() {
            return Err(SupervisorError::Closing);
        }
        let (tx, rx) = mpsc::channel(INBOX);
        let ctl = Ctl {
            stop: CancellationToken::new(),
            abort: self.inner.ctx.shutdown.child_token(),
            gate: Some(Arc::new(PauseGate::new(self.inner.ctx.clone()))),
            ..Ctl::default()
        };
        let gone = CancellationToken::new();
        let notify_tx = tx.clone();
        {
            let mut live = self.live();
            if live.contains_key(agent) {
                return Err(SupervisorError::Busy(agent.to_owned()));
            }
            let entry = Live { generation, task: task.to_owned(), ctl: ctl.clone(), inbox: tx, gone: gone.clone() };
            live.insert(agent.to_owned(), entry);
        }
        let this = self.clone();
        let (agent, task) = (agent.to_owned(), task.to_owned());
        let gone_drive = gone.clone();
        self.inner.tracker.spawn(async move {
            this.drive(&agent, &task, mode, ctl, rx, notify_tx, notify_events, gone_drive).await;
            let mut live = this.live();
            if live.get(&agent).is_some_and(|l| l.generation == generation) {
                live.remove(&agent);
            }
            drop(live);
            gone.cancel();
            // The agent and its task may be handed out again now.
            this.inner.ctx.emit(RunEvent::Agent { id: agent });
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive(
        &self,
        agent: &str,
        task: &str,
        mode: Mode,
        ctl: Ctl,
        mut inbox: mpsc::Receiver<String>,
        notify_tx: mpsc::Sender<String>,
        notify_events: broadcast::Receiver<RunEvent>,
        gone: CancellationToken,
    ) {
        let (session, number, announced) = match self.prepare(agent, task, mode, &ctl).await {
            Ok(s) => s,
            Err(e) if ctl.abort.is_cancelled() => {
                tracing::info!(%agent, %task, error = %e, "a session was stopped before it began");
                return;
            }
            Err(e @ SupervisorError::NotReady { .. }) => {
                tracing::info!(%agent, %task, error = %e, "the task moved on before its session began");
                if let Err(e) = self.let_go(agent, task).await {
                    tracing::error!(%agent, %task, error = %e, "could not free an agent of a task that moved on");
                }
                return;
            }
            Err(e @ SupervisorError::WorkerUnavailable { .. }) => {
                tracing::info!(%agent, %task, error = %e, "a session waits for a worker with room on its disk");
                self.worker_unavailable(agent, task, mode, &e).await;
                return;
            }
            Err(e) => {
                tracing::warn!(%agent, %task, error = %e, "a session could not start");
                self.not_started(agent, task, mode, &e.to_string()).await;
                return;
            }
        };
        tracing::info!(%agent, %task, session = number, ?mode, "session started");
        self.deliver_mail(agent, task).await;
        // Start the notifier only after the packet/history is known, so its initial scan cannot
        // double-notify a close already announced there. Wait for that scan before the session
        // drains its inbox at the first turn boundary.
        if !self.inner.closing.is_cancelled() {
            let (ready_tx, ready_rx) = oneshot::channel();
            {
                let notify = self.clone();
                let (notify_task, notify_gone) = ((agent.to_owned(), task.to_owned()), gone.clone());
                self.inner.tracker.spawn(async move {
                    notify
                        .notify_helper_closes(notify_tx, notify_task, notify_gone, notify_events, announced, ready_tx)
                        .await;
                });
            }
            let _ = ready_rx.await;
        }
        let ended = session.run(&mut inbox, &ctl).await;
        tracing::info!(%agent, %task, session = number, ?ended, "session ended");
        if let Err(e) = self.ended(agent, task, number, &ended).await {
            tracing::error!(%agent, %task, error = %e, "could not record how a session ended");
        }
    }
}
