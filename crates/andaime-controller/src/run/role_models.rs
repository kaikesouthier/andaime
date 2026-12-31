//! The models a run uses: which role runs on which, what they may cost, and what they can take now.

use crate::overview::in_line;
use andaime_agent::{ModelRoute, Routes, SchedulerSnapshot};
use andaime_core::{Usage, UsageRole};
use andaime_provider::{LimitTelemetry, LimiterSnapshot};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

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
    /// Counts what a request for `role` used against the day's budget and in the usage tables,
    /// under the selected `key` of `provider` when one served it (none for a legacy provider).
    fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage);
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
    /// The accounts behind the pools, with their places. Empty when the models have none.
    fn accounts(&self) -> Vec<super::models::Account> {
        Vec::new()
    }
    /// The agents that wait in line for an answer, and for how long, in milliseconds.
    fn in_line(&self) -> BTreeMap<String, u64> {
        in_line(&self.schedulers(), &[])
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
        let all: Vec<&ModelRoute> = std::iter::once(&routes.main).chain(&routes.pool).collect();
        let mut pools: Vec<(&andaime_agent::Scheduler, Vec<&ModelRoute>)> = Vec::new();
        for route in all {
            if let Some((_, group)) = pools.iter_mut().find(|(pool, _)| std::ptr::eq(*pool, route.scheduler.as_ref())) {
                group.push(route);
            } else {
                pools.push((route.scheduler.as_ref(), vec![route]));
            }
        }
        let mut cap = Capacity { available: true, spend, budgeted, ..Capacity::default() };
        for (pool, routes) in pools {
            let snap = pool.snapshot();
            let mut known: Option<u32> = None;
            let mut queued = 0u32;
            let mut start_wait = 0u64;
            for route in routes {
                if let Some(capacity) = route.provider.stream_capacity() {
                    known = Some(known.map_or(capacity, |seen| seen.max(capacity)));
                }
                let load = route.provider.load();
                queued = queued.max(load.queued);
                start_wait = start_wait.max(load.start_wait_ms);
            }
            // The provider's eligible (healthy) capacity caps the scheduler pool's nominal
            // streams: one unhealthy key of a pool lowers what a role can actually do.
            cap.streams = cap.streams.saturating_add(known.map_or(snap.total, |capacity| snap.total.min(capacity)));
            cap.in_use = cap.in_use.saturating_add(snap.in_use);
            let waiting = u32::try_from(snap.waiting.len()).unwrap_or(u32::MAX).saturating_add(queued);
            cap.waiting = cap.waiting.saturating_add(waiting);
            let mut longest = start_wait;
            for w in &snap.waiting {
                longest = longest.max(w.waited_ms);
            }
            cap.longest_wait_ms = cap.longest_wait_ms.max(longest);
        }
        cap
    }
}
