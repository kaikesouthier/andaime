use super::packet::role_name;
use super::{EVACUATION_PAUSED_PREFIX, Evacuation, Mode, REASONS_SHOWN, Supervisor, SupervisorError, WAITING};
use crate::run::host::{evacuated_from, gone_with};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::prove::ahead;
use crate::run::repo;
use crate::run::scale::{LIGHT_PER_ROOM, WorkerHeadroom};
use crate::run::{Cluster, RunEvent, run_paused};
use crate::sandbox::fit;
use andaime_proto::SandboxCaps;
use andaime_store::{AgentOrigin, AgentRow, AgentState, AgentsOn, Level, NewEvent, StoreError, TaskState};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{MutexGuard, PoisonError};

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
    /// (slots/cores/memory). One whose worker is gone or cannot take it moves there, and so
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
            if let Some(old) = a.worker_id.as_deref().filter(|w| load.contains_key(w)) {
                // It leaves a worker that is online: its sandbox there goes.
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
            let target = self.target(&agent, &alternatives, &hub, &working, &load).map(str::to_owned);
            let live = self.live().contains_key(&agent.id);
            let Some(target) = target else {
                report.no_alternative = report.no_alternative.saturating_add(1);
                if live {
                    self.stop_session(&agent.id).await;
                }
                if agent.task_id.is_some() || live {
                    let reason =
                        format!("{EVACUATION_PAUSED_PREFIX}{worker}: no healthy alternative worker can take it");
                    ctx.store.set_agent_hold(&agent.id, AgentState::Paused, &reason).await?;
                    report.paused = report.paused.saturating_add(1);
                    ctx.emit(RunEvent::Agent { id: agent.id.clone() });
                } else if ctx.store.unplace_agent(&agent.id).await? {
                    report.skipped = report.skipped.saturating_add(1);
                    ctx.emit(RunEvent::Agent { id: agent.id.clone() });
                }
                continue;
            };
            if live {
                self.stop_session(&agent.id).await;
            }
            self.give_up_calls(worker, &agent.id, &evacuated_from(worker)).await?;
            if let Some(task_id) = agent.task_id.as_deref() {
                let Some(task) = ctx.store.task(task_id).await? else { continue };
                let dir = crate::run::host::task_dir(&agent.id, task_id);
                let branch = repo::task_branch(&task);
                let exec = repo::commit_exec(
                    format!("evac.{}", repo::new_ulid()),
                    worker,
                    &dir,
                    &branch,
                    "worker evacuation checkpoint",
                    "andaime-recovery",
                    "controller",
                );
                let cancel = ctx.shutdown.child_token();
                match repo::run(self.inner.link.as_ref(), exec, None, &cancel).await {
                    Ok(_) => {}
                    Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
                    Err(e) => {
                        let reason = format!(
                            "{EVACUATION_PAUSED_PREFIX}{worker}: checkpoint failed: {}",
                            repo::first_line(&e.to_string())
                        );
                        ctx.store.set_agent_hold(&agent.id, AgentState::Paused, &reason).await?;
                        report.paused = report.paused.saturating_add(1);
                        if report.errors.len() < 10 {
                            report.errors.push(format!("{}: {reason}", agent.id));
                        }
                        ctx.emit(RunEvent::Agent { id: agent.id.clone() });
                        continue;
                    }
                }
            }
            ctx.store.set_agent_worker(&agent.id, Some(&target)).await?;
            if agent.task_id.is_some() {
                *working.entry(target.clone()).or_default() += 1;
            }
            self.inner.link.remove_sandbox(worker, &agent.id).await;
            if let Some(n) = load.get_mut(worker) {
                n.agents = n.agents.saturating_sub(1);
            }
            if let Some(n) = load.get_mut(target.as_str()) {
                n.agents = n.agents.saturating_add(1);
            }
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
            report.moved = report.moved.saturating_add(1);
        }
        if report.no_alternative > 0 {
            let event = NewEvent {
                level: Level::Warn,
                kind: "worker",
                subject: worker.to_owned(),
                title: format!(
                    "Worker {worker} needs the owner: no alternative worker for {} agent(s)",
                    report.no_alternative
                ),
                detail: "They stay paused with their tasks and checkouts until the worker is repaired and undrained, \
                         or another healthy worker connects."
                    .into(),
                link: "fleet",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(worker, error = %e, "could not record the no-alternative worker event");
            }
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
        Ok(report)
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

    /// Per online, non-excluded worker its free agent room now, and per configured worker
    /// cluster with `agents > 0` the workers that can fit its sandbox; the assigned agents of all
    /// runs at work and open calls on each worker are subtracted (same accounting as
    /// [`Supervisor::place`], but [`LIGHT_PER_ROOM`] agents that build nothing count as one). Agents
    /// that build nothing have room of their own, of which only those with something to do take any:
    /// the many of all projects that wait for work do not keep a new one away. Control clusters and
    /// clusters with no configured agents are omitted.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn cluster_headrooms(&self, clusters: &[Cluster]) -> Result<WorkerHeadroom, SupervisorError> {
        let ctx = &self.inner.ctx;
        let workers = self.workers();
        let hub = self.hub_workers();
        let assigned = ctx.store.agents_on_workers(Some(&self.runs_at_work().await?)).await?;
        let open_calls = ctx.store.open_exec_counts().await?;
        let (mut rooms, mut light_rooms) = (BTreeMap::new(), BTreeMap::new());
        let mut fitting_caps: Vec<(String, SandboxCaps)> = Vec::new();
        for (w, caps) in workers {
            let (running, slots, cpus, memory_mb) =
                if let Some(h) = hub.get(&w) { (h.running, h.slots, h.cpus, h.memory_mb) } else { (0, 0, 0, 0) };
            let calls =
                if hub.contains_key(&w) { running.max(open_calls.get(&w).copied().unwrap_or_default()) } else { 0 };
            let on = assigned.get(&w).copied().unwrap_or_default();
            let agents = on.agents.saturating_sub(on.light).saturating_add(on.light.div_ceil(LIGHT_PER_ROOM));
            let load = WorkerLoad { agents, calls, slots, cpus, memory_mb, ..WorkerLoad::default() };
            let room = load.capacity().saturating_sub(load.agents.saturating_add(load.calls));
            rooms.insert(w.clone(), room);
            let light = load.capacity().saturating_mul(LIGHT_PER_ROOM).saturating_sub(on.light_at_work);
            light_rooms.insert(w.clone(), light);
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
        Ok(WorkerHeadroom { rooms, light_rooms, cluster_workers })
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

    /// The online workers agents may work on (not excluded), with their sandbox capabilities.
    fn workers(&self) -> Vec<(String, SandboxCaps)> {
        let exclude = &self.inner.ctx.settings.exclude_workers;
        self.inner.link.sandbox_caps().into_iter().filter(|(w, _)| !exclude.contains(w)).collect()
    }

    /// What the hub knows of each connected worker.
    fn hub_workers(&self) -> HashMap<String, HubWorker> {
        let live = self.inner.ctx.hub.live_workers().into_iter();
        live.map(|w| {
            let knows = HubWorker {
                running: w.load.running,
                slots: w.capabilities.slots,
                cpus: w.capabilities.cpus,
                memory_mb: w.capabilities.memory_mb,
                build: w.capabilities.build.build,
                short_of_disk: w.load.short_of_disk(),
            };
            (w.id, knows)
        })
        .collect()
    }

    /// What each of `workers` has to do now: `agents` are those of this run, `others` counts those
    /// of the other runs.
    async fn loads<'w>(
        &self,
        workers: &'w [(String, SandboxCaps)],
        hub: &HashMap<String, HubWorker>,
        others: &BTreeMap<String, AgentsOn>,
        agents: &[AgentRow],
    ) -> Result<HashMap<&'w str, WorkerLoad>, StoreError> {
        let open_calls = self.inner.ctx.store.open_exec_counts().await?;
        let mut load: HashMap<&str, WorkerLoad> = HashMap::new();
        for (w, _) in workers {
            let mut has = WorkerLoad { agents: others.get(w).map_or(0, |on| on.agents), ..WorkerLoad::default() };
            if let Some(h) = hub.get(w) {
                let open = open_calls.get(w).copied().unwrap_or_default();
                has = WorkerLoad {
                    calls: h.running.max(open),
                    slots: h.slots,
                    cpus: h.cpus,
                    memory_mb: h.memory_mb,
                    short_of_disk: h.short_of_disk,
                    ..has
                };
            }
            load.insert(w.as_str(), has);
        }
        for a in agents {
            if let Some(n) = a.worker_id.as_deref().and_then(|w| load.get_mut(w)) {
                n.agents = n.agents.saturating_add(1);
            }
        }
        Ok(load)
    }

    /// Where `agent` goes on when it leaves its worker: the best of `workers`, if one can take it.
    fn target<'w>(
        &self,
        agent: &AgentRow,
        workers: &'w [(String, SandboxCaps)],
        hub: &HashMap<String, HubWorker>,
        working: &HashMap<String, u32>,
        load: &HashMap<&'w str, WorkerLoad>,
    ) -> Option<&'w str> {
        let mut fitting = self.fitting(agent, workers).unwrap_or_default();
        // On one that is about to be updated as well it would have to move again.
        let leaves = |w: &str| self.inner.ctx.hub.leaves(w);
        if fitting.iter().any(|w| !leaves(w)) {
            fitting.retain(|w| !leaves(w));
        }
        if agent.task_id.is_none() {
            return best_worker(&fitting, load);
        }
        best_worker(&on_newest(&fitting, hub, working, load), &at_work(load, working))
    }

    /// Whether the project's settings leave `worker` to it.
    pub(crate) fn may_use(&self, worker: &str) -> bool {
        !self.inner.ctx.settings.exclude_workers.iter().any(|w| w == worker)
    }

    /// The online workers that can take its agents and its merge checks now.
    pub(crate) fn places(&self) -> Vec<String> {
        let sandboxed = self.inner.ctx.settings.sandbox.is_some();
        self.workers().into_iter().filter(|(_, caps)| caps.ready || !sandboxed).map(|(w, _)| w).collect()
    }

    /// The workers of `workers` that can take `agent`: all of them with sandboxes off, else
    /// those that can run its sandbox. `Err` says why none can, for the owner.
    fn fitting<'w>(&self, agent: &AgentRow, workers: &'w [(String, SandboxCaps)]) -> Result<Vec<&'w str>, String> {
        let sandbox = match self.inner.ctx.settings.agent_sandbox(&agent.id, &agent.cluster) {
            Ok(None) => return Ok(workers.iter().map(|(w, _)| w.as_str()).collect()),
            Ok(Some(sandbox)) => sandbox,
            Err(e) => return Err(format!("it can have no sandbox: {e}")),
        };
        let mut why = Vec::new();
        let mut fitting = Vec::new();
        for (w, caps) in workers {
            match fit(caps, &sandbox) {
                Ok(()) => fitting.push(w.as_str()),
                Err(e) => why.push(format!("{w}: {e}")),
            }
        }
        if fitting.is_empty() {
            return Err(unplaceable_reason(&why));
        }
        Ok(fitting)
    }

    /// Whether `agent` may be given a task where it is: on one of `workers` that can run its
    /// sandbox. The dispatcher asks, so a worker that stopped running sandboxes gets no work.
    #[must_use]
    pub fn may_work(&self, agent: &AgentRow, workers: &[(String, SandboxCaps)]) -> bool {
        agent.worker_id.as_deref().is_some_and(|w| self.fitting(agent, workers).is_ok_and(|f| f.contains(&w)))
    }

    /// Whether some online worker agents may work on can take `agent` as a member of `cluster`:
    /// any online worker with sandboxes off, else one that can run the cluster's sandbox.
    pub(crate) fn cluster_fits(&self, agent: &str, cluster: &str) -> bool {
        let workers = self.workers();
        if workers.is_empty() {
            return false;
        }
        match self.inner.ctx.settings.agent_sandbox(agent, cluster) {
            Ok(None) => true,
            Ok(Some(sandbox)) => workers.iter().any(|(_, caps)| fit(caps, &sandbox).is_ok()),
            Err(_) => false,
        }
    }

    /// Whether `worker` can run `agent`'s sandbox for `cluster` (any worker fits with sandboxes
    /// off; an offline worker does not fit a sandboxed agent here).
    fn worker_fits(&self, agent: &str, cluster: &str, worker: &str) -> bool {
        match self.inner.ctx.settings.agent_sandbox(agent, cluster) {
            Ok(None) => true,
            Ok(Some(sandbox)) => self
                .inner
                .link
                .sandbox_caps()
                .into_iter()
                .find(|(w, _)| w == worker)
                .is_some_and(|(_, caps)| fit(&caps, &sandbox).is_ok()),
            Err(_) => false,
        }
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

    /// Reports an agent no online worker can take: off its worker, what it does says why, and
    /// one event until it is placed again.
    async fn unplaceable(&self, agent: &AgentRow, why: &str) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let unplaced = ctx.store.unplace_agent(&agent.id).await?;
        if unplaced {
            self.remove_sandbox(agent).await;
        }
        let doing: String = format!("{WAITING}: {why}").chars().take(300).collect();
        let changed = agent.doing != doing;
        if changed {
            ctx.store.set_agent_activity(&agent.id, AgentState::Idle, &doing).await?;
        }
        let first = self.unplaced().insert(agent.id.clone());
        if first {
            tracing::warn!(agent = %agent.id, reason = %why, "no online worker can run the agent's sandbox");
            let event = NewEvent {
                level: Level::Warn,
                kind: "agent",
                subject: agent.id.clone(),
                title: format!("No worker can take {}", agent.id),
                detail: format!("It waits, and runs nothing without its sandbox: {why}"),
                link: "agents",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(agent = %agent.id, error = %e, "could not record an event");
            }
        }
        if unplaced || changed {
            ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        }
        Ok(())
    }

    /// An agent that has a worker that can take it: it no longer waits for one.
    async fn placed(&self, agent: &AgentRow) -> Result<(), SupervisorError> {
        let was = self.unplaced().remove(&agent.id);
        if was || agent.doing.starts_with(WAITING) {
            self.inner.ctx.store.set_agent_activity(&agent.id, AgentState::Idle, "").await?;
            self.inner.ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        }
        Ok(())
    }

    fn unplaced(&self) -> MutexGuard<'_, HashSet<String>> {
        self.inner.unplaced.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The hub's heartbeat and capability facts about one worker, for placement.
#[derive(Clone, Copy, Debug, Default)]
struct HubWorker {
    /// Calls the worker reports running.
    running: u32,
    slots: u32,
    cpus: u32,
    memory_mb: u64,
    /// The build of the version it runs.
    build: u64,
    /// Its disk is nearly full.
    short_of_disk: bool,
}

/// How many calls a worker can run at once.
pub(crate) fn calls_at_once(worker: &andaime_proto::Capabilities) -> u32 {
    WorkerLoad { slots: worker.slots, cpus: worker.cpus, ..WorkerLoad::default() }.capacity()
}

/// One online worker's load and capacity, as placement compares it.
#[derive(Clone, Copy, Debug, Default)]
struct WorkerLoad {
    /// Agents assigned to the worker now, task-pinned ones included.
    agents: u32,
    /// Calls open on the worker (active and queued).
    calls: u32,
    slots: u32,
    cpus: u32,
    memory_mb: u64,
    /// Its disk is nearly full.
    short_of_disk: bool,
}

impl WorkerLoad {
    /// How many agents and calls the worker can carry at once: configured slots, else cores,
    /// else 1 (no hub data, where ranking reduces to the agent count).
    fn capacity(self) -> u32 {
        if self.slots > 0 {
            self.slots
        } else if self.cpus > 0 {
            self.cpus
        } else {
            1
        }
    }

    /// Lower is a better target. One with room on its disk leads, then slot pressure; ties favour fewer assigned agents, fewer
    /// calls, then more configured capacity (capacity, cores, memory).
    fn rank(self) -> (bool, u128, u32, u32, Reverse<u32>, Reverse<u32>, Reverse<u64>) {
        const SCALE: u128 = 1_000_000;
        let work = u128::from(self.agents.saturating_add(self.calls));
        let pressure = work * SCALE / u128::from(self.capacity());
        let (cpus, memory) = (Reverse(self.cpus), Reverse(self.memory_mb));
        (self.short_of_disk, pressure, self.agents, self.calls, Reverse(self.capacity()), cpus, memory)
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
pub(super) const LOST: &str = "Your worker is gone";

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

/// The agents at work on each worker: those of the `others`, and those of `agents` with a task.
fn agents_at_work(others: &BTreeMap<String, AgentsOn>, agents: &[AgentRow]) -> HashMap<String, u32> {
    let mut working: HashMap<String, u32> = others.iter().map(|(w, on)| (w.clone(), on.on_a_task)).collect();
    for w in agents.iter().filter(|a| a.task_id.is_some()).filter_map(|a| a.worker_id.as_ref()) {
        *working.entry(w.clone()).or_default() += 1;
    }
    working
}

/// Of `fitting`, the workers that run the newest version and have room for one more agent at work;
/// all of them if none has. While a fleet is updated the others are still to be emptied: an agent
/// sent there would lose its installed packages twice within minutes.
fn on_newest<'a>(
    fitting: &[&'a str],
    hub: &HashMap<String, HubWorker>,
    working: &HashMap<String, u32>,
    load: &HashMap<&str, WorkerLoad>,
) -> Vec<&'a str> {
    let build = |w: &str| hub.get(w).map_or(0, |h| h.build);
    let newest = fitting.iter().map(|w| build(w)).max().unwrap_or_default();
    let has_room =
        |w: &str| working.get(w).copied().unwrap_or_default() < load.get(w).copied().unwrap_or_default().capacity();
    let best: Vec<&str> = fitting.iter().copied().filter(|w| build(w) == newest && has_room(w)).collect();
    if best.is_empty() { fitting.to_vec() } else { best }
}

/// `load` with only the agents at work counted, for placing one that is. Idle agents keep a worker
/// from nothing, and there are many of them on one that was just emptied: counted, they sent
/// everyone at work to the other workers.
fn at_work<'a>(load: &HashMap<&'a str, WorkerLoad>, working: &HashMap<String, u32>) -> HashMap<&'a str, WorkerLoad> {
    load.iter()
        .map(|(w, load)| (*w, WorkerLoad { agents: working.get(*w).copied().unwrap_or_default(), ..*load }))
        .collect()
}

/// The fitting worker with the best rank; ties keep the first in worker order.
fn best_worker<'a>(fitting: &[&'a str], load: &HashMap<&str, WorkerLoad>) -> Option<&'a str> {
    fitting.iter().copied().min_by_key(|w| load.get(w).copied().unwrap_or_default().rank())
}

/// Whether moving one agent from `here` to `target` is worthwhile: `target` must rank better even
/// with the agent on it. A lead of one agent is no reason to move: the two would only trade
/// places, and the next pass would move an agent back, for ever. The calls that run now count for
/// nothing: they are over in seconds, and a move costs the agent its container and what it installed.
fn better_worker(here: &str, target: &str, load: &HashMap<&str, WorkerLoad>) -> bool {
    let at = |w: &str| WorkerLoad { calls: 0, ..load.get(w).copied().unwrap_or_default() };
    let mut joined = at(target);
    joined.agents = joined.agents.saturating_add(1);
    joined.rank() < at(here).rank()
}

/// Why no worker can take an agent: the first workers' reasons, and how many more.
fn unplaceable_reason(why: &[String]) -> String {
    let mut text = why.iter().take(REASONS_SHOWN).cloned().collect::<Vec<_>>().join("; ");
    if why.len() > REASONS_SHOWN {
        let _ = write!(text, "; and {} more", why.len() - REASONS_SHOWN);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::host::WorkerLink;
    use andaime_store::Store;
    use futures::stream::BoxStream;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    fn worker_load(agents: u32, calls: u32, slots: u32, cpus: u32, memory_mb: u64) -> WorkerLoad {
        WorkerLoad { agents, calls, slots, cpus, memory_mb, short_of_disk: false }
    }

    fn load_map(entries: &[(&'static str, WorkerLoad)]) -> HashMap<&'static str, WorkerLoad> {
        entries.iter().copied().collect()
    }

    #[test]
    fn placement_prefers_workers_with_fewer_assigned_agents_without_hub_data() {
        let load = load_map(&[("w-busy", worker_load(2, 0, 0, 0, 0)), ("w-idle", worker_load(1, 0, 0, 0, 0))]);
        assert_eq!(best_worker(&["w-busy", "w-idle"], &load), Some("w-idle"));
        // One agent more is no reason to move: the two workers would only trade places.
        assert!(!better_worker("w-busy", "w-idle", &load));
        let two = load_map(&[("w-busy", worker_load(3, 0, 0, 0, 0)), ("w-idle", worker_load(1, 0, 0, 0, 0))]);
        assert!(better_worker("w-busy", "w-idle", &two));
        // Ties keep worker order and do not move an agent (no thrash between equal workers).
        let equal = load_map(&[("w-1", worker_load(1, 0, 0, 0, 0)), ("w-2", worker_load(1, 0, 0, 0, 0))]);
        assert_eq!(best_worker(&["w-1", "w-2"], &equal), Some("w-1"));
        assert_eq!(best_worker(&["w-2", "w-1"], &equal), Some("w-2"));
        assert!(!better_worker("w-1", "w-2", &equal));
        // Only fitting workers are considered.
        assert_eq!(best_worker(&["w-busy"], &load), Some("w-busy"));
        // One whose disk is nearly full takes nobody new while another can, and its idle agents leave.
        let full = WorkerLoad { short_of_disk: true, ..worker_load(0, 0, 0, 0, 0) };
        let full = load_map(&[("w-full", full), ("w-busy", worker_load(9, 0, 0, 0, 0))]);
        assert_eq!(best_worker(&["w-full", "w-busy"], &full), Some("w-busy"));
        assert!(better_worker("w-full", "w-busy", &full) && !better_worker("w-busy", "w-full", &full));
    }

    #[test]
    fn an_agent_at_work_moves_to_the_newest_version_while_there_is_room() {
        let hub: HashMap<String, HubWorker> = [("w-new", 7), ("w-old", 6)]
            .into_iter()
            .map(|(w, build)| (w.to_owned(), HubWorker { build, ..HubWorker::default() }))
            .collect();
        let load = load_map(&[("w-new", worker_load(9, 0, 4, 0, 0)), ("w-old", worker_load(0, 0, 4, 0, 0))]);
        let working = |n: u32| HashMap::from([("w-new".to_owned(), n)]);
        let both = ["w-new", "w-old"];
        assert_eq!(on_newest(&both, &hub, &working(3), &load), ["w-new"], "idle agents take no room");
        assert_eq!(on_newest(&both, &hub, &working(4), &load), both, "a full worker takes no more");
        assert_eq!(on_newest(&["w-old"], &hub, &working(0), &load), ["w-old"]);
        assert_eq!(on_newest(&both, &HashMap::new(), &working(0), &load), both, "unknown versions are equal");
        assert!(on_newest(&[], &hub, &working(0), &load).is_empty());
    }

    /// The second worker of a rolling update stood empty but for the idle agents; everyone at work
    /// on the third went to the first instead.
    #[test]
    fn idle_agents_keep_no_one_at_work_from_an_empty_worker() {
        let load = load_map(&[("w-full", worker_load(7, 2, 16, 16, 0)), ("w-idle", worker_load(12, 0, 16, 16, 0))]);
        let both = ["w-full", "w-idle"];
        assert_eq!(best_worker(&both, &load), Some("w-full"), "for an agent without work they count");
        let working = HashMap::from([("w-full".to_owned(), 6)]);
        assert_eq!(best_worker(&both, &at_work(&load, &working)), Some("w-idle"));
    }

    #[test]
    fn placement_prefers_workers_with_fewer_active_and_queued_calls() {
        let load = load_map(&[("w-calls", worker_load(2, 3, 0, 0, 0)), ("w-quiet", worker_load(2, 0, 0, 0, 0))]);
        assert_eq!(best_worker(&["w-calls", "w-quiet"], &load), Some("w-quiet"));
        // Busy calls can outweigh a single extra agent when capacity is the same.
        let busy = load_map(&[("w-busy", worker_load(1, 8, 0, 0, 0)), ("w-two", worker_load(2, 0, 0, 0, 0))]);
        assert_eq!(best_worker(&["w-busy", "w-two"], &busy), Some("w-two"));
        // They send an agent that needs a worker to the quiet one, but move none that has one.
        let level = load_map(&[("w-busy", worker_load(20, 14, 16, 0, 0)), ("w-calm", worker_load(20, 2, 16, 0, 0))]);
        assert_eq!(best_worker(&["w-busy", "w-calm"], &level), Some("w-calm"));
        assert!(!better_worker("w-busy", "w-calm", &level), "its sandbox would go for calls that end in seconds");
    }

    #[test]
    fn placement_uses_slot_pressure_and_capability_fit() {
        let slots = load_map(&[("w-small", worker_load(1, 0, 2, 0, 0)), ("w-big", worker_load(1, 0, 4, 0, 0))]);
        assert_eq!(best_worker(&["w-small", "w-big"], &slots), Some("w-big"), "lower slot usage");

        let cores = load_map(&[("w-2c", worker_load(2, 0, 0, 2, 4096)), ("w-8c", worker_load(2, 0, 0, 8, 4096))]);
        assert_eq!(best_worker(&["w-2c", "w-8c"], &cores), Some("w-8c"), "cores stand in for slots");

        // Same pressure: fewer agents then fewer calls win before capability.
        let agents =
            load_map(&[("w-calls", worker_load(1, 1, 2, 4, 4096)), ("w-agents", worker_load(2, 0, 2, 4, 4096))]);
        assert_eq!(best_worker(&["w-calls", "w-agents"], &agents), Some("w-calls"));
        let calls = load_map(&[("w-more", worker_load(1, 1, 2, 4, 4096)), ("w-fewer", worker_load(1, 0, 2, 4, 4096))]);
        assert_eq!(best_worker(&["w-more", "w-fewer"], &calls), Some("w-fewer"));
        let memory =
            load_map(&[("w-small", worker_load(1, 0, 2, 4, 4096)), ("w-large", worker_load(1, 0, 2, 4, 16_384))]);
        assert_eq!(best_worker(&["w-small", "w-large"], &memory), Some("w-large"), "more memory fits more");
        assert!(!better_worker("w-small", "w-large", &memory), "level already");
        assert!(!better_worker("w-large", "w-small", &memory));
    }

    #[test]
    fn idle_agents_settle_when_they_cannot_be_split_evenly() {
        // 65 agents over three equal workers: one worker always has one fewer.
        let workers = ["w-1", "w-2", "w-3"];
        let mut load: HashMap<&str, WorkerLoad> =
            workers.iter().map(|w| (*w, worker_load(0, 0, 16, 16, 28_000))).collect();
        let mut at: Vec<&str> = vec!["w-1"; 65];
        load.get_mut("w-1").unwrap().agents = 65;
        let mut pass = |at: &mut Vec<&str>| {
            let mut moved = 0;
            for here in at.iter_mut() {
                let target = best_worker(&workers, &load).unwrap();
                if better_worker(here, target, &load) {
                    load.get_mut(*here).unwrap().agents -= 1;
                    load.get_mut(target).unwrap().agents += 1;
                    *here = workers.iter().copied().find(|w| *w == target).unwrap();
                    moved += 1;
                }
            }
            moved
        };
        assert!(pass(&mut at) > 0, "they spread");
        assert_eq!(pass(&mut at), 0, "and then stay");
        let mut counts: Vec<usize> = workers.iter().map(|w| at.iter().filter(|a| *a == w).count()).collect();
        counts.sort_unstable();
        assert_eq!(counts, [21, 22, 22]);
    }

    struct EvacLink {
        online: std::sync::Mutex<Vec<String>>,
        execs: std::sync::Mutex<Vec<andaime_store::NewExec>>,
    }

    #[async_trait::async_trait]
    impl WorkerLink for EvacLink {
        fn online(&self) -> Vec<String> {
            self.online.lock().unwrap().clone()
        }
        fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
            self.online().into_iter().map(|w| (w, SandboxCaps::default())).collect()
        }
        async fn run(
            &self,
            exec: andaime_store::NewExec,
            _sandbox: Option<andaime_proto::Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<andaime_core::ToolOutput, crate::run::host::LinkError> {
            self.execs.lock().unwrap().push(exec.clone());
            let action = exec.input.get("action").and_then(serde_json::Value::as_str).unwrap_or_default();
            let out = match (exec.tool.as_str(), action) {
                ("repo", "commit") => andaime_core::ToolOutput::ok(
                    serde_json::json!({"commit": "c0ffee", "committed": true, "files": []}).to_string(),
                ),
                ("repo", "checkout") => andaime_core::ToolOutput::ok(
                    serde_json::json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string(),
                ),
                ("repo", "sync") => {
                    andaime_core::ToolOutput::ok(serde_json::json!({"merged": true, "conflicts": []}).to_string())
                }
                ("shell", _) => andaime_core::ToolOutput::ok(format!(
                    "/work/{}\n[exit code 0]",
                    exec.cwd.clone().unwrap_or_default()
                )),
                _ => andaime_core::ToolOutput::ok("done"),
            };
            Ok(out)
        }
        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    struct EvacModels;

    impl crate::run::Models for EvacModels {
        fn routes(&self, role: crate::run::ModelRole) -> Result<andaime_agent::Routes, crate::run::Unavailable> {
            Err(crate::run::Unavailable::NotConfigured(role))
        }
        fn usage(&self, _role: andaime_core::UsageRole, _provider: &str, _model: &str, _usage: &andaime_core::Usage) {}
        fn spend(&self) -> Vec<crate::run::Spend> {
            Vec::new()
        }
    }

    async fn evac_world(online: &[&str], agent_paused: bool) -> (tempfile::TempDir, Supervisor, Arc<EvacLink>, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let run_id = store.current_run("demo").await.unwrap().id;
        store
            .ensure_configured_agent(andaime_store::NewAgent {
                id: "builder-01".into(),
                run_id,
                cluster: "build".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
        store
            .add_tasks(
                run_id,
                vec![andaime_store::NewTask {
                    key: "a".into(),
                    cluster: "build".into(),
                    title: "task a".into(),
                    kind: "build".into(),
                    priority: "normal".into(),
                    deps: Vec::new(),
                    data: andaime_store::TaskData::default(),
                }],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .claim_task(
                    "T-001",
                    "builder-01",
                    andaime_store::TaskData { branch: "task/T-001".into(), ..Default::default() }
                )
                .await
                .unwrap()
        );
        store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        if agent_paused {
            store.set_agent_hold("builder-01", AgentState::Paused, "held for test").await.unwrap();
        } else {
            store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
        }
        let shutdown = CancellationToken::new();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = crate::hub::Hub::new(store.clone(), ca, std::time::Duration::from_secs(10), shutdown.clone());
        let (events, _) = tokio::sync::broadcast::channel(64);
        let settings = crate::run::RunSettings {
            project: "demo".into(),
            goal: "a demo".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: None,
            checks: Vec::new(),
            clusters: Vec::new(),
            exclude_workers: Vec::new(),
            max_send_backs: 3,
            lease_policy: andaime_store::LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate: crate::run::GateSettings::default(),
            pool: crate::run::scale::PoolSettings::default(),
            helpers: andaime_store::HelperLimits::default(),
            review_every: std::time::Duration::from_secs(900),
            max_turns: 50,
            compact_at_pct: 60,
            ladder: andaime_agent::LadderConfig::default(),
            sandbox: None,
            flow: crate::run::FlowSettings::default(),
        };
        let ctx = crate::run::RunCtx {
            store: store.clone(),
            hub,
            repos: Arc::new(crate::git::Repos::new(dir.path()).unwrap()),
            models: Arc::new(EvacModels) as Arc<dyn crate::run::Models>,
            settings: Arc::new(settings),
            run_id,
            names: crate::run::names::Names::default(),
            events,
            shutdown,
            live: Arc::default(),
            known: Arc::default(),
        };
        let link = Arc::new(EvacLink {
            online: std::sync::Mutex::new(online.iter().map(|w| (*w).to_owned()).collect()),
            execs: std::sync::Mutex::new(Vec::new()),
        });
        let sup = Supervisor::new(ctx, Arc::clone(&link) as Arc<dyn WorkerLink>, Vec::new());
        (dir, sup, link, store)
    }

    #[tokio::test]
    async fn an_idle_agent_stays_where_its_open_work_is() {
        let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2"], false).await;
        let run_id = store.current_run("demo").await.unwrap().id;
        // Three more agents crowd w-1, so an idle one there moves to the empty w-2.
        for id in ["builder-02", "builder-03", "builder-04"] {
            let agent =
                andaime_store::NewAgent { id: id.into(), run_id, cluster: "build".into(), role: "builder".into() };
            store.ensure_configured_agent(agent).await.unwrap();
            store.set_agent_work(id, Some("T-900"), Some("w-1")).await.unwrap();
        }
        let data =
            andaime_store::TaskData { branch: "task/T-001".into(), worker: Some("w-1".into()), ..Default::default() };
        store.set_task_state("T-001", TaskState::Ready, None).await.unwrap();
        store.set_agent_work("builder-01", None, Some("w-1")).await.unwrap();
        assert!(store.dispatch_task("T-001", "builder-01", "w-1", data).await.unwrap());
        store.set_agent_work("builder-01", None, Some("w-1")).await.unwrap();

        let worker = || async { store.agent("builder-01").await.unwrap().unwrap().worker_id.unwrap() };
        for state in [TaskState::Gate, TaskState::SentBack] {
            store.set_task_state("T-001", state, None).await.unwrap();
            sup.place().await.unwrap();
            assert_eq!(worker().await, "w-1", "its checkout of {state} work is there");
        }
        store.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
        sup.place().await.unwrap();
        assert_eq!(worker().await, "w-2", "with nothing left there it moves");
    }

    #[tokio::test]
    async fn evacuating_a_worker_checkpoints_and_moves_agents_to_a_healthy_alternative() {
        let (_dir, sup, link, store) = evac_world(&["w-1", "w-2"], true).await;
        let report = sup.evacuate_worker("w-1").await.unwrap();
        assert_eq!((report.moved, report.paused, report.no_alternative), (1, 0, 0), "{report:?}");
        let agent = store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(agent.worker_id.as_deref(), Some("w-2"), "moved off the draining worker");
        assert_eq!(agent.task_id.as_deref(), Some("T-001"), "the task stays owned by the agent");
        assert_eq!(agent.state, AgentState::Paused, "the pause reason for test is preserved");
        let task = store.task("T-001").await.unwrap().unwrap();
        assert_eq!((task.state, task.owner.as_deref()), (andaime_store::TaskState::Running, Some("builder-01")));
        {
            let execs = link.execs.lock().unwrap();
            let checkpoint = execs
                .iter()
                .find(|e| e.input.get("action").and_then(serde_json::Value::as_str) == Some("commit"))
                .expect("the agent's work was checkpointed before moving");
            assert_eq!(checkpoint.input["dir"], "agents/builder-01/T-001");
            assert_eq!(checkpoint.input["branch"], "task/T-001");
            assert_eq!(checkpoint.input["author"], "andaime-recovery");
            assert_eq!(checkpoint.worker_id, "w-1");
        }
        let events = store.recent_events(20).await.unwrap();
        assert!(events.iter().any(|e| e.title.contains("Evacuated builder-01 from w-1 to w-2")), "{events:?}");
    }

    /// An update waited ten minutes for one agent's tests, and nineteen others there with it.
    #[tokio::test]
    async fn who_runs_something_stays_while_the_others_go() {
        let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
        let second = beside(&first, &link).await;
        let hub = Arc::clone(&first.inner.ctx.hub);
        hub.attach_supervisor(first.clone());
        hub.attach_supervisor(second.clone());
        let on = async |id: &str| store.agent(id).await.unwrap().unwrap().worker_id.unwrap();

        let said = hub.evacuate_all_but("w-1", &["builder-01".to_owned()].into()).await.unwrap();
        assert!(said.contains("moved 1"), "{said}");
        assert_eq!((on("builder-01").await.as_str(), on("shop_builder-01").await.as_str()), ("w-1", "w-2"));
        assert!(hub.evacuate("w-1").await.unwrap().contains("moved 1"), "it follows when it is done");
        assert_eq!(on("builder-01").await, "w-2");
    }

    /// The supervisor of a second project's run on the same hub and store, with `builder-01` of it on
    /// a task on `w-1`.
    async fn beside(first: &Supervisor, link: &Arc<EvacLink>) -> Supervisor {
        let store = first.inner.ctx.store.clone();
        let run_id = store.current_run("shop").await.unwrap().id;
        let names = crate::run::names::Names::new(store.agent_prefix("shop").await.unwrap());
        let id = names.worker_agent(andaime_agent::Role::Builder, 1);
        let agent = andaime_store::NewAgent { id: id.clone(), run_id, cluster: "build".into(), role: "builder".into() };
        assert!(store.ensure_configured_agent(agent).await.unwrap());
        let task =
            andaime_store::NewTask { key: "a".into(), cluster: "build".into(), ..andaime_store::NewTask::default() };
        let task = store.add_tasks(run_id, vec![task]).await.unwrap().unwrap().remove(0);
        store.set_agent_work(&id, Some(&task), Some("w-1")).await.unwrap();
        let settings = crate::run::RunSettings { project: "shop".into(), ..(*first.inner.ctx.settings).clone() };
        let ctx = crate::run::RunCtx {
            store: store.for_run(run_id),
            settings: Arc::new(settings),
            run_id,
            names,
            ..first.inner.ctx.clone()
        };
        Supervisor::new(ctx, Arc::clone(link) as Arc<dyn WorkerLink>, Vec::new())
    }

    #[tokio::test]
    async fn a_worker_is_freed_of_the_agents_of_every_run_at_work() {
        let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
        let second = beside(&first, &link).await;
        let hub = Arc::clone(&first.inner.ctx.hub);
        hub.attach_supervisor(first.clone());
        hub.attach_supervisor(second.clone());
        assert_eq!(
            first.others_agents().await.unwrap()["w-1"],
            AgentsOn { agents: 1, on_a_task: 1, ..AgentsOn::default() }
        );

        let said = hub.evacuate("w-1").await.unwrap();
        assert!(said.contains("moved 2"), "{said}");
        for id in ["builder-01", "shop_builder-01"] {
            assert_eq!(store.agent(id).await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"), "{id}");
        }
        // Each one's work is saved from its own folder, and the news of it is its project's.
        let saved: Vec<String> =
            link.execs.lock().unwrap().iter().filter_map(|e| Some(e.input.get("dir")?.as_str()?.to_owned())).collect();
        assert_eq!(saved, ["agents/builder-01/T-001", "agents/shop_builder-01/T-002"]);
        let news = store.for_run(second.run_id()).recent_events(20).await.unwrap();
        assert!(news.iter().any(|e| e.title.starts_with("Evacuated shop_builder-01")), "{news:?}");

        // A run that stopped leaves its agents where they were, and they weigh on nobody.
        hub.detach_supervisor(second.run_id());
        assert!(first.others_agents().await.unwrap().is_empty());
        assert!(hub.evacuate("w-2").await.unwrap().contains("moved 1"));
        assert_eq!(store.agent("shop_builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));
    }

    #[tokio::test]
    async fn agents_do_not_move_to_a_worker_that_leaves_as_well() {
        let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2", "w-3"], true).await;
        let on = async || store.agent("builder-01").await.unwrap().unwrap().worker_id;
        sup.inner.ctx.hub.begins_to_leave("w-2");
        assert_eq!(sup.evacuate_worker("w-1").await.unwrap().moved, 1);
        assert_eq!(on().await.as_deref(), Some("w-3"));
        // With no other left, it is better than none.
        sup.inner.ctx.hub.begins_to_leave("w-1");
        assert_eq!(sup.evacuate_worker("w-3").await.unwrap().moved, 1);
        assert_eq!(on().await.as_deref(), Some("w-1"));
    }

    #[tokio::test]
    async fn no_run_loses_all_the_workers_it_may_use_at_once() {
        let workers = ["w-1", "w-2", "w-3", "w-4", "w-5", "w-6"];
        let (_dir, first, link, _store) = evac_world(&workers, true).await;
        let hub = Arc::clone(&first.inner.ctx.hub);
        let _sessions = workers.map(|w| hub.attach(w, andaime_proto::Capabilities::default()));
        assert!(hub.may_leave("w-6", &["w-5"]), "four others are at work");
        // This run may use two of them only.
        let exclude_workers = workers[..4].iter().map(|w| (*w).to_owned()).collect();
        let settings = crate::run::RunSettings { exclude_workers, ..(*first.inner.ctx.settings).clone() };
        let ctx = crate::run::RunCtx { settings: Arc::new(settings), ..first.inner.ctx.clone() };
        hub.attach_supervisor(Supervisor::new(ctx, link, Vec::new()));
        assert!(!hub.may_leave("w-6", &["w-5"]));
        assert!(hub.may_leave("w-6", &["w-1"]) && hub.may_leave("w-1", &["w-5"]) && hub.may_leave("w-5", &[]));
        assert!(!hub.may_leave("w-1", &["w-2", "w-3", "w-4"]), "two would stay of six");
    }

    /// Two agents waited on a worker the owner had drained: every call of theirs was held there.
    #[tokio::test]
    async fn agents_go_on_elsewhere_when_the_owner_drains_their_worker() {
        let (_dir, first, _link, store) = evac_world(&["w-1", "w-2"], true).await;
        let hub = Arc::clone(&first.inner.ctx.hub);
        hub.attach_supervisor(first.clone());
        let on = async || store.agent("builder-01").await.unwrap().unwrap().worker_id;
        hub.free_drained("w-1");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(on().await.as_deref(), Some("w-1"), "no other worker is connected: it waits");
        let _other = hub.attach("w-2", andaime_proto::Capabilities::default());
        hub.free_drained("w-1");
        for _ in 0..200 {
            if on().await.as_deref() == Some("w-2") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("still on {:?}", on().await);
    }

    #[tokio::test]
    async fn idle_agents_of_two_runs_do_not_all_go_to_the_same_empty_worker() {
        let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
        let second = beside(&first, &link).await;
        let hub = Arc::clone(&first.inner.ctx.hub);
        for (run, prefix) in [(&first, ""), (&second, "shop_")] {
            hub.attach_supervisor(run.clone());
            for n in 1..=4 {
                let id = format!("{prefix}builder-{n:02}");
                let run_id = run.run_id();
                let agent =
                    andaime_store::NewAgent { id: id.clone(), run_id, cluster: "build".into(), role: "builder".into() };
                store.ensure_configured_agent(agent).await.unwrap();
                store.set_agent_work(&id, None, Some("w-1")).await.unwrap();
            }
        }
        let (one, two) = tokio::join!(first.place(), second.place());
        assert_eq!(one.unwrap().len() + two.unwrap().len(), 4, "half of the eight move to the empty worker");
        let on = store.agents_on_workers(None).await.unwrap();
        assert_eq!((on["w-1"].agents, on["w-2"].agents), (4, 4));
    }

    #[tokio::test]
    async fn evacuating_with_no_alternative_pauses_and_raises_an_owner_visible_event() {
        let (_dir, sup, link, store) = evac_world(&["w-1"], false).await;
        let report = sup.evacuate_worker("w-1").await.unwrap();
        assert_eq!((report.moved, report.paused, report.no_alternative), (0, 1, 1), "{report:?}");
        let agent = store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(agent.worker_id.as_deref(), Some("w-1"), "no alternative: it stays on its worker");
        assert_eq!(agent.state, AgentState::Paused);
        assert!(agent.paused_reason.starts_with(EVACUATION_PAUSED_PREFIX), "{}", agent.paused_reason);
        assert!(link.execs.lock().unwrap().is_empty(), "no checkout was moved or rewritten");
        let events = store.recent_events(20).await.unwrap();
        assert!(
            events.iter().any(|e| e.level == Level::Warn && e.title.contains("needs the owner: no alternative worker")),
            "{events:?}"
        );
    }
}
