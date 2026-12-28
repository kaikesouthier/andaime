//! A run: the agents, the dispatcher, the merge gate and the oversight that work one project
//! until its done-test passes on main. The design is in `docs/ARCHITECTURE.md`, "Agents, tasks
//! and the merge gate".
//!
//! This file holds only what the parts share. Each part lives in its own file and depends on
//! the others through these types:
//!
//! - `models`, `budget`: the providers, their limiters, scheduler pools and circuit breakers,
//!   the paid provider's dollar budget. They implement [`Models`]. `usage` adds up the day's
//!   tokens per role, for `andaime status` and the Providers page.
//! - `journal`, `host`, `supervisor`, `dispatch`: agents on tasks. The journal stores a
//!   session, the host runs its tool calls (worker tools through the hub, [`ControllerTool`]s
//!   in the controller), the supervisor runs sessions, the dispatcher hands out tasks.
//! - `gate`: the merge gate. `first`: what goes before all other work in every line.
//! - `plan`, `overseer`, `watch`: the plan master, the overseer, and the rules in code with
//!   the watchdogs.
//! - `desk`: the owner's desk, what needs the owner in short cards, and its rules in code.
//! - `api`: the panel's endpoints and live messages for agents, tasks and the gate.
//! - `done`: the rules that end a run, and what stops once it is done.
//! - `window`: the panel's floating windows, an agent's transcript and a worker's agents;
//!   `live`: each agent's turn in flight as it streams, which the transcript shows.

pub mod api;
pub mod budget;
pub mod control;
pub mod desk;
pub mod dispatch;
pub mod done;
pub mod feed;
pub(crate) mod first;
pub mod flow;
pub mod gate;
pub mod helpers;
pub mod host;
pub mod journal;
pub mod known;
pub mod lease;
pub mod lease_tools;
pub mod live;
pub mod live_rpc;
pub mod meter;
pub mod model_hub;
pub mod models;
pub mod names;
mod origin;
pub mod overseer;
pub mod pace;
pub mod pages;
pub mod plan;
pub mod pool;
mod preflight;
pub mod prove;
pub mod reads;
pub mod repo;
pub mod results;
pub mod scale;
pub mod search;
pub mod seats;
mod shape;
pub mod shots;
pub(crate) mod shown;
pub(crate) mod skills;
pub mod start;
pub mod supervisor;
#[cfg(test)]
pub(crate) mod testkit;
pub mod tidy;
pub mod tie;

pub mod tools;
mod unpaid;
pub mod usage;
pub mod verdict;
pub mod watch;
pub mod window;

use crate::git::Repos;
use crate::hub::Hub;
use crate::sandbox::{NoSandbox, SandboxPlan};
use andaime_agent::{LadderConfig, Role, Routes, SchedulerSnapshot};
use andaime_core::{ToolSpec, Usage, UsageRole};
use andaime_proto::Sandbox;
use andaime_provider::{LimitTelemetry, LimiterSnapshot};
pub use andaime_store::HelperLimits;
use andaime_store::{AgentRow, LeasePolicy, Store, StoreError};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Which model a session needs, by what it is for. `[roles]` in the configuration says which
/// provider and model serves each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Overseer,
    /// The owner's desk: the overseer's models unless `[roles] desk` names its own.
    Desk,
    /// The plan master and the audit lens (the fallback for `planner` and `audit` when unset).
    Master,
    /// Planning sessions: the master's routes unless `[roles] planner` names its own.
    Planner,
    /// The gate audit lens: the master's routes unless `[roles] audit` names its own.
    Audit,
    Watchdog,
    /// Builders and researchers.
    Worker,
}

/// Why a role has no model now.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unavailable {
    /// The paid provider's daily cap is reached; the role waits for the next day (UTC).
    #[error("the {provider} budget for today is used up")]
    OverBudget { provider: String },
    #[error("no model is configured for {0:?}")]
    NotConfigured(ModelRole),
}

/// Where the paid provider's day stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendState {
    Normal,
    /// Past the daily target: the panel warns.
    Warn,
    /// At the daily cap: the route is skipped while another pool route is usable; with no route
    /// left masters fall back to the bulk provider, watchdogs to rules in code, the overseer
    /// waits for the next day.
    Capped,
}

/// The model a role is configured to run on, and whether its provider's budget limits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleModel {
    pub provider: String,
    pub model: String,
    /// The state of the role's own provider account; `Normal` when it has no budget.
    pub state: SpendState,
    /// Whether a `[budget]` covers the role's provider account.
    pub budgeted: bool,
    /// Whether at least one configured pool route is still usable (its provider is not capped
    /// and the route resolves). A capped primary with a usable pool route keeps the role going.
    pub pool_available: bool,
}

/// One paid account's day, for the panel and `andaime status`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Spend {
    /// The budget's name: the provider `[budget.<provider>]` names. It covers every provider of
    /// that provider's account.
    pub provider: String,
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    pub dollars: f64,
    pub target: f64,
    pub cap: f64,
    /// The account balance at the last check, in dollars, if the provider reports one. The
    /// account is shared with other users: this is never Andaime's spend.
    pub balance: Option<f64>,
    /// Always true: the balance is the shared account's (see `balance`).
    pub balance_shared: bool,
    /// Below this balance Andaime warns, in dollars; `None` when the alarm is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_floor: Option<f64>,
    pub state: SpendState,
}

impl Spend {
    /// Whether the last balance read is below the floor.
    #[must_use]
    pub fn balance_below_floor(&self) -> bool {
        matches!((self.balance, self.balance_floor), (Some(b), Some(f)) if b < f)
    }
}

/// Agents that can usefully share scheduler streams: an agent holds a stream only while a model
/// answers, never while its tool call runs, so ~2 agents per stream keeps streams busy.
pub const POOL_AGENTS_PER_STREAM: u32 = 2;

/// Worker-role model capacity now, for the dynamic pool scaler and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capacity {
    /// `routes(role)` is `Ok`: the role has a usable model now.
    pub available: bool,
    /// Where the role's own provider account's day stands (`Normal` without a budget).
    pub spend: SpendState,
    pub budgeted: bool,
    /// Streams across the distinct scheduler pools of the main and pool routes.
    pub streams: u32,
    pub in_use: u32,
    /// Turns waiting for a stream across those pools (all priorities).
    pub waiting: u32,
    /// Longest current wait across those pools, in milliseconds.
    pub longest_wait_ms: u64,
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            available: false,
            spend: SpendState::Normal,
            budgeted: false,
            streams: 0,
            in_use: 0,
            waiting: 0,
            longest_wait_ms: 0,
        }
    }
}

impl Capacity {
    #[must_use]
    pub fn agent_ceiling(&self) -> u32 {
        self.streams.saturating_mul(POOL_AGENTS_PER_STREAM)
    }
    /// Whether adding workers would mainly lengthen the queue now.
    #[must_use]
    pub fn congested(&self, max_queue_wait: Duration) -> bool {
        let wait_ms = u64::try_from(max_queue_wait.as_millis()).unwrap_or(u64::MAX);
        self.streams == 0 || self.waiting >= self.streams || (wait_ms > 0 && self.longest_wait_ms >= wait_ms)
    }
}

/// The models a run uses, after the budget.
pub trait Models: Send + Sync {
    /// The routes for `role` now. Capped paid routes are skipped; when the primary is capped and
    /// a pool route remains usable (another provider, or another key with its own budget), the first
    /// uncapped pool route becomes main and the role keeps working. When no route is left:
    /// masters get the bulk provider at the lowest priority (behind its workers), watchdogs and
    /// the overseer get [`Unavailable::OverBudget`]. Routes given under the cap refuse each
    /// request once the cap is reached (`ProviderError::Unavailable`): a master moves to its
    /// fallback, the worker model, and other sessions end.
    ///
    /// # Errors
    /// The role has no model now.
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable>;
    /// Counts what a request for `role` used against the day's budget and in the usage tables.
    fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage);
    /// Every paid provider's day.
    fn spend(&self) -> Vec<Spend>;
    /// The provider and model `role` is configured on, whether that provider is budgeted and
    /// where its day stands, and whether a pool route is still usable; `None` when the role has
    /// no model. A role on an unbudgeted provider is not limited by another provider's cap, and
    /// a capped role with a usable pool route keeps running on the pool.
    fn role_model(&self, role: ModelRole) -> Option<RoleModel> {
        let _ = role;
        None
    }
    /// Every provider scheduler pool now: streams in use and total, and who waits for one. Empty
    /// when the models have no scheduler pools (such as a simple test double).
    fn schedulers(&self) -> Vec<SchedulerSnapshot> {
        Vec::new()
    }
    /// The account limiters' snapshots now, for the shared provider-pressure builder. Empty when
    /// the models have no limiters (such as a simple test double).
    fn limiter_snapshots(&self) -> Vec<LimiterSnapshot> {
        Vec::new()
    }
    /// Adaptive-concurrency and rate-limit telemetry per account now. Empty when the models have
    /// no limiters.
    fn limit_telemetry(&self) -> Vec<LimitTelemetry> {
        Vec::new()
    }
    /// Whether the masters run on the worker model now because every control route is capped:
    /// their turns (and the overseer's) then queue behind the workers'. By default, whether any
    /// paid provider is capped.
    fn masters_moved(&self) -> bool {
        self.spend().iter().any(|s| s.state == SpendState::Capped)
    }
    /// The role's model capacity now. The default derives it from `routes(role)` (all usable
    /// routes: `main` plus `pool`; `fallback`/`rescue` are emergency routes and do not raise the
    /// ceiling) and `role_model(role)`; test doubles may override it.
    fn capacity(&self, role: ModelRole) -> Capacity {
        let model = self.role_model(role);
        let spend = model.as_ref().map_or(SpendState::Normal, |m| m.state);
        let budgeted = model.as_ref().is_some_and(|m| m.budgeted);
        let Ok(routes) = self.routes(role) else {
            return Capacity { available: false, spend, budgeted, ..Capacity::default() };
        };
        let mut pools: Vec<&andaime_agent::Scheduler> = vec![routes.main.scheduler.as_ref()];
        for route in &routes.pool {
            if !pools.iter().any(|p| std::ptr::eq(*p, route.scheduler.as_ref())) {
                pools.push(route.scheduler.as_ref());
            }
        }
        let mut cap = Capacity { available: true, spend, budgeted, ..Capacity::default() };
        for pool in pools {
            let snap = pool.snapshot();
            cap.streams = cap.streams.saturating_add(snap.total);
            cap.in_use = cap.in_use.saturating_add(snap.in_use);
            cap.waiting = cap.waiting.saturating_add(u32::try_from(snap.waiting.len()).unwrap_or(u32::MAX));
            for w in &snap.waiting {
                cap.longest_wait_ms = cap.longest_wait_ms.max(w.waited_ms);
            }
        }
        cap
    }
}

/// One check of the merge gate: a shell command run on the merged tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub command: String,
    pub timeout_secs: u32,
    /// Run this check at `finish` on a clean checkout of the pushed head, before the gate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pre_gate: bool,
    /// `finish` leaves the check out when the change touches nothing but these files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// `Some(Off)` opts this check out of the gate cache; `None` inherits `[project.gate] cache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheMode>,
}

impl Check {
    /// Whether agents should leave this check to the gate: it may take longer than a few minutes.
    #[must_use]
    pub fn long(&self) -> bool {
        const FEW_MINUTES: u32 = 300;
        !self.pre_gate && self.timeout_secs > FEW_MINUTES
    }
}

/// Whether passing gate checks are remembered and reused on an exact tree/base/environment match.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    #[default]
    Off,
    Run,
}

/// The `[project.gate]` knobs: finish-time preflight and the verified check cache. All off by
/// default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSettings {
    pub pre_gate: bool,
    pub pre_gate_done_test: bool,
    pub pre_gate_timeout_secs: u32,
    /// The checks that only `finish` runs: the gate covers what they look at with others.
    pub at_finish: Vec<Check>,
    pub cache: CacheMode,
    pub toolchain_probe: Option<String>,
    /// The files and folders that the owner keeps to themself: no change of them is merged.
    pub owned: Vec<String>,
    /// Agents only read, and write nothing but answers in these folders ([`reads`]).
    pub fills_in: Vec<String>,
}

impl Default for GateSettings {
    fn default() -> Self {
        Self {
            pre_gate: false,
            pre_gate_done_test: false,
            pre_gate_timeout_secs: 300,
            at_finish: Vec::new(),
            cache: CacheMode::Off,
            toolchain_probe: None,
            owned: Vec::new(),
            fills_in: Vec::new(),
        }
    }
}

/// The flow-control knobs: gate admission, feeder fill requests and paused-task recovery.
/// Defaults are the constants in [`flow`](super::flow).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowSettings {
    pub gate_wip_limit: u32,
    pub gate_queue_limit: u32,
    pub repair_headroom: u32,
    pub cluster_wip_per_agent: u32,
    pub plan_fill_max_tasks: usize,
    pub plan_fill_non_improve: usize,
    pub plan_fill_cooldown_ms: i64,
    pub plan_fill_max_cooldown_ms: i64,
    pub plan_fill_requests_per_hour: u32,
    pub plan_queue_max: usize,
    pub plan_max_planners: usize,
    pub plan_max_turns: u32,
    pub plan_fill_expires_ms: i64,
    pub gate_stall_ms: i64,
    pub target_gate_wait_ms: i64,
    pub max_reissues_per_lineage: u32,
    pub paused_repair_after_ms: i64,
    /// The most documents of the first wave ([`prove::wave`]); 0: the project begins without one.
    pub wave_tasks: u32,
}

impl Default for FlowSettings {
    fn default() -> Self {
        let f = crate::run::flow::FlowLimits::default();
        Self {
            gate_wip_limit: f.gate_wip_limit,
            gate_queue_limit: f.gate_queue_limit,
            repair_headroom: f.repair_headroom,
            cluster_wip_per_agent: f.cluster_wip_per_agent,
            plan_fill_max_tasks: f.plan_fill_max_tasks,
            plan_fill_non_improve: f.plan_fill_non_improve,
            plan_fill_cooldown_ms: f.plan_fill_cooldown_ms,
            plan_fill_max_cooldown_ms: f.plan_fill_max_cooldown_ms,
            plan_fill_requests_per_hour: f.plan_fill_requests_per_hour,
            plan_queue_max: f.plan_queue_max,
            plan_max_planners: f.plan_max_planners,
            plan_max_turns: f.plan_max_turns,
            plan_fill_expires_ms: f.plan_fill_expires_ms,
            gate_stall_ms: f.gate_stall_ms,
            target_gate_wait_ms: f.target_gate_wait_ms,
            max_reissues_per_lineage: f.max_reissues_per_lineage,
            paused_repair_after_ms: f.paused_repair_after_ms,
            wave_tasks: 0,
        }
    }
}

/// Agents of one role, one playbook and one network profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cluster {
    pub id: String,
    /// [`Role::Builder`], [`Role::Researcher`] or [`Role::Auditor`].
    pub role: Role,
    pub agents: u32,
    pub playbook: andaime_agent::Playbook,
    pub network_profile: String,
}

impl Cluster {
    /// Whether its agents build nothing: they read, look things up and write.
    #[must_use]
    pub fn is_light(&self) -> bool {
        self.role == Role::Researcher
    }
}

/// What a run needs from the configuration, validated.
#[derive(Clone, Debug)]
pub struct RunSettings {
    /// The project: also its repository's name.
    pub project: String,
    /// What the plan master turns into tasks.
    pub goal: String,
    /// What every change must meet. A task is given the sections for its files.
    pub standards: Option<andaime_agent::Playbook>,
    /// Which files show on a page someone has to look at.
    pub pages: pages::Pages,
    /// The command that says the project is done, run on main.
    pub done_test: Option<String>,
    pub checks: Vec<Check>,
    pub clusters: Vec<Cluster>,
    /// Workers no agent runs on (the controller's own machine).
    pub exclude_workers: Vec<String>,
    /// Send-backs before the overseer decides.
    pub max_send_backs: u32,
    /// The run-level lease model: legacy (every task serial, the default) or optimistic.
    pub lease_policy: LeasePolicy,
    /// Merge-conflict send-backs before a task is held; 0 means `max_send_backs`.
    pub max_conflict_send_backs: u32,
    /// How many merge gate attempts may run at once (1..=8; 1 is serial).
    pub gate_parallelism: u32,
    /// How many ready gate attempts may land together after one run of the checks (1..=8). With 1
    /// every landing makes the other attempts start over (see `gate::scheduler`).
    pub gate_batch_size: u32,
    /// How many gate attempts one worker may check at once (`project.gate_per_worker`).
    pub gate_per_worker: u32,
    /// The merge gate's preflight and cache knobs, off by default (`[project.gate]`).
    pub gate: GateSettings,
    /// Flow-control knobs (`[project]`): admission, feeder filling and paused-task recovery.
    pub flow: FlowSettings,
    /// The overseer reviews this often, when something changed.
    pub review_every: Duration,
    /// Good turns before a session gives up.
    pub max_turns: u32,
    /// Compact past this share of the context window, in percent.
    pub compact_at_pct: u8,
    pub ladder: LadderConfig,
    /// Agents' sandboxes, when `[sandbox]` is on: every call of a cluster's agent on a worker
    /// then runs in its sandbox, and never without it.
    pub sandbox: Option<SandboxPlan>,
    /// Dynamic pool limits; off by default (`pool.autoscale`).
    pub pool: scale::PoolSettings,
    /// Helper task switch and caps; off by default (`project.helper_tasks`).
    pub helpers: HelperLimits,
}

impl RunSettings {
    /// Whether `done_test` is one of the gate's own long checks: the gate runs it, and nobody waits
    /// for it before.
    #[must_use]
    pub fn left_to_the_gate(&self, done_test: &str) -> bool {
        self.checks.iter().any(|check| check.long() && check.command.trim() == done_test.trim())
    }

    /// The sandbox every worker call of `agent`, of cluster `cluster`, carries: `None` when
    /// sandboxes are off.
    ///
    /// # Errors
    /// Sandboxes are on and the agent can have none (its cluster or its profile is not
    /// configured): it must then run nothing.
    pub fn agent_sandbox(&self, agent: &str, cluster: &str) -> Result<Option<Sandbox>, NoSandbox> {
        let Some(plan) = &self.sandbox else { return Ok(None) };
        let cluster =
            self.clusters.iter().find(|c| c.id == cluster).ok_or_else(|| NoSandbox::NoCluster(cluster.to_owned()))?;
        plan.sandbox(agent, &cluster.network_profile).map(Some)
    }
}

/// Snapshot of the tasks live sessions still work on (the supervisor's live map), and the way to tell
/// the one that works on a task something about it.
#[derive(Clone)]
pub struct LiveSessions(Arc<dyn Fn() -> std::collections::HashSet<String> + Send + Sync>, Arc<Tell>);

/// Tells the session on a task what the gate found.
type Tell = dyn Fn(&str, &str) + Send + Sync;

impl LiveSessions {
    /// Wraps a non-blocking provider such as `move || supervisor.working_on()`.
    #[must_use]
    pub fn new(f: impl Fn() -> std::collections::HashSet<String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(f), Arc::new(|_, _| ()))
    }

    /// The same, where `tell` hands a session what the gate found on its task.
    #[must_use]
    pub fn with_tell(self, tell: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        Self(self.0, Arc::new(tell))
    }

    /// Tells the session that works on `task`, if there is one, what the gate `found`.
    pub fn tell(&self, task: &str, found: &str) {
        (self.1)(task, found);
    }

    /// No live session works on anything (tests, or a run without a supervisor).
    #[must_use]
    pub fn none() -> Self {
        Self::new(std::collections::HashSet::new)
    }

    /// The tasks live sessions still work on now.
    #[must_use]
    pub fn working_on(&self) -> std::collections::HashSet<String> {
        (self.0)()
    }
}

impl Default for LiveSessions {
    fn default() -> Self {
        Self::none()
    }
}

/// What changed in a run, for the parts that wait on each other and for the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEvent {
    /// A task changed state or data.
    Task { id: String },
    /// An agent changed state or activity.
    Agent { id: String },
    /// The gate queue changed.
    Gate,
    /// Tasks were added, split or re-planned.
    Plan,
    /// An agent needs the overseer: parked, too many send-backs, flagged by the watchdogs.
    Escalation { agent: String, reason: String },
    /// The run was paused or resumed, or its phase moved.
    Run,
    /// A question for the owner is on the desk.
    Desk,
}

/// Everything a part of the run needs. Cheap to clone.
#[derive(Clone)]
pub struct RunCtx {
    /// The store in the hands of this run ([`Store::for_run`]): what a part of the run records
    /// through it is the run's news, and the news it reads there is the run's or everyone's.
    pub store: Store,
    pub hub: Arc<Hub>,
    pub repos: Arc<Repos>,
    pub models: Arc<dyn Models>,
    pub settings: Arc<RunSettings>,
    pub run_id: i64,
    /// What the run's agents are called.
    pub names: names::Names,
    pub events: broadcast::Sender<RunEvent>,
    pub shutdown: CancellationToken,
    /// Each agent's turn in flight, for watching it think.
    pub live: Arc<live::LiveTurns>,
    /// What was found out about the last commits of main.
    pub known: Arc<known::Known>,
}

impl RunCtx {
    /// The run's agent that a caller means by `id`, which may leave the project's prefix out.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn agent_called(&self, id: &str) -> Result<Option<AgentRow>, StoreError> {
        let full = self.names.called(id);
        for name in [id, full.as_str()] {
            if let Some(agent) = self.store.agent(name).await?.filter(|a| a.run_id == self.run_id) {
                return Ok(Some(agent));
            }
        }
        Ok(None)
    }

    /// Tells the other parts; no listener is fine.
    pub fn emit(&self, event: RunEvent) {
        let _ = self.events.send(event);
    }
}

/// Whether the run is paused by the owner (`runs.paused`), the source of truth for every part
/// of the run: a paused run starts no work and calls no model.
pub(crate) async fn run_paused(ctx: &RunCtx) -> bool {
    match ctx.store.run_by_id(ctx.run_id).await {
        Ok(run) => run.is_some_and(|r| r.paused),
        Err(e) => {
            tracing::warn!(error = %e, "could not read whether the run is paused");
            false
        }
    }
}

/// Waits while the run is paused, waking on `RunEvent::Run`. `events` must be a receiver that
/// was subscribed before the pause was read, so a resume event is never missed. Returns false
/// when the run shuts down (or the events end) while waiting.
pub(crate) async fn wait_while_paused(ctx: &RunCtx, events: &mut broadcast::Receiver<RunEvent>) -> bool {
    loop {
        if ctx.shutdown.is_cancelled() {
            return false;
        }
        if !run_paused(ctx).await {
            return true;
        }
        tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return false,
            ev = events.recv() => match ev {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return false,
            },
        }
    }
}

/// Waits while the run is paused, stopping when `cancel` fires or the run shuts down. Returns
/// whether it may go on.
pub(crate) async fn wait_while_paused_cancel(ctx: &RunCtx, cancel: &CancellationToken) -> bool {
    let mut events = ctx.events.subscribe();
    loop {
        if cancel.is_cancelled() || ctx.shutdown.is_cancelled() {
            return false;
        }
        if !run_paused(ctx).await {
            return true;
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            () = ctx.shutdown.cancelled() => return false,
            ev = events.recv() => match ev {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return false,
            },
        }
    }
}

/// Holds a session at its turn boundaries while the owner has paused the run; it carries on
/// from the same journal and state when the run resumes. A turn that still waits for a stream is
/// held too, so a paused run takes nothing more from the accounts other projects use.
pub(crate) struct PauseGate {
    ctx: RunCtx,
}

impl PauseGate {
    pub(crate) fn new(ctx: RunCtx) -> Self {
        Self { ctx }
    }
}

#[async_trait]
impl andaime_agent::Gate for PauseGate {
    async fn is_closed(&self) -> bool {
        run_paused(&self.ctx).await
    }

    async fn wait(&self, stop: &CancellationToken, abort: &CancellationToken) -> bool {
        let mut events = self.ctx.events.subscribe();
        loop {
            if stop.is_cancelled() || abort.is_cancelled() || self.ctx.shutdown.is_cancelled() {
                return false;
            }
            if !run_paused(&self.ctx).await {
                return true;
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => return false,
                () = abort.cancelled() => return false,
                () = self.ctx.shutdown.cancelled() => return false,
                ev = events.recv() => match ev {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return false,
                },
            }
        }
    }
}

/// Who calls a controller tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub agent: String,
    pub session: u32,
    pub role: Role,
    pub task: Option<String>,
}

/// A tool that runs in the controller, such as `finish`, `note`, `add_tasks` or `verdict`.
#[async_trait]
pub trait ControllerTool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Whether it only reads, so several calls of one answer may run at once.
    fn read_only(&self) -> bool {
        false
    }
    /// Runs one call. `exec_id` is stable across restarts: a repeat must not act twice.
    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> andaime_agent::HostResult;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capacity(streams: u32) -> Capacity {
        Capacity {
            available: true,
            spend: SpendState::Normal,
            budgeted: false,
            streams,
            in_use: 0,
            waiting: 0,
            longest_wait_ms: 0,
        }
    }

    #[test]
    fn capacity_ceiling_and_congestion_guard_streams() {
        let cap = capacity(4);
        assert_eq!(cap.agent_ceiling(), 8, "2 agents per stream");
        assert_eq!(capacity(u32::MAX).agent_ceiling(), u32::MAX, "the ceiling saturates");
        assert!(!cap.congested(Duration::from_millis(60_000)));

        let no_streams = capacity(0);
        assert!(no_streams.congested(Duration::from_millis(60_000)));
        assert!(no_streams.congested(Duration::from_millis(0)), "no streams is always congested");

        let queue = Capacity { waiting: 4, ..capacity(4) };
        assert!(queue.congested(Duration::from_millis(60_000)));
        assert!(!Capacity { waiting: 3, ..capacity(4) }.congested(Duration::from_millis(60_000)));

        let slow = Capacity { longest_wait_ms: 60_000, ..capacity(4) };
        assert!(slow.congested(Duration::from_millis(60_000)), "at the threshold");
        assert!(!slow.congested(Duration::from_millis(60_001)), "just below the threshold");
        assert!(!slow.congested(Duration::from_millis(0)), "0 disables the wait-time rule");
        assert!(queue.congested(Duration::from_millis(0)), "0 keeps the queue-depth rule");
    }
}
