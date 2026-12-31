//! Agents leave a worker that goes, and go on elsewhere where their work was left.

use super::agents_at_work;
use super::choose::HubWorker;
use crate::run::host::{evacuated_from, gone_with};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::prove::ahead;
use crate::run::supervisor::{
    EVACUATION_CHECKPOINT_FAILED, EVACUATION_NO_ALTERNATIVE, EVACUATION_PAUSED_PREFIX, Evacuation, Mode, Supervisor,
    SupervisorError, WORKER_UNAVAILABLE_PREFIX,
};
use crate::run::{RunEvent, repo, run_paused};
use andaime_proto::SandboxCaps;
use andaime_store::{AgentRow, AgentState, Level, NewEvent, StoreError, now_ms};
use futures::{FutureExt as _, StreamExt as _, stream};
use std::collections::{BTreeSet, HashMap};
use std::sync::PoisonError;

/// So many agents of a run leave at once. Saving the work of one can take more than a minute. Seen live: 45 agents left
/// a worker one after another, which took 19 minutes, and all calls of those that waited for their turn were held.
const LEAVE_AT_ONCE: usize = 8;

/// How a worker says that an agent has nothing there: it has not begun, or its folder was cleared away.
const NO_CHECKOUT: &str = "is not a checkout on this worker";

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
        // Decide who can leave under the hub's placement lock, as placement and a pool scale do,
        // so no other run takes the same room meanwhile. Checkpointing runs outside the lock;
        // each move checks its destination again under the lock before it takes it.
        let leaving: Vec<AgentRow> = {
            let _placing = ctx.hub.placing().await;
            // Healthy alternatives: self.workers() excludes draining, quarantined and excluded ones.
            let alternatives: Vec<(String, SandboxCaps)> =
                self.workers().into_iter().filter(|(w, _)| w != worker).collect();
            let hub = self.hub_workers();
            let others = self.others_agents().await?;
            let agents = ctx.store.agents(ctx.run_id).await?;
            let load = self.loads(&alternatives, &hub, &others, &agents).await?;
            let working = agents_at_work(&others, &agents);
            let on_worker: Vec<AgentRow> = agents
                .into_iter()
                .filter(|a| a.worker_id.as_deref() == Some(worker) && a.cluster != CONTROL_CLUSTER && !a.is_retired())
                .filter(|a| !busy.contains(&a.id))
                .collect();
            let mut leaving = Vec::new();
            for agent in on_worker {
                if self.target(&agent, &alternatives, &hub, &working, &load).is_none() {
                    self.stay_without_alternative(&agent, worker, &mut report).await?;
                    continue;
                }
                leaving.push(agent);
            }
            leaving
        };
        let moves: Vec<_> = leaving.iter().map(|agent| self.move_to(agent, worker).boxed()).collect();
        let (mut moves, mut failed) = (stream::iter(moves).buffer_unordered(LEAVE_AT_ONCE), None);
        while let Some(left) = moves.next().await {
            match left {
                Ok(one) => report.add(one),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        self.end_evacuation(worker, &report).await;
        Ok(report)
    }

    /// Moves `agent` from `worker` to where it can go now. Its work is checkpointed first,
    /// outside the hub's placement lock; the destination is chosen and taken again under it.
    async fn move_to(&self, agent: &AgentRow, worker: &str) -> Result<Evacuation, SupervisorError> {
        let mut report = Evacuation::default();
        if !self.checkpoint(agent, worker, &mut report).await? {
            return Ok(report);
        }
        if !self.assign_moved(agent, worker, &mut report).await? {
            return Ok(report);
        }
        report.moved = 1;
        let now = self.inner.ctx.store.agent(&agent.id).await?;
        let held = |now: &AgentRow| matches!(now.state, AgentState::Paused | AgentState::Stopped);
        if let Some(now) = now.filter(|now| !held(now))
            && let Err(e) = self.carry_on(&now).await
        {
            // It is asked once more when all have left.
            tracing::warn!(agent = %agent.id, error = %e, "an agent that left a worker could not go on at once");
        }
        Ok(report)
    }

    /// Picks `agent`'s destination again under the hub's placement lock, after its work was
    /// checkpointed, and moves it there. Holds it here if no healthy alternative can take it now.
    async fn assign_moved(
        &self,
        agent: &AgentRow,
        worker: &str,
        report: &mut Evacuation,
    ) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        let _placing = ctx.hub.placing().await;
        let Some(current) = ctx.store.agent(&agent.id).await? else { return Ok(false) };
        if current.worker_id.as_deref() != Some(worker) || current.is_retired() {
            return Ok(false);
        }
        let alternatives: Vec<(String, SandboxCaps)> =
            self.workers().into_iter().filter(|(w, _)| w != worker).collect();
        let hub = self.hub_workers();
        let others = self.others_agents().await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let load = self.loads(&alternatives, &hub, &others, &agents).await?;
        let working = agents_at_work(&others, &agents);
        let Some(target) = self.target(&current, &alternatives, &hub, &working, &load) else {
            self.stay_without_alternative(&current, worker, report).await?;
            return Ok(false);
        };
        self.move_checkpointed(&current, worker, target).await?;
        Ok(true)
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
            let reason = no_alternative_reason(worker);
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
        match self.try_checkpoint(agent, worker).await? {
            Checkpointed::Pushed => Ok(true),
            Checkpointed::Skipped => Ok(false),
            Checkpointed::Failed(reason) => {
                self.hold_here(agent, &reason, report).await?;
                report.errors.push(format!("{}: {reason}", agent.id));
                Ok(false)
            }
        }
    }

    /// Pushes what `agent` has of its task on `worker`, without changing its hold on failure. One
    /// with no checkout there has nothing to push; one whose task moved on is skipped.
    async fn try_checkpoint(&self, agent: &AgentRow, worker: &str) -> Result<Checkpointed, SupervisorError> {
        let ctx = &self.inner.ctx;
        if self.live().contains_key(&agent.id) {
            self.stop_session(&agent.id).await;
        }
        self.give_up_calls(worker, &agent.id, &evacuated_from(worker)).await?;
        let Some(task_id) = agent.task_id.as_deref() else { return Ok(Checkpointed::Pushed) };
        let Some(task) = ctx.store.task(task_id).await? else { return Ok(Checkpointed::Skipped) };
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
            Ok(_) => Ok(Checkpointed::Pushed),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            Err(e) => {
                let failed = repo::first_line(&e.to_string());
                if failed.contains(NO_CHECKOUT) {
                    return Ok(Checkpointed::Pushed);
                }
                Ok(Checkpointed::Failed(checkpoint_failed_reason(worker, &failed)))
            }
        }
    }

    /// Whether `worker` can take agents now: connected and taking work, and not short of disk.
    fn worker_has_room(&self, worker: &str, hub: &HashMap<String, HubWorker>) -> bool {
        if hub.get(worker).is_some_and(|h| h.short_of_disk) {
            return false;
        }
        // A connected worker in the hub also says whether it drains or is quarantined; a fake
        // link with no hub connection is judged by its own online list alone.
        if let Some(live) = self.inner.ctx.hub.live_workers().into_iter().find(|w| w.id == worker) {
            return !live.draining && !live.short_of_disk() && self.workers().iter().any(|(w, _)| w == worker);
        }
        self.workers().iter().any(|(w, _)| w == worker)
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

    /// Tells the owner that `agents` of `worker` can go nowhere else, at most once per quiet
    /// period for this run: the hold resumes by itself when a worker has room.
    async fn say_no_alternative(&self, worker: &str, agents: u32) {
        let now = now_ms();
        let told = {
            let mut last = self.inner.evac_told.lock().unwrap_or_else(PoisonError::into_inner);
            let quiet =
                last.get(worker).is_some_and(|at| now.saturating_sub(*at) < crate::run::supervisor::NO_ALT_QUIET_MS);
            if !quiet {
                last.insert(worker.to_owned(), now);
            }
            quiet
        };
        if told {
            return;
        }
        let event = NewEvent {
            level: Level::Warn,
            kind: "worker",
            subject: worker.to_owned(),
            title: format!("Worker {worker} has no healthy alternative for {agents} agent(s)"),
            detail: "They wait paused with their tasks and checkouts and go on by themselves as soon as another \
                     healthy worker can take them or this one is repaired and undrained."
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
        // Choose who can leave under the hub's placement lock, as placement does; each one
        // chooses and takes its destination again under the lock before it moves.
        let leaving: Vec<AgentRow> = {
            let _placing = ctx.hub.placing().await;
            let mut workers = self.workers();
            workers.retain(|(w, _)| w != worker && !just_back.contains(w));
            if workers.is_empty() || run_paused(ctx).await {
                return Ok(Vec::new());
            }
            let hub = self.hub_workers();
            let others = self.others_agents().await?;
            let agents = ctx.store.agents(ctx.run_id).await?;
            let load = self.loads(&workers, &hub, &others, &agents).await?;
            let working = agents_at_work(&others, &agents);
            let mut leaving = Vec::new();
            for agent in agents.iter().filter(|a| goes_on_at(a, worker)) {
                if self.target(agent, &workers, &hub, &working, &load).is_none() {
                    continue;
                }
                if ctx.hub.is_connected(worker) {
                    break;
                }
                leaving.push(agent.clone());
            }
            leaving
        };
        let mut left = Vec::new();
        let mut stopped = false;
        for agent in &leaving {
            if ctx.hub.is_connected(worker) {
                break;
            }
            stopped = true;
            match self.leave(agent, worker, just_back).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    tracing::warn!(agent = %agent.id, %worker, error = %e, "an agent could not leave a worker that is gone");
                    continue;
                }
            }
            left.push(agent.id.clone());
        }
        if stopped && let Err(e) = self.carry_waiting().await {
            tracing::warn!(%worker, error = %e, "could not carry on the agents of a worker that is gone");
        }
        Ok(left)
    }

    /// Moves `agent` from `worker`, which is gone, to the best healthy alternative now, under
    /// the hub's placement lock. Returns whether it did: its session may have ended as it was
    /// stopped, with its task or with a hold.
    async fn leave(
        &self,
        agent: &AgentRow,
        worker: &str,
        just_back: &BTreeSet<String>,
    ) -> Result<bool, SupervisorError> {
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
        let _placing = ctx.hub.placing().await;
        if ctx.hub.is_connected(worker) {
            return Ok(false);
        }
        let mut workers = self.workers();
        workers.retain(|(w, _)| w != worker && !just_back.contains(w));
        if workers.is_empty() || run_paused(ctx).await {
            return Ok(false);
        }
        let hub = self.hub_workers();
        let others = self.others_agents().await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let load = self.loads(&workers, &hub, &others, &agents).await?;
        let working = agents_at_work(&others, &agents);
        let Some(now) = ctx.store.agent(&agent.id).await? else { return Ok(false) };
        if !goes_on_at(&now, worker) || now.task_id != agent.task_id {
            return Ok(false);
        }
        let Some(target) = self.target(&now, &workers, &hub, &working, &load) else { return Ok(false) };
        let target = target.to_owned();
        ctx.store.set_agent_worker(&agent.id, Some(&target)).await?;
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
        let hub = self.hub_workers();
        if !self.worker_has_room(worker, &hub) {
            return Ok(Vec::new());
        }
        let agents = ctx.store.agents(ctx.run_id).await?;
        let expected = no_alternative_reason(worker);
        let mut resumed = Vec::new();
        for agent in agents.into_iter().filter(|a| {
            a.worker_id.as_deref() == Some(worker)
                && a.state == AgentState::Paused
                && a.paused_reason.as_str() == expected.as_str()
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

    /// Lets agents paused for want of a healthy worker go on once `worker` has room: those held
    /// with no evacuation alternative on any worker (resumed in place if their own worker now has
    /// room, or checkpointed and moved to a healthy one), and those whose session could not start
    /// because its worker's disk was full or quarantined. An agent whose checkpoint still fails
    /// keeps its hold; one held for a failed checkpoint is never touched.
    ///
    /// # Errors
    /// The store failed, or the run stopped while checkpointing.
    pub(crate) async fn resume_waiting_for_worker(&self, worker: &str) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let mut resumed = Vec::new();
        for agent in agents {
            if agent.state != AgentState::Paused || self.live().contains_key(&agent.id) {
                continue;
            }
            let evacuated = is_no_alternative_hold(&agent.paused_reason);
            let capacity = agent.paused_reason.starts_with(WORKER_UNAVAILABLE_PREFIX);
            if !evacuated && !capacity {
                continue;
            }
            let Some(own) = agent.worker_id.clone() else { continue };
            let hub = self.hub_workers();
            if self.worker_has_room(&own, &hub) {
                self.resume_and_note(&agent.id, &mut resumed).await;
                continue;
            }
            // Move only to a worker that has room now (the one whose recovery called this sweep).
            if !self.worker_has_room(worker, &hub) {
                continue;
            }
            if capacity {
                // Its checkout was never made: no local work to push before moving it.
                if let Some(target) = self.pick_healthy_target(&agent, &own).await? {
                    ctx.store.set_agent_worker(&agent.id, Some(&target)).await?;
                    self.inner.link.remove_sandbox(&own, &agent.id).await;
                    ctx.emit(RunEvent::Agent { id: agent.id.clone() });
                    self.resume_and_note(&agent.id, &mut resumed).await;
                }
            } else {
                if self.move_waiting_checked(&agent, &own).await? {
                    resumed.push(agent.id);
                }
            }
        }
        Ok(resumed)
    }

    /// `agent`'s id in `resumed` when `resume` lifted its hold.
    async fn resume_and_note(&self, agent: &str, resumed: &mut Vec<String>) {
        match self.resume(agent).await {
            Ok(true) => resumed.push(agent.to_owned()),
            Ok(false) => {}
            Err(e) => tracing::warn!(%agent, error = %e, "could not resume an agent waiting for a worker"),
        }
    }

    /// The best healthy worker other than `own` for `agent`, if any has room now.
    async fn pick_healthy_target(&self, agent: &AgentRow, own: &str) -> Result<Option<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let _placing = ctx.hub.placing().await;
        let mut alternatives: Vec<(String, SandboxCaps)> =
            self.workers().into_iter().filter(|(w, _)| w != own).collect();
        let hub = self.hub_workers();
        alternatives.retain(|(w, _)| !hub.get(w).is_some_and(|h| h.short_of_disk));
        let others = self.others_agents().await?;
        let agents = ctx.store.agents(ctx.run_id).await?;
        let load = self.loads(&alternatives, &hub, &others, &agents).await?;
        let working = agents_at_work(&others, &agents);
        Ok(self.target(agent, &alternatives, &hub, &working, &load).map(str::to_owned))
    }

    /// Moves an agent held for want of a healthy alternative off `own`: checkpoints its work on
    /// `own` (which may still be draining or quarantined, as long as it is connected), then takes
    /// a healthy destination under the placement lock and resumes it there. A failed checkpoint
    /// leaves its no-alternative hold as it is, for a later try.
    async fn move_waiting_checked(&self, agent: &AgentRow, own: &str) -> Result<bool, SupervisorError> {
        let ctx = &self.inner.ctx;
        if !self.inner.link.connected(own) {
            return Ok(false);
        }
        match self.try_checkpoint(agent, own).await? {
            Checkpointed::Pushed => {}
            Checkpointed::Skipped => return Ok(false),
            Checkpointed::Failed(reason) => {
                tracing::info!(agent = %agent.id, %own, %reason, "the work is not saved yet; the agent keeps waiting");
                return Ok(false);
            }
        }
        let target = {
            let _placing = ctx.hub.placing().await;
            let Some(current) = ctx.store.agent(&agent.id).await? else { return Ok(false) };
            if current.state != AgentState::Paused
                || current.worker_id.as_deref() != Some(own)
                || !is_no_alternative_hold(&current.paused_reason)
            {
                return Ok(false);
            }
            let mut alternatives: Vec<(String, SandboxCaps)> =
                self.workers().into_iter().filter(|(w, _)| w != own).collect();
            let hub = self.hub_workers();
            alternatives.retain(|(w, _)| !hub.get(w).is_some_and(|h| h.short_of_disk));
            let others = self.others_agents().await?;
            let agents = ctx.store.agents(ctx.run_id).await?;
            let load = self.loads(&alternatives, &hub, &others, &agents).await?;
            let working = agents_at_work(&others, &agents);
            let Some(target) = self.target(&current, &alternatives, &hub, &working, &load).map(str::to_owned) else {
                return Ok(false);
            };
            self.move_checkpointed(&current, own, &target).await?;
            target
        };
        tracing::info!(agent = %agent.id, %own, %target, "a waiting agent moved to a healthy worker");
        let mut resumed = Vec::new();
        self.resume_and_note(&agent.id, &mut resumed).await;
        Ok(!resumed.is_empty())
    }
}

/// How pushing an agent's work before it moves ended.
enum Checkpointed {
    Pushed,
    Skipped,
    Failed(String),
}

/// The pause reason of an agent held on its worker because no healthy alternative could take it.
fn no_alternative_reason(worker: &str) -> String {
    format!("{EVACUATION_PAUSED_PREFIX}{worker}: {EVACUATION_NO_ALTERNATIVE}")
}

/// Whether `reason` is the hold of an agent no healthy alternative could take (of any worker).
fn is_no_alternative_hold(reason: &str) -> bool {
    reason
        .strip_prefix(EVACUATION_PAUSED_PREFIX)
        .and_then(|rest| rest.split_once(": "))
        .is_some_and(|(_, why)| why == EVACUATION_NO_ALTERNATIVE)
}

/// The pause reason of an agent whose work could not be checkpointed before leaving.
fn checkpoint_failed_reason(worker: &str, failed: &str) -> String {
    format!("{EVACUATION_PAUSED_PREFIX}{worker}: {EVACUATION_CHECKPOINT_FAILED}{failed}")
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
