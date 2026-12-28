//! Starting a run: the parts of [`super`] wired together, in order, and wound down again at
//! shutdown.
//!
//! 1. The settings (`[project]`, `[[clusters]]` and their playbooks) and the models
//!    ([`ProviderModels`]: the run's roles over the accounts all projects share, [`ModelHub`]); the
//!    run is the project's current one.
//! 2. The supervisor creates the agents of every cluster, places them on online workers (never
//!    on `project.exclude_workers`) and carries on every session a stop cut short.
//! 3. The loops: the overseer and the watch first (they listen), then the merge gate, the
//!    dispatcher and the plan master (which plans at once when the run has no tasks). The
//!    overseer and the plan master are agents of the center cluster from the start, so the panel
//!    shows them and pausing the center holds them.
//!
//! At shutdown no session starts any more, the running ones stop at their next turn boundary
//! (at once after [`STOP_GRACE`]), then the loops stop, whatever the run still has of the
//! providers' accounts goes back, and the budget's writes are flushed. The workers stay connected
//! until then ([`Controller::join`](crate::Controller::join)), and the merge gate's running checks
//! stay open in the store: the next start takes their results.
//!
//! A run that is done ([`super::done`]) starts nothing: no agent is placed or resumed and no
//! loop runs, so nothing calls a provider. The panel still shows it, and its pause and stop
//! still work. The same holds from the moment a running run is done: its own stop fires.

use super::desk::{Desk, run_desk};
use super::dispatch::Dispatcher;
use super::feed::run_feeder;
use super::gate::crowded::run_splitter;
use super::gate::repair::run_mender;
use super::gate::{GateControl, GateExec, GateMetrics, HubExec, run_gate_with_control};
use super::host::{AgentHost, HubLink, Place, READ_ONLY_TOOLS, WorkerLink};
use super::model_hub::ModelHub;
use super::models::{ModelsError, ProviderModels};
use super::names::Names;
use super::overseer::{AgentControl, Overseer, Told, run_overseer};
use super::pace::run_pacer;
use super::plan::{CONTROL_CLUSTER, REPLAN_QUEUE, ReadTools, run_plan_master};
use super::pool::PoolBalancer;
use super::prove::{run_apart, run_critic, run_prover, run_walker, run_yours};
use super::repo;
use super::search::WebSearchTool;
use super::seats::run_seats;
use super::supervisor::{Supervisor, SupervisorError};
use super::tidy::run_tidier;
use super::tie::Tie;
use super::tools::agent_tools;
use super::watch::run_watch;
use super::{Caller, LiveSessions, Models, RunCtx};
use crate::config::{Config, ConfigError, Env, MODEL_ROLES, role_key};
use crate::git::{MAIN, Repos};
use crate::hub::{Hub, HubEvent};
use crate::sandbox::{NetProfile, OWN_SITES};
use andaime_agent::{HostCall, HostResult, PathRules, Role, ToolHost};
use andaime_store::{AgentState, AttemptState, BatchState, LeasePolicy, Level, NewAgent, NewEvent, Store, StoreError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Run events that may wait for a slow listener before it lags.
pub const EVENTS: usize = 1024;
/// How long running sessions get to reach a turn boundary at shutdown.
pub const STOP_GRACE: Duration = Duration::from_secs(15);
/// How long the sessions stopped at once after that get to record where they were.
const ABORT_GRACE: Duration = Duration::from_secs(5);
/// How long the loops get to stop after the sessions did.
const LOOPS_GRACE: Duration = Duration::from_secs(10);
/// The longest a run takes to wind down, apart from its last writes. The controller's whole stop
/// is built on it ([`LONGEST_STOP`](crate::LONGEST_STOP)).
pub const LONGEST_WIND_DOWN: Duration = STOP_GRACE.saturating_add(ABORT_GRACE).saturating_add(LOOPS_GRACE);
/// How long the merge gate waits, after a start, for the workers of the checks it left running: a
/// worker comes back within its longest pause between two tries to connect, 45 s.
const GATE_WORKERS_WAIT: Duration = Duration::from_secs(60);

/// Why a run could not start.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Models(#[from] ModelsError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
}

/// A started run.
pub struct Run {
    pub ctx: RunCtx,
    /// The concrete models, for what the [`Models`] contract does not carry (the scheduler
    /// pools the panel shows).
    pub models: Arc<ProviderModels>,
    pub supervisor: Supervisor,
    /// Shared gate landing lock used to serialize pause writes with landings.
    pub gate_control: Arc<GateControl>,
    /// Ends when the run has wound down, after the controller's shutdown fired.
    pub task: JoinHandle<()>,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run").field("run_id", &self.ctx.run_id).field("project", &self.ctx.settings.project).finish()
    }
}

/// What the controller already has that a run uses.
pub struct Parts<'a> {
    pub config: &'a Config,
    pub env: &'a Env,
    pub store: Store,
    pub hub: Arc<Hub>,
    pub repos: Arc<Repos>,
    /// The providers' accounts, shared with every other project's run.
    pub models: &'a Arc<ModelHub>,
}

/// Starts the project's run (see the module's docs) and returns at once; it runs until
/// `shutdown` fires.
///
/// # Errors
/// The configuration cannot make a run (no goal, a playbook that cannot be read, a provider
/// that cannot be built), or the store failed.
pub async fn start(parts: Parts<'_>, shutdown: CancellationToken) -> Result<Run, RunError> {
    let Parts { config, env, store, hub, repos, models } = parts;
    let settings = Arc::new(config.run_settings(&config.base_dir)?);
    if let Some(plan) = &settings.sandbox {
        let direct = |c: &&super::Cluster| plan.profiles.get(&c.network_profile) == Some(&NetProfile::Direct);
        for c in settings.clusters.iter().filter(|c| c.agents > 0).filter(direct) {
            tracing::warn!(cluster = %c.id, "its agents' sandboxes have the direct network: unfiltered, they reach anything");
        }
    }
    if let Some(reader) = hub.services().and_then(|s| s.reading().of(&settings.project)) {
        let own = settings.sandbox.as_ref().and_then(|plan| plan.profiles.get(OWN_SITES));
        let sites = if let Some(NetProfile::Read { hosts }) = own { hosts.as_slice() } else { &[] };
        reader.allow(&settings.project, sites);
    }
    let models = Arc::new(models.join(&config.roles, config.project.share(), &Tie::to(&config.project.ai_only))?);
    for role in MODEL_ROLES {
        if let Err(e) = models.routes(role) {
            tracing::warn!(role = role_key(role), error = %e, "a role has no model now; its sessions wait");
        }
    }
    let names = Names::new(store.agent_prefix(&settings.project).await?);
    let run = store.current_run(&settings.project).await?;
    let (events, _) = broadcast::channel(EVENTS);
    // The run's own stop: it fires after the sessions wound down, not with the controller's.
    let stop = CancellationToken::new();
    let gate_control = Arc::new(GateControl::new());
    let ctx = RunCtx {
        store: store.for_run(run.id),
        hub,
        repos,
        models: Arc::clone(&models) as Arc<dyn Models>,
        settings,
        run_id: run.id,
        names,
        events,
        shutdown: stop.clone(),
        live: Arc::default(),
        known: Arc::default(),
    };
    let link: Arc<dyn WorkerLink> = Arc::new(HubLink::of_run(&ctx));
    let mut tools = agent_tools(Arc::clone(&link));
    tools.push(Arc::new(WebSearchTool::from_config(config, env)?));
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), tools);
    // The hub's worker operations use the supervisor to evacuate agents safely before a repair.
    ctx.hub.attach_supervisor(supervisor.clone());
    if run.is_done() {
        return Ok(start_done(ctx, models, supervisor, shutdown, stop, &run, gate_control));
    }
    let begun = async {
        // One-shot migration under `lease_model = "optimistic"`: stored serial build tasks become
        // optimistic write intent before agents are resumed or dispatched (the marker lives in
        // the same transaction as the conversion).
        if ctx.settings.lease_policy == LeasePolicy::Optimistic
            && let Some(migrated) = ctx.store.migrate_leases_to_optimistic(run.id).await?
        {
            let event = NewEvent {
                level: Level::Info,
                kind: "lease",
                subject: ctx.settings.project.clone(),
                title: "Leases moved to optimistic".into(),
                detail: format!(
                    "{} legacy tasks now run with optimistic write intent; exclusive scopes stay hard.",
                    migrated.len()
                ),
                link: "tasks",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(error = %e, "could not record the lease migration event");
            }
            tracing::info!(run = run.id, migrated = migrated.len(), "leases moved to optimistic");
        }
        let desk = config.desk.enabled.then(|| (ctx.names.desk(), "desk"));
        for (id, role) in
            [(ctx.names.overseer(), "overseer"), (ctx.names.planner(1), "planner")].into_iter().chain(desk)
        {
            let agent = NewAgent { id, run_id: run.id, cluster: CONTROL_CLUSTER.into(), role: role.into() };
            ctx.store.upsert_agent(agent).await?;
        }
        let agents = supervisor.ensure_agents().await?;
        let placed = supervisor.place().await?;
        let resumed = supervisor.resume_all().await?;
        Ok::<_, SupervisorError>((agents, placed, resumed))
    };
    let (agents, placed, resumed) = match begun.await {
        Ok(begun) => begun,
        Err(e) => {
            // Sessions resumed before the failure stop with the run that never was.
            stop.cancel();
            supervisor.stop_all().await;
            models.close();
            ctx.hub.detach_supervisor(run.id);
            return Err(e.into());
        }
    };
    tracing::info!(
        run = run.id,
        project = %ctx.settings.project,
        agents = agents.len(),
        placed = placed.len(),
        resumed = resumed.len(),
        excluded = ?ctx.settings.exclude_workers,
        sandboxes = ctx.settings.sandbox.is_some(),
        "the run starts"
    );

    let loops = TaskTracker::new();
    let control: Arc<dyn AgentControl> = Arc::new(SupervisorControl(supervisor.clone()));
    let (replan, requests) = mpsc::channel(REPLAN_QUEUE);
    // Each listener gets its own snapshot closure over the supervisor's live sessions.
    let live = |supervisor: &Supervisor| {
        let (sup, told) = (supervisor.clone(), supervisor.clone());
        LiveSessions::new(move || sup.working_on()).with_tell(move |task, found| told.found_late(task, found))
    };
    // The listeners first: each subscribes before it is spawned, so it hears the others.
    loops.spawn(run_feeder(ctx.clone(), supervisor.clone(), replan.clone()));
    let overseer = Overseer {
        control: Arc::clone(&control),
        replan,
        phases: config.project.phases.clone(),
        live: live(&supervisor),
    };
    loops.spawn(run_overseer(ctx.clone(), overseer));
    if config.desk.enabled {
        let every = Duration::from_secs(u64::from(config.desk.every_secs));
        loops.spawn(run_desk(ctx.clone(), Desk { every }));
    }
    loops.spawn(run_watch(ctx.clone(), control));
    let gate_exec: Arc<dyn GateExec> = Arc::new(HubExec::of_run(&ctx));
    let tidy_exec = Arc::clone(&gate_exec);
    let gate_metrics = Arc::new(GateMetrics::new());
    if !ctx.settings.only_reads() {
        try_goals(&loops, &ctx, &gate_exec);
    }
    loops.spawn(run_seats(ctx.clone(), Arc::clone(&gate_exec)));
    loops.spawn({
        let (ctx, control, live) = (ctx.clone(), Arc::clone(&gate_control), live(&supervisor));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_gate_with_control(ctx, gate_exec, control, gate_metrics, live).await;
        }
    });
    loops.spawn(run_tidier(ctx.clone(), tidy_exec));
    loops.spawn(run_pacer(ctx.clone()));
    loops.spawn(run_mender(ctx.clone()));
    loops.spawn(run_splitter(ctx.clone()));
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link), supervisor.clone());
    loops.spawn(dispatcher.with_gate_control(Arc::clone(&gate_control)).run());
    loops.spawn(run_plan_master(ctx.clone(), read_tools(&ctx, &link), live(&supervisor), requests));
    let rebalance = config.project.rebalance_agents;
    if rebalance || ctx.settings.pool.autoscale {
        let every = Duration::from_secs(u64::from(config.project.rebalance_every_secs));
        loops.spawn(PoolBalancer::new(ctx.clone(), supervisor.clone(), every).with_rebalance(rebalance).run());
    }
    loops.close();

    let task =
        tokio::spawn(wind_down(Arc::clone(&ctx.hub), shutdown, stop, supervisor.clone(), loops, Arc::clone(&models)));
    Ok(Run { ctx, models, supervisor, gate_control, task })
}

/// The loops that write tests for the goals and try them on main: they start what was built, so a project whose
/// agents only read has none.
fn try_goals(loops: &TaskTracker, ctx: &RunCtx, gate_exec: &Arc<dyn GateExec>) {
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_prover(ctx, exec).await;
        }
    });
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_apart(ctx, exec).await;
        }
    });
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_walker(ctx, exec).await;
        }
    });
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_critic(ctx, exec).await;
        }
    });
    loops.spawn(run_yours(ctx.clone(), Arc::clone(gate_exec)));
}

/// A done run, after a restart: nothing starts (see the module's docs); its stop has fired.
fn start_done(
    ctx: RunCtx,
    models: Arc<ProviderModels>,
    supervisor: Supervisor,
    shutdown: CancellationToken,
    stop: CancellationToken,
    run: &andaime_store::RunRow,
    gate_control: Arc<GateControl>,
) -> Run {
    tracing::info!(
        run = run.id,
        project = %ctx.settings.project,
        commit = run.done_commit.as_deref().map_or("none", super::done::short),
        summary = run.done_summary.as_deref().unwrap_or_default(),
        "the run is done: nothing starts until the owner starts another"
    );
    stop.cancel();
    let loops = TaskTracker::new();
    loops.close();
    let task =
        tokio::spawn(wind_down(Arc::clone(&ctx.hub), shutdown, stop, supervisor.clone(), loops, Arc::clone(&models)));
    Run { ctx, models, supervisor, gate_control, task }
}

/// Waits until the workers whose gate checks the last stop left running are connected again, at
/// most `patience`. The gate starts a check over when its worker is away, and right after a start
/// they all are: without this wait no check would survive a restart.
async fn gate_workers_back(ctx: &RunCtx, patience: Duration) {
    // Subscribed before looking, so a worker that connects in between is heard.
    let mut hubs = ctx.hub.subscribe();
    let mut away = match gate_workers(ctx).await {
        Ok(workers) => workers,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the merge gate's running checks");
            return;
        }
    };
    let back = async {
        loop {
            for w in ctx.hub.live_workers() {
                away.remove(&w.id);
            }
            if away.is_empty() {
                return;
            }
            loop {
                match hubs.recv().await {
                    Ok(HubEvent::Workers) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    };
    tokio::select! {
        () = ctx.shutdown.cancelled() => {}
        waited = tokio::time::timeout(patience, back) => if waited.is_err() {
            tracing::info!("a merge gate worker did not come back in time: its checks start over");
        }
    }
}

/// The workers that run a check of the merge gate, by the store.
async fn gate_workers(ctx: &RunCtx) -> Result<HashSet<String>, StoreError> {
    let attempts = ctx.store.active_gate_attempts(ctx.run_id).await?;
    let mut workers: HashSet<String> =
        attempts.into_iter().filter(|a| a.state == AttemptState::Running).filter_map(|a| a.worker_id).collect();
    for batch in ctx.store.active_gate_batches(ctx.run_id).await? {
        if matches!(batch.state, BatchState::Constructing | BatchState::Checking) {
            workers.extend(batch.worker_id);
        }
    }
    workers.remove("");
    Ok(workers)
}

/// Waits for the project's shutdown or the controller's, then stops the run cleanly.
async fn wind_down(
    hub: Arc<Hub>,
    shutdown: CancellationToken,
    stop: CancellationToken,
    supervisor: Supervisor,
    loops: TaskTracker,
    models: Arc<ProviderModels>,
) {
    tokio::select! {
        () = shutdown.cancelled() => {}
        // The run is done, and stays only to be shown: the other projects get its reserve.
        () = stop.cancelled() => {
            models.give_up_reserve();
            shutdown.cancelled().await;
        }
    }
    tracing::info!(project = %supervisor.project(), "the run winds down");
    if tokio::time::timeout(STOP_GRACE.saturating_add(ABORT_GRACE), supervisor.wind_down(STOP_GRACE)).await.is_err() {
        // Their journals are on disk: they resume like after a crash.
        tracing::warn!("some of the run's sessions did not stop in time");
    }
    stop.cancel();
    if tokio::time::timeout(LOOPS_GRACE, loops.wait()).await.is_err() {
        tracing::warn!(left = loops.len(), "some of the run's loops did not stop in time");
    }
    hub.detach_supervisor(supervisor.run_id());
    // Its context outlives it (the panel): the accounts must not wait for that.
    models.close();
    models.budget().flush().await;
    tracing::info!(project = %supervisor.project(), "the run stopped");
}

/// The overseer's and the watchdogs' hands on the agents: the supervisor.
struct SupervisorControl(Supervisor);

#[async_trait]
impl AgentControl for SupervisorControl {
    async fn pause(&self, agent: &str, reason: &str) {
        // At the next turn boundary, as the contract says: the turn's work is kept.
        if let Err(e) = self.0.hold(agent, AgentState::Paused, reason).await {
            tracing::warn!(%agent, error = %e, "could not pause an agent");
        }
    }

    async fn resume(&self, agent: &str) -> Result<(), String> {
        self.0.resume(agent).await.map(drop).map_err(|e| e.to_string())
    }

    async fn message(&self, agent: &str, text: &str) -> Told {
        self.0.tell(agent, text).await
    }

    async fn release(&self, agent: &str, task: &str) {
        if let Err(e) = self.0.take_task(agent, task, "split").await {
            tracing::warn!(%agent, %task, error = %e, "could not take a task off its agent");
        }
    }
}

/// The plan master's read-only worker tools, on a clean, verified, per-project checkout of the
/// latest main.
fn read_tools(ctx: &RunCtx, link: &Arc<dyn WorkerLink>) -> ReadTools {
    let specs = andaime_tools::Registry::standard()
        .specs()
        .into_iter()
        .filter(|s| READ_ONLY_TOOLS.contains(&s.name.as_str()) && ctx.settings.lets(&s.name))
        .collect();
    let host = MasterReads { ctx: ctx.clone(), link: Arc::clone(link), ready: tokio::sync::Mutex::new(None) };
    ReadTools { specs, host: Arc::new(host), workspace: None }
}

/// Why one worker's read checkout could not be prepared.
enum PrepareFailure {
    Cancelled,
    Failed { message: String, code: String, worker_fault: bool },
}

impl PrepareFailure {
    fn failed(message: impl Into<String>, code: &str, worker_fault: bool) -> Self {
        Self::Failed { message: message.into(), code: code.to_owned(), worker_fault }
    }

    fn from_repo(e: repo::RepoRunError) -> Self {
        match e {
            repo::RepoRunError::Cancelled => Self::Cancelled,
            // The link failed, not the worker: a stopping or slow controller fails it too.
            repo::RepoRunError::Link(e) => Self::failed(e.to_string(), "worker_lost", false),
            repo::RepoRunError::Output { content, code, worker_fault } => {
                // A controller-side idempotency clash (the same exec id with another payload) is
                // our own mistake, never the worker's fault: do not quarantine a healthy worker.
                if content.contains(andaime_store::OTHER_CALL) {
                    return Self::failed(crate::hub::informative_line(&content), "exec_id_conflict", false);
                }
                let fault = crate::hub::typed_fault(&content, code.as_deref(), worker_fault);
                Self::failed(crate::hub::informative_line(&content), fault.code, fault.worker_fault)
            }
        }
    }
}

/// Whether an error says the worker does not know the newer read-only action (an older worker):
/// then the controller falls back to `checkout` + `sync` with the same verification.
fn unsupported_action(e: &repo::RepoRunError) -> bool {
    e.content().is_some_and(|content| {
        let lower = content.to_ascii_lowercase();
        lower.contains("unknown variant `sync_readonly`") || lower.contains("bad repo input")
    })
}

/// Checks a read-checkout answer: a merge is never a success without `merged: true` and no
/// conflicts; the head/tree must be the expected commit/tree and the tree clean.
fn check_read_answer(
    answer: &Value,
    main: &str,
    tree: Option<&str>,
    require_clean: bool,
) -> Result<(), PrepareFailure> {
    if let Some(merged) = answer.get("merged").and_then(Value::as_bool)
        && !merged
    {
        let conflicts: Vec<&str> = answer
            .get("conflicts")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let shown = if conflicts.is_empty() { "unknown".to_owned() } else { conflicts.join(", ") };
        return Err(PrepareFailure::failed(
            format!("sync did not merge cleanly (conflicts: {shown})"),
            "branch_conflict",
            false,
        ));
    }
    if let Some(conflicts) = answer.get("conflicts").and_then(Value::as_array)
        && !conflicts.is_empty()
    {
        let conflicts: Vec<&str> = conflicts.iter().filter_map(Value::as_str).collect();
        return Err(PrepareFailure::failed(
            format!("merge conflicts remain: {}", conflicts.join(", ")),
            "branch_conflict",
            false,
        ));
    }
    if let Some(head) = answer.get("head").and_then(Value::as_str).filter(|h| !h.is_empty())
        && head != main
    {
        return Err(PrepareFailure::failed(
            format!("the read checkout is at {head}, not {main}"),
            "worktree_dirty",
            false,
        ));
    }
    if let Some(tree) = tree
        && let Some(got) = answer.get("tree").and_then(Value::as_str).filter(|t| !t.is_empty())
        && got != tree
    {
        return Err(PrepareFailure::failed(
            format!("the read checkout's tree is {got}, not {tree}"),
            "worktree_dirty",
            false,
        ));
    }
    match answer.get("clean").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        Some(false) => {
            Err(PrepareFailure::failed("the read checkout is not clean after preparation", "worktree_dirty", false))
        }
        None if require_clean => {
            Err(PrepareFailure::failed("the read checkout did not report a clean state", "repo_failed", false))
        }
        None => Ok(()),
    }
}

/// Runs the masters' read-only tools on a healthy online worker in a clean, verified,
/// per-project read checkout (`masters/<project>/main`), brought up to date whenever main moves.
/// One host is shared by the planners of the pool: `prepare` holds `ready` across preparation.
/// Every preparation attempt uses fresh exec ids (a ULID suffix) so a failed result in the
/// worker's journal is never replayed for the same worker/project/commit. On any failure the
/// next healthy worker is tried; conflicts are never treated as success.
struct MasterReads {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    /// The worker whose read checkout holds main, the project and the commit it holds.
    ready: tokio::sync::Mutex<Option<(String, String, String)>>,
}

impl MasterReads {
    /// Whether `worker` is still a healthy choice for read work.
    fn eligible(&self, worker: &str, live: &HashMap<String, (bool, u32)>) -> bool {
        !self.ctx.settings.exclude_workers.contains(&worker.to_owned())
            && !self.ctx.hub.cached_quarantined(worker)
            && live.get(worker).is_none_or(|(draining, _)| !draining)
            && self
                .link
                .worker_caps(worker)
                .is_none_or(|caps| caps.tools.is_empty() || caps.tools.iter().any(|t| t == "repo"))
    }

    /// Prepares and verifies the read checkout on `worker`: a modern worker gets the guarded
    /// `sync_readonly` (force-reset/clean/rebuild) followed by `verify_checkout`; an older one
    /// gets `checkout` + verified clean `sync`, whose conflicts are failures.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_on(
        &self,
        worker: &str,
        project: &str,
        main: &str,
        tree: Option<&str>,
        dir: &str,
        attempt: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PrepareFailure> {
        let caps = self.link.worker_caps(worker);
        let modern = caps.as_ref().is_none_or(|c| c.checkout_commit && c.verify_checkout);
        if modern {
            let exec = repo::readonly_sync_exec(
                repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "sync_readonly", attempt),
                project,
                worker,
                dir,
                main,
                &self.ctx.names.master_reads(),
            );
            match repo::run(self.link.as_ref(), exec, None, cancel).await {
                Ok(out) => {
                    let answer: Value = serde_json::from_str(&out.content).map_err(|e| {
                        PrepareFailure::failed(
                            format!("sync_readonly answered with bad JSON: {e}"),
                            "repo_failed",
                            false,
                        )
                    })?;
                    check_read_answer(&answer, main, tree, true)?;
                    return self.verify_on(worker, project, main, tree, dir, attempt, cancel, true).await;
                }
                Err(e) if unsupported_action(&e) => {
                    tracing::debug!(worker, "the worker does not support sync_readonly; using checkout + sync");
                }
                Err(e) => return Err(PrepareFailure::from_repo(e)),
            }
        }
        // Older worker: checkout main, then sync origin/main into it, checking every answer.
        let checkout = repo::checkout_exec(
            repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "checkout", attempt),
            (project, worker, dir),
            (MAIN, MAIN),
            &self.ctx.names.master_reads(),
        );
        let out = repo::run(self.link.as_ref(), checkout, None, cancel).await.map_err(PrepareFailure::from_repo)?;
        if let Ok(answer) = serde_json::from_str::<Value>(&out.content) {
            check_read_answer(&answer, main, tree, false)?;
        }
        let sync = repo::sync_exec(
            repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "sync", attempt),
            worker,
            dir,
            MAIN,
            &self.ctx.names.master_reads(),
        );
        let out = repo::run(self.link.as_ref(), sync, None, cancel).await.map_err(PrepareFailure::from_repo)?;
        let answer: Value = serde_json::from_str(&out.content)
            .map_err(|e| PrepareFailure::failed(format!("sync answered with bad JSON: {e}"), "repo_failed", false))?;
        // `try_sync_conflicts` refuses a malformed answer instead of reading it as no conflicts.
        repo::try_sync_conflicts(&out.content).map_err(|e| PrepareFailure::failed(e, "repo_failed", false))?;
        check_read_answer(&answer, main, tree, false)?;
        // Older workers that know `verify_checkout` get the explicit commit/tree/clean proof too;
        // ones that do not are verified by the sync answer's head/tree/clean fields above.
        if caps.as_ref().is_some_and(|c| c.verify_checkout) {
            self.verify_on(worker, project, main, tree, dir, attempt, cancel, false).await?;
        }
        Ok(())
    }

    /// Asks the worker's `verify_checkout` to prove the read checkout is at `main`, has the
    /// expected tree and is clean. `required` fails when the worker does not know the action.
    #[allow(clippy::too_many_arguments)]
    async fn verify_on(
        &self,
        worker: &str,
        project: &str,
        main: &str,
        tree: Option<&str>,
        dir: &str,
        attempt: &str,
        cancel: &CancellationToken,
        required: bool,
    ) -> Result<(), PrepareFailure> {
        let input = match tree {
            Some(tree) => json!({"action": "verify_checkout", "dir": dir, "commit": main, "tree": tree}),
            None => json!({"action": "verify_checkout", "dir": dir, "commit": main}),
        };
        let exec = repo::repo_exec(
            repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "verify", attempt),
            worker,
            input,
            repo::PWD_TIMEOUT_SECS,
            &self.ctx.names.master_reads(),
        );
        match repo::run(self.link.as_ref(), exec, None, cancel).await {
            Ok(out) => {
                let answer: Value = serde_json::from_str(&out.content).map_err(|e| {
                    PrepareFailure::failed(
                        format!("verify_checkout answered with bad JSON: {e}"),
                        "checkout_corrupt",
                        true,
                    )
                })?;
                let head = answer.get("head").and_then(Value::as_str).unwrap_or_default();
                if head != main {
                    return Err(PrepareFailure::failed(
                        format!("verify_checkout reports head `{head}`, not {main}"),
                        "checkout_corrupt",
                        true,
                    ));
                }
                if let Some(tree) = tree {
                    let got = answer.get("tree").and_then(Value::as_str).unwrap_or_default();
                    if got != tree {
                        return Err(PrepareFailure::failed(
                            format!("verify_checkout reports tree `{got}`, not {tree}"),
                            "checkout_corrupt",
                            true,
                        ));
                    }
                }
                if answer.get("clean").and_then(Value::as_bool) != Some(true) {
                    return Err(PrepareFailure::failed(
                        "verify_checkout reports the read checkout is not clean",
                        "worktree_dirty",
                        false,
                    ));
                }
                Ok(())
            }
            Err(e) if !required && unsupported_action(&e) => Ok(()),
            Err(e) => Err(PrepareFailure::from_repo(e)),
        }
    }

    /// The worker to read on, its checkout at the latest main. `Err` is the tool's answer.
    async fn prepare(&self, cancel: &CancellationToken) -> Result<String, String> {
        let project = self.ctx.settings.project.clone();
        let main = match self.ctx.repos.rev(&project, MAIN).await {
            Ok(Some(main)) => main,
            Ok(None) => {
                return Err("Error: the repository has no commit on main yet, so there is nothing to read. Plan \
                            from the goal alone."
                    .into());
            }
            Err(e) => return Err(format!("Error: the repository cannot be read now: {e}. Try again later.")),
        };
        let tree = self.ctx.repos.tree(&project, &main).await.ok();
        // Candidate workers: online, not excluded, not quarantined/draining, with the repo tool.
        let live: HashMap<String, (bool, u32)> =
            self.ctx.hub.live_workers().into_iter().map(|w| (w.id, (w.draining, w.load.running))).collect();
        let mut candidates: Vec<String> = self.link.online().into_iter().filter(|w| self.eligible(w, &live)).collect();
        // Prefer the least loaded worker (hub heartbeat); keep the link order for ties/legacy.
        candidates.sort_by_key(|w| live.get(w).map_or(0, |(_, running)| *running));
        let mut ready = self.ready.lock().await;
        if let Some((worker, ready_project, at)) = ready.as_ref()
            && ready_project == &project
            && at == &main
            && candidates.contains(worker)
        {
            return Ok(worker.clone());
        }
        if candidates.is_empty() {
            return Err("Error: no healthy worker is online to read the repository on. Try again in a minute.".into());
        }
        if let Some((worker, _, _)) = ready.as_ref().filter(|(w, ..)| candidates.contains(w))
            && let Some(pos) = candidates.iter().position(|w| w == worker)
        {
            let worker = candidates.remove(pos);
            candidates.insert(0, worker);
        }
        let dir = repo::master_read_dir(&project);
        let mut failures: Vec<String> = Vec::new();
        for worker in candidates {
            // A read-only sync can catch another reader (a gate audit) briefly inside the same
            // master checkout: that is transient, not a fault of the worker. Retry the same
            // worker a few times with fresh exec ids before moving on.
            let mut tries = 0usize;
            loop {
                let attempt = repo::new_ulid();
                match self.prepare_on(&worker, &project, &main, tree.as_deref(), &dir, &attempt, cancel).await {
                    Ok(()) => {
                        *ready = Some((worker.clone(), project.clone(), main.clone()));
                        return Ok(worker);
                    }
                    Err(PrepareFailure::Cancelled) => return Err("Error: the read checkout was cancelled.".into()),
                    Err(PrepareFailure::Failed { message, code, worker_fault }) => {
                        if message.contains("is in use by a running call") && tries < 12 {
                            tries += 1;
                            if cancel.is_cancelled() {
                                return Err("Error: the read checkout was cancelled.".into());
                            }
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            continue;
                        }
                        tracing::warn!(
                            worker = %worker,
                            project = %self.ctx.settings.project,
                            commit = repo::short_commit(&main),
                            code,
                            %message,
                            "master read checkout failed on a worker; trying the next healthy one"
                        );
                        self.ctx
                            .hub
                            .record_worker_fault(&worker, &code, worker_fault, &self.ctx.names.master_reads(), &message)
                            .await;
                        failures.push(format!("{worker}: {message}"));
                        break;
                    }
                }
            }
        }
        *ready = None;
        let detail: String =
            failures.iter().take(4).cloned().collect::<Vec<_>>().join("; ").chars().take(400).collect();
        let event = NewEvent {
            level: Level::Warn,
            kind: "worker",
            subject: project,
            title: "Master reads could not prepare a clean checkout".into(),
            detail: detail.clone(),
            link: "fleet",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record the read checkout failure");
        }
        Err(format!(
            "Error: the repository could not be checked out on any healthy worker ({}). Try again later.",
            if detail.is_empty() { "no answer".to_owned() } else { detail }
        ))
    }
}

#[async_trait]
impl ToolHost for MasterReads {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if !READ_ONLY_TOOLS.contains(&call.name) {
            return HostResult::error(format!("Error: there is no tool `{}`.", call.name));
        }
        let worker = match self.prepare(call.cancel).await {
            Ok(w) => w,
            Err(answer) => return HostResult::error(answer),
        };
        let caller = Caller { agent: self.ctx.names.master_reads(), session: 0, role: Role::Planner, task: None };
        let place = Place { worker, dir: repo::master_read_dir(&self.ctx.settings.project), sandbox: None };
        let host = AgentHost::new(self.ctx.clone(), Arc::clone(&self.link), place, PathRules::default(), caller, &[]);
        host.call(call).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::host::LinkError;
    use crate::run::{GateSettings, ModelRole, Models, RunSettings, Spend, Unavailable};
    use andaime_agent::{LadderConfig, Routes};
    use andaime_core::{ToolOutput, Usage, UsageRole};
    use andaime_proto::{Capabilities, Sandbox, SandboxCaps};
    use andaime_store::{AttemptCarry, EnrollOutcome, Enrollment, NewExec, NewTask, NewToken, Store, TaskData};
    use futures::stream::BoxStream;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    struct NoModels;

    impl Models for NoModels {
        fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
            Err(Unavailable::NotConfigured(role))
        }
        fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}
        fn spend(&self) -> Vec<Spend> {
            Vec::new()
        }
    }

    struct ReadLink {
        online: Vec<String>,
        caps: Mutex<HashMap<String, Capabilities>>,
        answers: Mutex<HashMap<(String, String), ToolOutput>>,
        execs: Mutex<Vec<NewExec>>,
    }

    impl ReadLink {
        fn new(online: &[&str], caps: &[&str], answers: Vec<(&str, &str, ToolOutput)>) -> Arc<Self> {
            let mut map = HashMap::new();
            for (worker, action, answer) in answers {
                map.insert((worker.to_owned(), action.to_owned()), answer);
            }
            let caps = caps
                .iter()
                .map(|w| {
                    (
                        (*w).to_owned(),
                        Capabilities {
                            tools: vec!["repo".into()],
                            checkout_commit: true,
                            verify_checkout: true,
                            ..Capabilities::default()
                        },
                    )
                })
                .collect();
            Arc::new(Self {
                online: online.iter().map(|w| (*w).to_owned()).collect(),
                caps: Mutex::new(caps),
                answers: Mutex::new(map),
                execs: Mutex::new(Vec::new()),
            })
        }

        fn actions(&self) -> Vec<(String, String)> {
            self.execs
                .lock()
                .unwrap()
                .iter()
                .map(|e| {
                    (e.worker_id.clone(), e.input.get("action").and_then(Value::as_str).unwrap_or_default().to_owned())
                })
                .collect()
        }
    }

    #[async_trait]
    impl WorkerLink for ReadLink {
        fn online(&self) -> Vec<String> {
            self.online.clone()
        }
        fn worker_caps(&self, worker: &str) -> Option<Capabilities> {
            self.caps.lock().unwrap().get(worker).cloned()
        }
        fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
            Vec::new()
        }
        async fn run(
            &self,
            exec: NewExec,
            _sandbox: Option<Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default().to_owned();
            let key = (exec.worker_id.clone(), action.clone());
            self.execs.lock().unwrap().push(exec);
            match self.answers.lock().unwrap().get(&key).cloned() {
                Some(out) => Ok(out),
                None => Ok(ToolOutput::error(format!("Error: bad repo input: unknown variant `{action}`"))),
            }
        }
        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    struct World {
        _dir: tempfile::TempDir,
        ctx: RunCtx,
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("HOME", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    async fn enroll(store: &Store, name: &str) -> String {
        let token = format!("t-{name}");
        store
            .create_token(NewToken { id: &token, secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) })
            .await
            .unwrap();
        let req = Enrollment { token_id: token, secret: "s".into(), name: name.into(), capabilities: json!({}) };
        match store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap() {
            EnrollOutcome::Enrolled { worker_id, .. } => worker_id,
            EnrollOutcome::Refused(p) => panic!("refused: {p:?}"),
        }
    }

    async fn world(workers: &[&str]) -> (World, Vec<String>, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "--quiet"]);
        std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "--quiet", "-m", "first"]);
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let repos = Repos::new(&data).unwrap();
        repos.init("demo").await.unwrap();
        repos.import("demo", &src).await.unwrap();
        let main = repos.rev("demo", MAIN).await.unwrap().unwrap();
        let tree = repos.tree("demo", &main).await.unwrap();
        let store = Store::open(&data.join("andaime.db")).await.unwrap();
        let mut ids = Vec::new();
        for w in workers {
            ids.push(enroll(&store, w).await);
        }
        let run_id = store.current_run("demo").await.unwrap().id;
        let shutdown = CancellationToken::new();
        let hub = Hub::new(
            store.clone(),
            Arc::new(andaime_pki::Ca::generate().unwrap()),
            Duration::from_secs(10),
            shutdown.clone(),
        );
        let (events, _) = broadcast::channel(64);
        let settings = RunSettings {
            project: "demo".into(),
            goal: "a demo".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: None,
            checks: Vec::new(),
            clusters: Vec::new(),
            exclude_workers: Vec::new(),
            max_send_backs: 3,
            lease_policy: LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate: GateSettings::default(),
            pool: crate::run::scale::PoolSettings::default(),
            helpers: andaime_store::HelperLimits::default(),
            review_every: Duration::from_secs(900),
            max_turns: 50,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            flow: crate::run::FlowSettings::default(),
        };
        let ctx = RunCtx {
            store,
            hub,
            repos: Arc::new(repos),
            models: Arc::new(NoModels) as Arc<dyn Models>,
            settings: Arc::new(settings),
            run_id,
            names: crate::run::names::Names::default(),
            events,
            shutdown,
            live: Arc::default(),
            known: Arc::default(),
        };
        (World { _dir: dir, ctx }, ids, main, tree)
    }

    #[tokio::test]
    async fn the_gate_waits_for_the_workers_of_its_running_checks_but_not_for_ever() {
        let (w, ids, ..) = world(&["a"]).await;
        let (ctx, store) = (&w.ctx, &w.ctx.store);
        let back = async |patience: Duration| {
            tokio::time::timeout(Duration::from_secs(2), gate_workers_back(ctx, patience)).await.is_ok()
        };
        let long = Duration::from_secs(600);
        assert!(back(long).await, "no check was running");

        let task = NewTask {
            key: "a".into(),
            cluster: "build".into(),
            title: "a".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: vec![],
            data: TaskData::default(),
        };
        store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap();
        let gate = store.gate_enter(ctx.run_id, "T-001").await.unwrap();
        let (dir, branch, carry) = ("gate-attempts/demo/1.0", "gate/T-001.1.0", AttemptCarry::default());
        store.claim_gate_attempt(gate, 0, 0, &ids[0], dir, branch, "plan", "", carry).await.unwrap().unwrap();
        assert!(!back(long).await, "its worker is away");
        assert!(back(Duration::from_millis(10)).await, "a worker that stays away holds nothing up");
        let _rx = ctx.hub.attach(&ids[0], Capabilities::default());
        assert!(back(long).await, "its worker is there");
        ctx.hub.reap(Duration::ZERO);
        ctx.shutdown.cancel();
        assert!(back(long).await, "a stop ends the wait");
    }

    fn reads(ctx: &RunCtx, link: &Arc<ReadLink>) -> MasterReads {
        MasterReads {
            ctx: ctx.clone(),
            link: Arc::clone(link) as Arc<dyn WorkerLink>,
            ready: tokio::sync::Mutex::new(None),
        }
    }

    fn sync_answer(main: &str, tree: &str, clean: bool) -> ToolOutput {
        ToolOutput::ok(
            json!({"dir": "masters/demo/main", "head": main, "tree": tree, "clean": clean, "rebuilt": false})
                .to_string(),
        )
    }

    fn verify_answer(main: &str, tree: &str, clean: bool) -> ToolOutput {
        ToolOutput::ok(json!({"dir": "masters/demo/main", "head": main, "tree": tree, "clean": clean}).to_string())
    }

    #[tokio::test]
    async fn master_reads_prepare_uses_per_project_verified_checkout_and_fails_over() {
        let (w, ids, main, tree) = world(&["a", "b"]).await;
        let (bad, good) = (&ids[0], &ids[1]);
        let link = ReadLink::new(
            &[bad.as_str(), good.as_str()],
            &[bad.as_str(), good.as_str()],
            vec![
                (
                    bad.as_str(),
                    "sync_readonly",
                    ToolOutput::error("Error: the git directory has a broken reflog, which the worker cannot use")
                        .with_metadata(json!({"code": "git_unreadable", "worker_fault": true})),
                ),
                (good.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
                (good.as_str(), "verify_checkout", verify_answer(&main, &tree, true)),
            ],
        );
        let host = reads(&w.ctx, &link);
        let cancel = CancellationToken::new();
        assert_eq!(host.prepare(&cancel).await.unwrap(), *good);
        let actions = link.actions();
        assert_eq!(
            actions,
            vec![
                (bad.clone(), "sync_readonly".to_owned()),
                (good.clone(), "sync_readonly".to_owned()),
                (good.clone(), "verify_checkout".to_owned()),
            ],
            "{actions:?}"
        );
        // Per-project directory, exact commit, and valid fresh exec ids.
        {
            let execs = link.execs.lock().unwrap();
            for e in execs.iter() {
                let id = e.id.as_deref().unwrap();
                assert!(andaime_store::valid_exec_id(id) && id.len() <= 128, "{id}");
                assert_eq!(e.input["dir"], "masters/demo/main");
                assert_eq!(e.requested_by, "master-reads");
                if e.input["action"] == "sync_readonly" {
                    assert_eq!(e.input["project"], "demo");
                    assert_eq!(e.input["commit"].as_str(), Some(main.as_str()));
                }
            }
            let ids: std::collections::HashSet<&str> = execs.iter().map(|e| e.id.as_deref().unwrap()).collect();
            assert_eq!(ids.len(), execs.len(), "every step has a distinct exec id");
        }
        // The failing worker's fault is recorded in its typed ledger.
        let faults = w.ctx.store.worker_faults(bad).await.unwrap();
        assert_eq!(faults.len(), 1);
        assert_eq!(
            (faults[0]["code"].as_str(), faults[0]["worker_fault"].as_bool()),
            (Some("git_unreadable"), Some(true))
        );
        // Ready at the same commit: no preparation calls are repeated.
        let before = link.execs.lock().unwrap().len();
        assert_eq!(host.prepare(&cancel).await.unwrap(), *good);
        assert_eq!(link.execs.lock().unwrap().len(), before);
        // A fresh host (e.g. after a failure/retry) uses fresh exec ids, never the journal's.
        let first_ids: Vec<String> =
            link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
        let host2 = reads(&w.ctx, &link);
        assert_eq!(host2.prepare(&cancel).await.unwrap(), *good);
        let second_ids: Vec<String> =
            link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
        assert!(
            second_ids[first_ids.len()..].iter().all(|id| !first_ids.contains(id)),
            "a new preparation attempt must use fresh exec ids: {first_ids:?} then {second_ids:?}"
        );
    }

    #[tokio::test]
    async fn master_reads_reject_conflicts_unclean_and_mismatched_verify_then_use_a_healthy_worker() {
        let (w, ids, main, tree) = world(&["conflict", "dirty", "mismatch", "good"]).await;
        let (c, d, m, g) = (&ids[0], &ids[1], &ids[2], &ids[3]);
        let conflict = ToolOutput::ok(
            json!({"dir": "masters/demo/main", "merged": false, "conflicts": ["src/a.rs"], "head": main, "clean": true})
                .to_string(),
        );
        // An unparsable sync answer must never count as success either.
        let garbled = ToolOutput::ok("done");
        let link = ReadLink::new(
            &[c.as_str(), d.as_str(), m.as_str(), g.as_str()],
            &[c.as_str(), d.as_str(), m.as_str(), g.as_str()],
            vec![
                (c.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
                (d.as_str(), "sync_readonly", sync_answer(&main, &tree, false)),
                (m.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
                (m.as_str(), "verify_checkout", verify_answer(&main, &tree, false)),
                (g.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
                (g.as_str(), "verify_checkout", verify_answer(&main, &tree, true)),
            ],
        );
        // Only the conflict worker gets a conflict answer in this run.
        link.answers.lock().unwrap().insert((c.clone(), "sync_readonly".into()), conflict);
        let host = reads(&w.ctx, &link);
        let cancel = CancellationToken::new();
        assert_eq!(host.prepare(&cancel).await.unwrap(), *g);
        let actions = link.actions();
        assert_eq!(
            actions,
            vec![
                (c.clone(), "sync_readonly".to_owned()),
                (d.clone(), "sync_readonly".to_owned()),
                (m.clone(), "sync_readonly".to_owned()),
                (m.clone(), "verify_checkout".to_owned()),
                (g.clone(), "sync_readonly".to_owned()),
                (g.clone(), "verify_checkout".to_owned()),
            ],
            "{actions:?}"
        );
        let conflict_faults = w.ctx.store.worker_faults(c).await.unwrap();
        assert_eq!(
            (conflict_faults[0]["code"].as_str(), conflict_faults[0]["worker_fault"].as_bool()),
            (Some("branch_conflict"), Some(false)),
            "a conflict is not a worker fault"
        );
        // Garbled JSON is rejected and fails over too.
        let host = ReadLink::new(
            &[d.as_str(), g.as_str()],
            &[d.as_str(), g.as_str()],
            vec![
                (d.as_str(), "sync_readonly", garbled),
                (g.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
                (g.as_str(), "verify_checkout", verify_answer(&main, &tree, true)),
            ],
        );
        let host = reads(&w.ctx, &host);
        assert_eq!(host.prepare(&cancel).await.unwrap(), *g);
    }

    #[tokio::test]
    async fn master_reads_legacy_worker_conflict_is_not_success_and_retries_have_fresh_ids() {
        let (w, ids, main, tree) = world(&["old"]).await;
        let old = &ids[0];
        let link = ReadLink::new(
            &[old.as_str()],
            &[old.as_str()],
            vec![
                (
                    old.as_str(),
                    "checkout",
                    ToolOutput::ok(json!({"dir": "masters/demo/main", "head": main, "from": "base"}).to_string()),
                ),
                (old.as_str(), "sync", ToolOutput::ok(json!({"merged": false, "conflicts": ["src/a.rs"]}).to_string())),
            ],
        );
        link.caps.lock().unwrap().get_mut(old).unwrap().checkout_commit = false;
        link.caps.lock().unwrap().get_mut(old).unwrap().verify_checkout = false;
        let host = reads(&w.ctx, &link);
        let cancel = CancellationToken::new();
        let err = host.prepare(&cancel).await.unwrap_err();
        assert!(err.contains("could not be checked out on any healthy worker"), "{err}");
        assert!(err.contains("did not merge cleanly") || err.contains("conflict"), "{err}");
        let first: Vec<String> = link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
        // A second attempt (same commit) must use fresh exec ids, not replay the failure.
        let err2 = host.prepare(&cancel).await.unwrap_err();
        assert!(err2.contains("could not be checked out"), "{err2}");
        let second: Vec<String> = link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
        assert_eq!(second.len(), first.len() * 2, "both attempts ran their checkout and sync");
        assert!(second[first.len()..].iter().all(|id| !first.contains(id)), "{first:?} then {second:?}");

        // A clean legacy sync (merged true, no conflicts, clean, head/tree match) succeeds.
        let good = ReadLink::new(
            &[old.as_str()],
            &[old.as_str()],
            vec![
                (
                    old.as_str(),
                    "checkout",
                    ToolOutput::ok(json!({"dir": "masters/demo/main", "head": main, "from": "base"}).to_string()),
                ),
                (
                    old.as_str(),
                    "sync",
                    ToolOutput::ok(
                        json!({"merged": true, "conflicts": [], "head": main, "tree": tree, "clean": true}).to_string(),
                    ),
                ),
            ],
        );
        good.caps.lock().unwrap().get_mut(old).unwrap().checkout_commit = false;
        good.caps.lock().unwrap().get_mut(old).unwrap().verify_checkout = false;
        let host = reads(&w.ctx, &good);
        assert_eq!(host.prepare(&cancel).await.unwrap(), *old);
    }

    #[tokio::test]
    async fn master_reads_skip_quarantined_and_excluded_workers_and_report_no_healthy_worker() {
        let (w, ids, main, tree) = world(&["one", "two"]).await;
        let (one, two) = (&ids[0], &ids[1]);
        let link = Arc::new(ReadLink {
            online: vec![one.clone(), two.clone()],
            caps: Mutex::new(HashMap::new()),
            answers: Mutex::new(HashMap::new()),
            execs: Mutex::new(Vec::new()),
        });
        let host = reads(&w.ctx, &link);
        let cancel = CancellationToken::new();
        // Quarantine w-02 with two hard faults; the only healthy worker left is w-01.
        w.ctx.hub.record_worker_fault(two, "git_unreadable", true, "test", "broken reflog").await;
        w.ctx.hub.record_worker_fault(two, "checkout_corrupt", true, "test", "broken checkout").await;
        assert!(w.ctx.hub.worker_quarantined(two).await);
        w.ctx.hub.record_worker_fault(one, "git_unreadable", true, "test", "broken reflog").await;
        w.ctx.hub.record_worker_fault(one, "checkout_corrupt", true, "test", "broken checkout").await;
        assert!(w.ctx.hub.worker_quarantined(one).await);
        let err = host.prepare(&cancel).await.unwrap_err();
        assert!(err.contains("no healthy worker"), "{err}");
        assert!(link.execs.lock().unwrap().is_empty(), "no checkout is attempted on quarantined workers");
        // Keep the repo variables used so the signature stays explicit.
        assert_eq!((main.len(), tree.len()), (40, 40));
    }
}
