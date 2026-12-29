//! The plan master: keeps the planner pool at work for the whole run.

use super::queue::{EndedPlan, Pool, enqueue, pick_pending, publish, shown};
use super::request::stored_request;
use super::session::{clear_repair_pending, plan_as, resumable_sessions, resume_as};
use super::{MAX_PLANNERS, PlanAsk, PlanError, PlanRequest, Queued, ReadTools, held};
use crate::run::done::{RUN_DONE, is_done};
use crate::run::flow::FlowLimits;
use crate::run::prove::steers;
use crate::run::{LiveSessions, RunCtx, RunEvent, run_paused, wait_while_paused};
use andaime_agent::Ended;
use andaime_store::{AgentState, Level, NewEvent, StoreError, now_ms};
use std::collections::{HashMap, HashSet, VecDeque};
use tokio::sync::{broadcast, mpsc};

/// Runs the planner pool for the whole run: resumes every plan session a restart cut short
/// (open or `stopped`), plans at once on [`PLANNER`](super::PLANNER) when the run has no tasks, then runs every
/// request (from the overseer's `replan`/`split_task` and the feeder) on a free planner,
/// bringing up `master-plan-2`, `master-plan-3` on demand. Returns at shutdown, when every
/// sender is gone, or once the run is done: a done run plans nothing, and a request that comes
/// then is answered so.
pub async fn run_plan_master(ctx: RunCtx, tools: ReadTools, live: LiveSessions, mut requests: mpsc::Receiver<PlanAsk>) {
    let mut events = ctx.events.subscribe();
    if is_done(&ctx).await {
        tracing::info!("{RUN_DONE}: the plan master plans nothing");
        return;
    }
    // A paused run plans nothing: wait for the resume, or shutdown.
    if !wait_while_paused(&ctx, &mut events).await {
        return;
    }
    let mut master = Master::begin(ctx, tools, live).await;
    master.go(&mut events, &mut requests).await;
    master.end().await;
}

/// The plan master at work: what waits for a planner, and what runs.
struct Master {
    ctx: RunCtx,
    tools: ReadTools,
    live: LiveSessions,
    limits: FlowLimits,
    /// The plan sessions a shutdown cut short: whose, which, and what was asked of it.
    resumes: VecDeque<(String, u32, PlanRequest)>,
    /// The run is empty, and its first plan waits to be started.
    initial: bool,
    pending: Vec<PlanRequest>,
    pool: Pool,
    /// No request comes any more.
    closed: bool,
    /// What the overseer's digest was last told of the queue.
    published: String,
}

impl Master {
    /// Finds what a controller before this one left behind, and whether the run needs its first plan.
    async fn begin(ctx: RunCtx, tools: ReadTools, live: LiveSessions) -> Self {
        let limits = FlowLimits::for_settings(&ctx.settings);
        // A plan session left open or `stopped` by a shutdown is resumed, not started over. When
        // none is waiting, an empty run starts with a fresh plan on the base planner.
        let resumes = cut_short(&ctx).await;
        let initial = resumes.is_empty() && has_no_tasks(&ctx).await;
        release_stale_holds(&ctx, &resumes).await;
        // The queue of a controller that went away is gone with it.
        let published = String::new();
        publish(&ctx, &published).await;
        let (pending, pool) = (Vec::new(), Pool::default());
        Self { ctx, tools, live, limits, resumes, initial, pending, pool, closed: false, published }
    }

    /// Whether anything waits for a planner.
    fn has_work(&self) -> bool {
        self.initial || !self.resumes.is_empty() || !self.pending.is_empty()
    }

    /// Runs what waits and takes what is asked for, until shutdown or until nothing is left to do.
    async fn go(&mut self, events: &mut broadcast::Receiver<RunEvent>, requests: &mut mpsc::Receiver<PlanAsk>) {
        loop {
            if self.closed && !self.has_work() && self.pool.running.is_empty() {
                break;
            }
            // Pausing the run or holding the base planner holds the whole pool: no extra planner
            // may do the work a hold is stopping.
            let blocked = held(&self.ctx, &self.ctx.names.planner(1)).await || run_paused(&self.ctx).await;
            if !blocked && self.has_work() && is_done(&self.ctx).await {
                self.let_go().await;
                if self.pool.running.is_empty() {
                    break;
                }
            }
            if !blocked {
                // Resumes of sessions cut short come before new requests.
                self.start_resumes().await;
                self.start_initial();
                self.start_pending().await;
            }
            self.show().await;
            let (needs_events, can_recv) = (self.has_work(), !self.closed);
            tokio::select! {
                biased;
                () = self.ctx.shutdown.cancelled() => break,
                Some(ended) = self.pool.next_ended() => settle(&self.ctx, ended).await,
                // Wakes a held or paused pool when the owner lets it go on.
                _ = events.recv(), if needs_events => {}
                r = requests.recv(), if can_recv => match r {
                    Some(ask) => self.take(ask).await,
                    None => self.closed = true,
                }
            }
        }
    }

    /// Lets go of all that waits, for the run is done, and of the tasks that are held for it.
    async fn let_go(&mut self) {
        if let Some(req) = self.pending.first() {
            let reason = req.reason.clone();
            tracing::info!(%reason, "{RUN_DONE}: a re-plan request is not planned");
            let detail = format!("{RUN_DONE}, so this request was not planned: {reason}");
            let event = NewEvent {
                level: Level::Note,
                kind: "plan",
                subject: self.ctx.names.planner(1),
                title: "A re-plan was asked for after the run was done".into(),
                detail,
                link: "overview",
            };
            if let Err(e) = self.ctx.store.add_event(event).await {
                tracing::warn!(error = %e, "recording a plan event failed");
            }
        }
        let pending_targets: Vec<String> = self.pending.iter().flat_map(PlanRequest::replace_targets).collect();
        self.pending.clear();
        self.resumes.clear();
        self.initial = false;
        self.closed = true;
        clear_repair_pending(&self.ctx, &pending_targets).await;
    }

    /// Takes up the sessions that were cut short, each on its own planner.
    async fn start_resumes(&mut self) {
        while self.pool.has_room(&self.limits) {
            let next = next_resume(&self.ctx, &self.resumes, &self.pool.running).await;
            let Some(i) = next else { break };
            let Some((agent, session, req)) = self.resumes.remove(i) else { break };
            let (ctx, tools, live) = (self.ctx.clone(), self.tools.clone(), self.live.clone());
            let planner = agent.clone();
            let plan = async move { resume_as(&ctx, &tools, &planner, session, &live).await };
            self.pool.start(agent, req, plan);
        }
    }

    /// Starts the first plan of an empty run.
    fn start_initial(&mut self) {
        if self.initial && self.pool.has_room(&self.limits) {
            self.initial = false;
            self.start(self.ctx.names.planner(1), PlanRequest::initial("The run starts: plan the whole goal."));
        }
    }

    /// Starts the requests that wait, the most urgent first, while a planner is free.
    async fn start_pending(&mut self) {
        while self.pool.has_room(&self.limits) {
            let now = now_ms();
            let allow_fill = !self.ctx.models.masters_moved();
            let Some(i) = pick_pending(&mut self.pending, &self.pool.running, now, &self.limits, allow_fill) else {
                if !allow_fill {
                    self.drop_fills().await;
                }
                break;
            };
            let req = self.pending.remove(i);
            let Some(agent) = free_planner(&self.ctx, &self.pool.running, self.limits.max_planners()).await else {
                self.pending.insert(i, req);
                break;
            };
            self.start(agent, req);
        }
    }

    /// Starts the session of `req` on `planner`, for the pool to run.
    fn start(&mut self, planner: String, req: PlanRequest) {
        let (ctx, tools, live) = (self.ctx.clone(), self.tools.clone(), self.live.clone());
        let (agent, request) = (planner.clone(), req.clone());
        let plan = async move { plan_as(&ctx, &tools, &agent, &request, &live).await };
        self.pool.start(planner, req, plan);
    }

    /// Drops the refills that wait, if there are any: masters run on the worker model.
    async fn drop_fills(&mut self) {
        if !self.pending.iter().any(PlanRequest::is_fill) {
            return;
        }
        self.pending.retain(|p| !p.is_fill());
        let event = NewEvent {
            level: Level::Note,
            kind: "plan",
            subject: self.ctx.names.planner(1),
            title: "Planning paused: control routes capped".into(),
            detail: "Queued Fill requests were dropped because every paid control route is capped \
                     and masters run on the worker model."
                .into(),
            link: "tasks",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a plan throttle event failed");
        }
    }

    /// Tells the overseer's digest what runs and what waits, when that is something else than before.
    async fn show(&mut self) {
        let now_shown = shown(&self.pending, &self.pool.running);
        if now_shown != self.published {
            publish(&self.ctx, &now_shown).await;
            self.published = now_shown;
        }
    }

    /// Queues what is asked for, and says what became of it.
    async fn take(&mut self, ask: PlanAsk) {
        let (req, answer) = ask.split();
        let (kind, targets) = (req.kind.name(), req.replace_targets());
        let queued = enqueue(&mut self.pending, &self.pool.running, req, now_ms(), &self.limits);
        note_queued(&self.ctx, queued, kind, &targets, &self.limits).await;
        answer.send(queued);
    }

    /// Waits for what still runs, and clears the queue that the overseer's digest shows.
    async fn end(mut self) {
        // Shutdown stops every session at its next turn boundary; wait for each to record its end
        // before the pool returns.
        while let Some(ended) = self.pool.next_ended().await {
            settle(&self.ctx, ended).await;
        }
        publish(&self.ctx, "").await;
    }
}

/// The plan sessions a restart cut short, with what was asked of each.
async fn cut_short(ctx: &RunCtx) -> VecDeque<(String, u32, PlanRequest)> {
    let mut resumes = VecDeque::new();
    match resumable_sessions(ctx).await {
        Ok(found) => {
            for (agent, session) in found {
                let req = stored_request(ctx, &agent, session).await.unwrap_or_else(|| PlanRequest::overseer(""));
                resumes.push_back((agent, session, req));
            }
        }
        Err(e) => tracing::warn!(error = %e, "the planner pool could not read the plan sessions"),
    }
    resumes
}

/// Whether the run has no tasks yet and needs a plan for the whole goal.
async fn has_no_tasks(ctx: &RunCtx) -> bool {
    match ctx.store.task_counts(ctx.run_id).await {
        // Outcomes ask for their work themselves, a piece at a time.
        Ok(counts) if counts.is_empty() => !steers(ctx).await,
        Ok(_) => false,
        Err(e) => {
            tracing::warn!(error = %e, "the planner pool could not read the run's tasks");
            false
        }
    }
}

/// Lets go of the tasks that nobody repairs any more.
///
/// A repair hold persisted from a previous controller process is only meaningful while its
/// Split/Reissue plan session is still resumable (its request is in `resumes`). Any other hold
/// came from a queued request lost with the old process: release it so the task can be
/// dispatched again instead of staying held forever.
async fn release_stale_holds(ctx: &RunCtx, resumes: &VecDeque<(String, u32, PlanRequest)>) {
    let resumed_targets: HashSet<String> = resumes.iter().flat_map(|(_, _, req)| req.replace_targets()).collect();
    match ctx.store.open_tasks(ctx.run_id).await {
        Ok(tasks) => {
            for t in tasks {
                if t.data.repair_pending
                    && !resumed_targets.contains(&t.id)
                    && let Err(e) = ctx.store.set_task_repair_pending(&t.id, false).await
                {
                    tracing::warn!(task = %t.id, error = %e, "could not release a stale repair hold");
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not reconcile stale repair holds"),
    }
}

/// Records a request that got no place of its own in the queue. A refused one holds no task.
async fn note_queued(ctx: &RunCtx, queued: Queued, kind: &str, targets: &[String], limits: &FlowLimits) {
    let listed = if targets.is_empty() { String::new() } else { format!(" for {}", targets.join(", ")) };
    let (level, title, detail) = match queued {
        Queued::Waiting { .. } | Queued::Joined => return,
        Queued::Running => (
            Level::Note,
            "A plan request was coalesced with one already running",
            format!("A {kind} request{listed} was already being planned; the duplicate was not queued."),
        ),
        Queued::NoRoom => (
            Level::Note,
            "A plan request was not added to the one that waits",
            format!("A {kind} request{listed} belongs to a waiting request that has no room for more reasons."),
        ),
        Queued::Full => {
            tracing::warn!(kind, "a plan request was dropped: the plan queue is full");
            clear_repair_pending(ctx, targets).await;
            (
                Level::Warn,
                "A plan request was dropped: the plan queue is full",
                format!(
                    "A {kind} request{listed} was dropped because at most {} plan requests can wait. Any task held \
                     for repair was released; send the request again.",
                    limits.plan_queue_max.max(1)
                ),
            )
        }
    };
    let (subject, title) = (ctx.names.planner(1), title.to_owned());
    let event = NewEvent { level, kind: "plan", subject, title, detail, link: "tasks" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a plan queue event failed");
    }
}

/// Records how a planner's session ended. One that panicked closed nothing itself, so its session,
/// its planner and the tasks held for it are let go here.
async fn settle(ctx: &RunCtx, (planner, request, ended): EndedPlan) {
    let ended = match ended {
        Ok(ended) => ended,
        Err(e) => {
            tracing::error!(agent = %planner, error = %e, "a plan session broke off");
            if let Err(e) = close_broken_session(ctx, &planner).await {
                tracing::warn!(agent = %planner, error = %e, "could not close a broken plan session");
            }
            clear_repair_pending(ctx, &request.replace_targets()).await;
            Err(PlanError::BrokeOff(e.to_string()))
        }
    };
    report(ctx, &planner, ended).await;
}

async fn close_broken_session(ctx: &RunCtx, planner: &str) -> Result<(), StoreError> {
    let Some(agent) = ctx.store.agent(planner).await? else { return Ok(()) };
    let open = ctx.store.agent_session(planner, agent.session).await?.is_some_and(|s| s.ended.is_empty());
    if open {
        ctx.store.end_agent_session(planner, agent.session, "failed").await?;
    }
    ctx.store.set_agent_activity(planner, AgentState::Idle, "").await?;
    ctx.emit(RunEvent::Agent { id: planner.to_owned() });
    ctx.emit(RunEvent::Plan);
    Ok(())
}

/// The first resumable session whose planner is neither busy nor held on its own.
async fn next_resume(
    ctx: &RunCtx,
    resumes: &VecDeque<(String, u32, PlanRequest)>,
    busy: &HashMap<String, PlanRequest>,
) -> Option<usize> {
    for (i, (agent, _, _)) in resumes.iter().enumerate() {
        if !busy.contains_key(agent) && !held(ctx, agent).await {
            return Some(i);
        }
    }
    None
}

/// The first pool planner that is free and not held on its own. Extra planners are created
/// only when a session starts on them, so a run with one plan never brings them up.
async fn free_planner(ctx: &RunCtx, busy: &HashMap<String, PlanRequest>, max_planners: usize) -> Option<String> {
    for index in 1..=max_planners.min(MAX_PLANNERS) {
        let id = ctx.names.planner(index);
        if !busy.contains_key(&id) && !held(ctx, &id).await {
            return Some(id);
        }
    }
    None
}

async fn report(ctx: &RunCtx, agent: &str, ended: Result<Ended, PlanError>) {
    let (level, title, detail) = match ended {
        Ok(Ended::Finished) => return,
        Ok(Ended::Stopped) => (Level::Info, "The plan master stopped", String::new()),
        Ok(other) => (Level::Warn, "The plan master did not finish", format!("{other:?}")),
        Err(e) => (Level::Warn, "The plan master could not run", e.to_string()),
    };
    tracing::info!(agent, %title, %detail, "plan master");
    let event = NewEvent { level, kind: "plan", subject: agent.into(), title: title.into(), detail, link: "overview" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::error!(error = %e, "recording a plan event failed");
    }
}
