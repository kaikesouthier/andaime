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
//! still work. The same holds from the moment a running run is done: its own stop fires. What its
//! tasks left on the workers is still cleared away ([`super::tidy`]).

mod begin;
mod loops;
mod reads;
#[cfg(test)]
mod testkit;
mod wind_down;

use super::gate::GateControl;
use super::host::{HubLink, WorkerLink};
use super::model_hub::ModelHub;
use super::models::{ModelsError, ProviderModels};
use super::names::Names;
use super::search::WebSearchTool;
use super::supervisor::{Supervisor, SupervisorError};
use super::tie::Tie;
use super::tools::agent_tools;
use super::{Cluster, Models, RunCtx, RunSettings};
use crate::config::{Config, ConfigError, Env, MODEL_ROLES, role_key};
use crate::git::Repos;
use crate::hub::Hub;
use crate::sandbox::{NetProfile, OWN_SITES};
use andaime_store::{RunRow, Store, StoreError};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use wind_down::wind_down;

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
    let config = parts.config;
    let (wired, run) = wire(parts).await?;
    if run.is_done() {
        return Ok(wired.stay_done(&run, shutdown));
    }
    if let Err(e) = wired.begin(config.desk.enabled).await {
        wired.give_up().await;
        return Err(e.into());
    }
    let loops = wired.start_loops(config);
    Ok(wired.run_until(shutdown, loops))
}

/// A run whose parts know each other, before anything of it is at work.
struct Wired {
    ctx: RunCtx,
    models: Arc<ProviderModels>,
    link: Arc<dyn WorkerLink>,
    supervisor: Supervisor,
    gate_control: Arc<GateControl>,
    /// The run's own stop: it fires after the sessions wound down, not with the controller's.
    stop: CancellationToken,
}

/// The project's current run and its parts, by the settings.
async fn wire(parts: Parts<'_>) -> Result<(Wired, RunRow), RunError> {
    let Parts { config, env, store, hub, repos, models } = parts;
    let settings = Arc::new(config.run_settings(&config.base_dir)?);
    warn_of_open_networks(&settings);
    allow_own_sites(&hub, &settings);
    let models = Arc::new(models.join(&config.roles, config.project.share(), &Tie::to(&config.project.ai_only))?);
    warn_of_roles_without_model(&models);
    let names = Names::new(store.agent_prefix(&settings.project).await?);
    let run = store.current_run(&settings.project).await?;
    let (events, _) = broadcast::channel(EVENTS);
    let stop = CancellationToken::new();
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
    Ok((Wired { ctx, models, link, supervisor, gate_control: Arc::new(GateControl::new()), stop }, run))
}

fn warn_of_open_networks(settings: &RunSettings) {
    let Some(plan) = &settings.sandbox else { return };
    let direct = |c: &&Cluster| plan.profiles.get(&c.network_profile) == Some(&NetProfile::Direct);
    for c in settings.clusters.iter().filter(|c| c.agents > 0).filter(direct) {
        tracing::warn!(cluster = %c.id, "its agents' sandboxes have the direct network: unfiltered, they reach anything");
    }
}

/// Tells who reads the web for the project, under its limit, which sites it may open.
fn allow_own_sites(hub: &Hub, settings: &RunSettings) {
    if let Some(reader) = hub.services().and_then(|s| s.reading().of(&settings.project)) {
        let own = settings.sandbox.as_ref().and_then(|plan| plan.profiles.get(OWN_SITES));
        let sites = if let Some(NetProfile::Read { hosts }) = own { hosts.as_slice() } else { &[] };
        reader.allow(&settings.project, sites);
    }
}

fn warn_of_roles_without_model(models: &ProviderModels) {
    for role in MODEL_ROLES {
        if let Err(e) = models.routes(role) {
            tracing::warn!(role = role_key(role), error = %e, "a role has no model now; its sessions wait");
        }
    }
}

impl Wired {
    /// Stops what [`begin`](Self::begin) had resumed before it failed: the run never was.
    async fn give_up(self) {
        self.stop.cancel();
        self.supervisor.stop_all().await;
        self.models.close();
        self.ctx.hub.detach_supervisor(self.ctx.run_id);
    }

    /// A done run, after a restart: nothing starts (see the module's docs); its stop has fired.
    fn stay_done(self, run: &RunRow, shutdown: CancellationToken) -> Run {
        tracing::info!(
            run = run.id,
            project = %self.ctx.settings.project,
            commit = run.done_commit.as_deref().map_or("none", super::done::short),
            summary = run.done_summary.as_deref().unwrap_or_default(),
            "the run is done: nothing starts until the owner starts another"
        );
        self.stop.cancel();
        let loops = TaskTracker::new();
        loops.close();
        self.run_until(shutdown, loops)
    }

    /// The run, with its `loops` at work. It winds down when `shutdown` fires.
    fn run_until(self, shutdown: CancellationToken, loops: TaskTracker) -> Run {
        let Self { ctx, models, supervisor, gate_control, stop, .. } = self;
        let sessions = supervisor.clone();
        let task = tokio::spawn(wind_down(ctx.clone(), shutdown, stop, sessions, loops, Arc::clone(&models)));
        Run { ctx, models, supervisor, gate_control, task }
    }
}
