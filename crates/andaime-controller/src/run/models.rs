//! [`ProviderModels`]: the run's [`Models`], its `[roles]` over the controller's [`ModelHub`].
//!
//! The hub has one client per provider behind its account's limiter ([`LimitedProvider`]), one
//! circuit breaker per provider and model, and one scheduler pool of `streams` streams per
//! account. A role's routes point at those, so every agent of a provider shares them, whichever
//! project it works for.
//!
//! The client of a provider on a budgeted account is also wrapped in [`BudgetedProvider`], so the
//! cap holds for every request, not only when a session starts: once the account's day is at its
//! cap, each request is refused before it is sent with [`ProviderError::Unavailable`], which the
//! agent's ladder treats as "this model is unavailable". A master moves to its fallback (for a
//! master on a budgeted account without one, the worker's model), a watchdog's vote is lost to the
//! rules in code, and the overseer's review ends. New sessions past the cap get the same from
//! [`Models::routes`]: masters get the worker model, the watchdogs and the overseer get
//! [`Unavailable::OverBudget`] until the next UTC day. The module `budget` says how far
//! concurrent requests can pass the cap.

pub(in crate::run) mod accounts;
mod budgeted;
mod key;
mod pool;
#[cfg(test)]
mod testkit;

pub use accounts::Account;
pub use budgeted::BudgetedProvider;
pub(super) use pool::PooledProvider;

use super::budget::Budget;
use super::model_hub::{ControlReserve, ModelHub};
use super::tie::Tie;
use super::{ModelRole, Models, RoleModel, Spend, SpendState, Unavailable};
use crate::config::{Config, Env, ModelRef, RolesSection};
use crate::overview::in_line;
use andaime_agent::{BreakerConfig, BreakerSnapshot, ModelRoute, Routes, Scheduler, SchedulerSnapshot};
use andaime_core::{ChatRequest, Usage, UsageRole};
use andaime_provider::{
    EventStream, LimitTelemetry, Limiter, LimiterSnapshot, LimitsError, Provider, ProviderError, ProviderLoad, Share,
    SlotSource, on_share, with_share,
};
use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Attempts per request in the provider limiter, the first included: 429s and failures before
/// any output are retried there, the rest is the recovery ladder's.
pub const MAX_ATTEMPTS: u32 = 4;

/// A waiting turn gains a scheduler priority level this often.
pub const PRIORITY_AGE: Duration = Duration::from_secs(60);

/// The settings of every provider's circuit breaker.
#[must_use]
pub fn breaker_config() -> BreakerConfig {
    BreakerConfig::default()
}

/// Why the models could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ModelsError {
    #[error("provider {provider}: {source}")]
    Provider { provider: String, source: ProviderError },
    #[error(
        "provider {provider}: its built keys must agree on reasoning pass-back, but `{first}` and `{key}` disagree \
         (DeepSeek's own API sends reasoning back automatically; other endpoints do not). Use endpoints that \
         agree, or set send_reasoning = true to send reasoning back to every key"
    )]
    MixedReasoning { provider: String, first: String, key: String },
    #[error("the limits of provider account `{account}`: {source}")]
    Limits { account: String, source: LimitsError },
}

/// One key's health now, as the panel sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    /// The key takes traffic normally.
    #[default]
    Ready,
    /// The key answered 402 (no money) and is left alone between capped probes.
    Unpaid,
    /// The key answered 401/403: refused until the controller restarts or its account is checked.
    Refused,
    /// The key is cooling down after a long quota 429 or a model-scoped limit.
    Cooling,
}

/// One key of an explicit key pool, as the panel sees it: health and limiter, never a secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyStatus {
    pub provider: String,
    pub id: String,
    pub billing_account: String,
    /// Requests currently assigned to this key and not yet finished.
    pub in_use: u32,
    /// Kept for older panels: the key cannot serve now (not `Ready`).
    pub quarantined: bool,
    /// Ready, unpaid, refused or cooling.
    #[serde(default)]
    pub state: KeyState,
    /// The scrubbed server message that put the key in its state, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix milliseconds when the current episode began (unpaid, refused or cooling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Unix milliseconds of the next check (unpaid or cooling), when one is scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
    /// Milliseconds until the next check (unpaid or cooling), when one is scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
    /// 402 refusals in the current unpaid episode; 0 in other states.
    #[serde(default)]
    pub attempts: u32,
    pub limiter: LimiterSnapshot,
}

/// One run's models: the accounts of the controller's [`ModelHub`], reached by the run's own roles
/// and on its project's [`Share`].
///
/// What a run asks for ends with it: [`close`](Self::close) (or a drop) takes its requests out of
/// every line and ends the answers still on their way, even those of a session that hangs. What an
/// account has learned stays with the hub.
pub struct ProviderModels {
    hub: Arc<ModelHub>,
    roles: RolesSection,
    share: Share,
    /// The hub's scheduler pools, for this project's turns.
    schedulers: BTreeMap<String, Arc<Scheduler>>,
    /// The hub's providers, for this project's requests.
    providers: BTreeMap<String, Arc<dyn Provider>>,
    /// Keeps a stream for control turns on the pools of its control roles, until it is given up.
    reserve: Mutex<Option<ControlReserve>>,
    closed: CancellationToken,
}

impl std::fmt::Debug for ProviderModels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderModels").field("share", &self.share).field("hub", &self.hub).finish_non_exhaustive()
    }
}

impl ProviderModels {
    /// The run of `config` on accounts of its own: a [`ModelHub::new`] nobody shares. For tests; a
    /// controller's runs share one hub.
    ///
    /// # Errors
    /// A legacy provider's client cannot be built (a malformed endpoint, a key a header cannot
    /// carry), or an account's limits are invalid.
    pub fn new(
        config: &Config,
        env: &Env,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Self, ModelsError> {
        Self::alone(config, &ModelHub::new(config, env, limiters, budget)?)
    }

    /// As [`new`](Self::new), over [`ModelHub::with_clients`].
    ///
    /// # Errors
    /// An account's limits are invalid.
    pub fn with_clients(
        config: &Config,
        clients: BTreeMap<String, Arc<dyn Provider>>,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Self, ModelsError> {
        Self::alone(config, &ModelHub::with_clients(config, clients, limiters, budget)?)
    }

    /// As [`new`](Self::new), over [`ModelHub::with_pool_clients`].
    ///
    /// # Errors
    /// An account's or key's limits are invalid.
    pub fn with_pool_clients(
        config: &Config,
        clients: &BTreeMap<(String, String), Arc<dyn Provider>>,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Self, ModelsError> {
        Self::alone(config, &ModelHub::with_pool_clients(config, clients, limiters, budget)?)
    }

    fn alone(config: &Config, hub: &Arc<ModelHub>) -> Result<Self, ModelsError> {
        hub.first_failure().map_or(Ok(()), Err)?;
        hub.join(&config.roles, config.project.share(), &Tie::to(&config.project.ai_only))
    }

    /// The hub as `roles` and `share` use it.
    pub(super) fn over(
        hub: &Arc<ModelHub>,
        roles: &RolesSection,
        share: Share,
        tie: &Tie,
        reserve: Option<ControlReserve>,
    ) -> Self {
        let closed = CancellationToken::new();
        let own = |inner: &Arc<dyn Provider>| -> Arc<dyn Provider> {
            let (inner, share, tie) = (Arc::clone(inner), share.clone(), tie.clone());
            Arc::new(RunProvider { inner, share, tie, closed: closed.clone() })
        };
        Self {
            schedulers: hub.pools().map(|s| (s.pool().to_owned(), s.for_share(share.clone()))).collect(),
            providers: hub.entries().map(|(id, e)| (id.to_owned(), own(&e.provider))).collect(),
            hub: Arc::clone(hub),
            roles: roles.clone(),
            share,
            reserve: Mutex::new(reserve),
            closed,
        }
    }

    /// Ends the run's use of the accounts: whatever it waits for or has under way is given back, and
    /// every later request is refused as cancelled.
    pub fn close(&self) {
        self.closed.cancel();
        self.give_up_reserve();
    }

    /// Keeps no stream for this run's control turns any more: it starts none.
    pub fn give_up_reserve(&self) {
        let reserve = self.reserve.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(reserve);
    }

    /// The accounts this run shares with the controller's others.
    #[must_use]
    pub fn hub(&self) -> &Arc<ModelHub> {
        &self.hub
    }

    fn route(&self, r: &ModelRef) -> Option<ModelRoute> {
        let e = self.hub.entry(&r.provider)?;
        Some(ModelRoute {
            provider: Arc::clone(self.providers.get(&r.provider)?),
            model: r.model.clone(),
            scheduler: Arc::clone(self.schedulers.get(&e.pool)?),
            breaker: self.hub.breaker(&r.provider, &r.model),
            accepts_images: e.accepts_images,
            context_window: e.context_window,
            max_tokens: e.max_tokens,
        })
    }

    /// A fallback or rescue route, unless its provider is missing or capped.
    fn extra_route(&self, r: Option<&ModelRef>) -> Option<ModelRoute> {
        r.filter(|r| self.budget().state(&r.provider) != SpendState::Capped).and_then(|r| self.route(r))
    }

    /// The fallback of a role on `provider` when none is configured: for a master-like role
    /// (master, planner, audit) on a budgeted account, the worker's model, which it moves to if
    /// the account reaches its cap during the session. Other roles stop at the cap instead.
    fn cap_fallback(&self, role: ModelRole, provider: &str) -> Option<ModelRoute> {
        if !matches!(role, ModelRole::Master | ModelRole::Planner | ModelRole::Audit)
            || !self.budget().is_budgeted(provider)
        {
            return None;
        }
        self.routes(ModelRole::Worker).ok().map(|r| r.main)
    }

    /// Where `provider`'s day stands; [`SpendState::Normal`] without a budget.
    #[must_use]
    pub fn spend_state(&self, provider: &str) -> SpendState {
        self.budget().state(provider)
    }

    /// Whether a master-like role (the master, planner or audit) runs on the worker model now
    /// because its provider is capped. Their turns should then queue behind the workers' (the
    /// lowest scheduler priority). A role with an uncapped pool route has not moved: the pool
    /// keeps serving it (for example a second key with its own budget, or another provider)
    /// until every pool route is capped too.
    #[must_use]
    pub fn masters_moved(&self) -> bool {
        let master = self.roles.master.as_ref();
        let planner = self.roles.get(ModelRole::Planner);
        let audit = self.roles.get(ModelRole::Audit);
        [master, planner, audit].into_iter().flatten().any(|m| {
            self.budget().state(&m.provider) == SpendState::Capped
                && m.pool.iter().all(|r| self.budget().state(&r.provider) == SpendState::Capped)
        })
    }

    /// The budgets: the controller's, whichever project spends.
    #[must_use]
    pub fn budget(&self) -> &Arc<Budget> {
        self.hub.budget()
    }

    /// The scheduler pool of a provider account, for this project's turns.
    #[must_use]
    pub fn scheduler(&self, account: &str) -> Option<&Arc<Scheduler>> {
        self.schedulers.get(account)
    }

    /// Every scheduler pool now, by account, with this project's waiting turns: for the panel's
    /// queue.
    #[must_use]
    pub fn schedulers(&self) -> Vec<SchedulerSnapshot> {
        self.schedulers.values().map(|s| s.snapshot()).collect()
    }

    /// As [`ModelHub::breakers`].
    #[must_use]
    pub fn breakers(&self) -> Vec<BreakerSnapshot> {
        self.hub.breakers()
    }

    /// As [`ModelHub::limiters`].
    #[must_use]
    pub fn limiters(&self) -> Vec<Arc<Limiter>> {
        self.hub.limiters()
    }

    /// As [`ModelHub::key_statuses`].
    #[must_use]
    pub fn key_statuses(&self) -> Vec<KeyStatus> {
        self.hub.key_statuses()
    }
}

/// A run that is gone holds nothing.
impl Drop for ProviderModels {
    fn drop(&mut self) {
        self.close();
    }
}

/// A provider as one run uses it: its requests are made on the project's share, and none outlives
/// the run.
struct RunProvider {
    inner: Arc<dyn Provider>,
    share: Share,
    /// Its roles name nothing else. This is the last door: a request that got here by mistake does not leave.
    tie: Tie,
    /// The run is over.
    closed: CancellationToken,
}

#[async_trait]
impl Provider for RunProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    /// How long a start waits depends on whose it is.
    fn load(&self) -> ProviderLoad {
        with_share(self.share.clone(), || self.inner.load())
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.inner.pace(model)
    }

    fn sends_reasoning(&self) -> bool {
        self.inner.sends_reasoning()
    }

    fn stream_capacity(&self) -> Option<u32> {
        self.inner.stream_capacity()
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.stream_with_slot(req, cancel, None).await
    }

    async fn stream_with_slot(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        if !self.tie.allows(self.id(), &req.model) {
            let why =
                format!("this project's texts go to {} only, not to {} at {}", self.tie.names(), req.model, self.id());
            tracing::error!(provider = self.id(), model = %req.model, "a request was held back: {why}");
            return Err(ProviderError::Unavailable(why));
        }
        let started = tokio::select! {
            biased;
            () = self.closed.cancelled() => return Err(ProviderError::Cancelled),
            started = on_share(self.share.clone(), self.inner.stream_with_slot(req, cancel, slots)) => started?,
        };
        Ok(end_with(started, self.closed.clone()))
    }
}

/// `events` until `closed` fires: then the stream, its permit and its slot are given back at once,
/// and the reader gets one last [`ProviderError::Cancelled`].
fn end_with(events: EventStream, closed: CancellationToken) -> EventStream {
    let mut events = Some(events);
    let mut closed = Box::pin(closed.cancelled_owned());
    futures::stream::poll_fn(move |cx| {
        let Some(open) = events.as_mut() else { return Poll::Ready(None) };
        if closed.as_mut().poll(cx).is_ready() {
            events = None;
            return Poll::Ready(Some(Err(ProviderError::Cancelled)));
        }
        let item = open.as_mut().poll_next(cx);
        if matches!(item, Poll::Ready(None)) {
            events = None;
        }
        item
    })
    .boxed()
}

impl Models for ProviderModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        let cfg = self.roles.get(role).ok_or(Unavailable::NotConfigured(role))?;
        // A capped primary is handled as before when the role has no other usable pool route:
        // masters move to the worker model, the other roles stop at the cap. With a pool, the
        // first uncapped pool route becomes the main route so a capped key is skipped without a
        // wasted attempt; if every pool route is capped too, the first is still tried (the
        // session fails over through the rest).
        let mut pool: Vec<ModelRoute> = cfg.pool.iter().filter_map(|r| self.extra_route(Some(r))).collect();
        let main_capped = self.budget().state(&cfg.provider) == SpendState::Capped;
        if main_capped {
            if !pool.is_empty() {
                let pick =
                    pool.iter().position(|r| self.budget().state(r.provider.id()) != SpendState::Capped).unwrap_or(0);
                let main = pool.remove(pick);
                return Ok(Routes {
                    main,
                    fallback: self.extra_route(cfg.fallback.as_ref()),
                    rescue: self.extra_route(cfg.rescue.as_ref()),
                    pool,
                });
            }
            let over = || Unavailable::OverBudget { provider: cfg.provider.clone() };
            return match role {
                // Validation keeps the worker off a budgeted provider when the master is on
                // one, so this does not come back here.
                ModelRole::Master | ModelRole::Planner | ModelRole::Audit => {
                    self.routes(ModelRole::Worker).map_err(|_| over())
                }
                ModelRole::Overseer | ModelRole::Desk | ModelRole::Watchdog | ModelRole::Worker => Err(over()),
            };
        }
        let main = self.route(&cfg.main()).ok_or(Unavailable::NotConfigured(role))?;
        Ok(Routes {
            main,
            fallback: self.extra_route(cfg.fallback.as_ref()).or_else(|| self.cap_fallback(role, &cfg.provider)),
            rescue: self.extra_route(cfg.rescue.as_ref()),
            pool,
        })
    }

    fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        with_share(self.share.clone(), || self.budget().record(role, provider, model, key, usage));
    }

    fn spend(&self) -> Vec<Spend> {
        self.budget().spend()
    }

    fn role_model(&self, role: ModelRole) -> Option<RoleModel> {
        let cfg = self.roles.get(role)?;
        let pool_available = cfg.pool.iter().any(|r| self.extra_route(Some(r)).is_some());
        Some(RoleModel {
            provider: cfg.provider.clone(),
            model: cfg.model.clone(),
            state: self.budget().state(&cfg.provider),
            budgeted: self.budget().is_budgeted(&cfg.provider),
            pool_available,
        })
    }

    fn masters_moved(&self) -> bool {
        ProviderModels::masters_moved(self)
    }

    fn schedulers(&self) -> Vec<SchedulerSnapshot> {
        ProviderModels::schedulers(self)
    }

    fn limiter_snapshots(&self) -> Vec<LimiterSnapshot> {
        self.hub.limiters().iter().map(|l| l.snapshot()).collect()
    }

    fn limit_telemetry(&self) -> Vec<LimitTelemetry> {
        self.hub.limiters().iter().map(|l| l.telemetry()).collect()
    }

    fn in_line(&self) -> BTreeMap<String, u64> {
        in_line(&self.schedulers(), &self.limiters())
    }

    fn accounts(&self) -> Vec<Account> {
        accounts::of(&self.key_statuses(), &self.limit_telemetry())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod routes_tests;
