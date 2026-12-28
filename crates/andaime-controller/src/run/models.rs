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

use crate::config::{Config, Env, ModelRef, ResolvedKey, RolesSection};
use crate::run::budget::{Budget, Reservation};
use crate::run::model_hub::{ControlReserve, ModelHub};
use crate::run::tie::Tie;
use crate::run::unpaid::{Paying, Purse};
use crate::run::{ModelRole, Models, RoleModel, Spend, SpendState, Unavailable};
use andaime_agent::{BreakerConfig, BreakerSnapshot, ModelRoute, Routes, Scheduler, SchedulerSnapshot};
#[cfg(test)]
use andaime_core::StreamEvent;
use andaime_core::{ChatRequest, Usage, UsageRole};
use andaime_provider::{
    Caller, Ceiling, EventStream, Lane, LimitTelemetry, LimitedProvider, Limiter, LimiterSnapshot, LimitsError,
    MAX_RETRY_PAUSE, Provider, ProviderError, ProviderLoad, RequestTrace, Share, Slot, SlotSource, UsageSink, caller,
    on_share, retry_delay, with_share,
};
use async_trait::async_trait;
use futures::StreamExt;
use std::cmp::Ordering as CmpOrdering;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Attempts per request in the provider limiter, the first included: 429s and failures before
/// any output are retried there, the rest is the recovery ladder's.
pub const MAX_ATTEMPTS: u32 = 4;
/// Retries of a request whose answers keep coming back empty, matching [`LimitedProvider`].
const MAX_EMPTY_RETRIES: u32 = 2;
/// The longest a key is skipped after a long out-of-quota 429 (its `Retry-After`).
const MAX_KEY_COOLDOWN: Duration = Duration::from_secs(3600);
/// A session leaves its key when another one starts its request this much sooner: a shorter wait
/// is worth the prompt cache the provider keeps per key.
const KEY_WAIT_MARGIN: Duration = Duration::from_secs(2);
/// The rate limits of one key are logged at most this often.
const RATE_LIMIT_LOG_EVERY: Duration = Duration::from_secs(5);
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
    #[error("the limits of provider account `{account}`: {source}")]
    Limits { account: String, source: LimitsError },
}

/// One key of an explicit key pool, as the panel sees it: health and limiter, never a secret.
#[derive(Clone, Debug)]
pub struct KeyStatus {
    pub provider: String,
    pub id: String,
    pub billing_account: String,
    /// Requests currently assigned to this key and not yet finished.
    pub in_use: u32,
    pub quarantined: bool,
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

    fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        with_share(self.share.clone(), || self.budget().record(role, provider, model, usage));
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
}

/// A logical provider backed by a pool of credential slots (explicit `[[providers.<id>.keys]]`).
///
/// Each slot has its own single-attempt [`LimitedProvider`] (its own limiter, or a shared
/// billing-account limiter under `rate_scope = "account"`) and its own in-flight counter. A
/// session stays on its key while that is about as quick as the others (the prompt cache is per
/// key); other attempts pick the least-loaded usable key. Retryable failures fail over to another
/// key, 429s pause only the failing key's limiter, 401/403 quarantine that key, and one without
/// money (402) is left alone for a while ([`super::unpaid`]). Attempts are
/// bounded by `max_attempts`; a failure after output is handed to the caller untouched, as
/// [`LimitedProvider`] does.
pub(super) struct PooledProvider {
    id: String,
    lane: Lane,
    slots: Vec<Arc<KeySlot>>,
    max_attempts: u32,
    cursor: AtomicUsize,
    budget: Arc<Budget>,
}

struct KeySlot {
    id: String,
    billing_account: String,
    weight: u32,
    /// Single-attempt limiter wrapper: retries, failover and waits are the pool's.
    client: Arc<LimitedProvider>,
    limiter: Arc<Limiter>,
    in_flight: AtomicU32,
    quarantined: AtomicBool,
    purse: Arc<Purse>,
    /// Set after a long out-of-quota 429: the key is skipped until the wait passes, for every
    /// session sharing the pool.
    cooldown_until: Mutex<Option<tokio::time::Instant>>,
    /// When a rate limit of this key was last logged, and how many came since.
    limited_log: Mutex<(Option<tokio::time::Instant>, u32)>,
}

impl KeySlot {
    /// Counts a rate limit for the log. Returns how many went unlogged since the last logged one
    /// when this one is to be logged; `None` right after one: a burst of refusals is one fact.
    fn rate_limit_to_log(&self) -> Option<u32> {
        let now = tokio::time::Instant::now();
        let mut log = self.limited_log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if log.0.is_some_and(|at| now.saturating_duration_since(at) < RATE_LIMIT_LOG_EVERY) {
            log.1 = log.1.saturating_add(1);
            return None;
        }
        Some(std::mem::replace(&mut *log, (Some(now), 0)).1)
    }

    fn log_rate_limit(&self, provider: &str, error: &ProviderError) {
        let Some(unlogged) = self.rate_limit_to_log() else { return };
        tracing::warn!(
            provider,
            key = %self.id,
            paused_ms = self.limiter.snapshot().paused_ms,
            unlogged,
            error = %error,
            "a provider key hit its rate limit"
        );
    }

    fn cooling_for(&self) -> Option<Duration> {
        let mut until = self.cooldown_until.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = (*until)?;
        let now = tokio::time::Instant::now();
        if at > now {
            Some(at.saturating_duration_since(now))
        } else {
            *until = None;
            None
        }
    }

    fn cool_down(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        let now = tokio::time::Instant::now();
        let at = now + wait.min(MAX_KEY_COOLDOWN);
        let mut until = self.cooldown_until.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *until = Some(until.map_or(at, |old| old.max(at)));
    }
}

impl std::fmt::Debug for PooledProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledProvider")
            .field("provider", &self.id)
            .field("keys", &self.slots.iter().map(|s| s.id.as_str()).collect::<Vec<_>>())
            .field("lane", &self.lane)
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

/// Counts one request as assigned to a key until its stream ends or the request is dropped.
struct InFlight {
    slot: Arc<KeySlot>,
}

impl InFlight {
    fn new(slot: Arc<KeySlot>) -> Self {
        slot.in_flight.fetch_add(1, Ordering::SeqCst);
        Self { slot }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.slot.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

fn hold_in_flight(events: EventStream, guard: InFlight) -> EventStream {
    let mut inner = events;
    let mut guard = Some(guard);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        if matches!(&item, Poll::Ready(None | Some(Err(_)))) {
            drop(guard.take());
        }
        item
    })
    .fuse()
    .boxed()
}

/// The client of one key on a budgeted billing account: reserves from that billing account's
/// budget and holds the reservation with the stream.
struct KeyBudgetedProvider {
    inner: Arc<dyn Provider>,
    budget: Arc<Budget>,
    provider: String,
    billing_account: String,
    max_tokens: u32,
}

impl std::fmt::Debug for KeyBudgetedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyBudgetedProvider")
            .field("provider", &self.provider)
            .field("billing_account", &self.billing_account)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Provider for KeyBudgetedProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        self.inner.load()
    }

    async fn stream(&self, mut req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        req.max_tokens.get_or_insert(self.max_tokens);
        let ceiling = Ceiling::of(&req);
        let reservation = self
            .budget
            .reserve_account(&self.billing_account, &self.provider, ceiling.prompt_tokens(), ceiling.output_tokens())
            .map_err(|over| ProviderError::Unavailable(over.to_string()))?;
        let events = self.inner.stream(req, cancel).await?;
        Ok(hold(events, reservation))
    }
}

/// How a key stands for the next request; the lowest is picked.
struct Score {
    idx: usize,
    /// Its start would come more than [`KEY_WAIT_MARGIN`] after the soonest key's.
    late: bool,
    /// Every request its limiter lets out at once is out.
    full: bool,
    paused_ms: u64,
    load: f64,
    requests: u64,
    tokens: u64,
    rr: usize,
}

impl Score {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (self.late, self.full, self.paused_ms)
            .cmp(&(other.late, other.full, other.paused_ms))
            .then(self.load.total_cmp(&other.load))
            .then((self.requests, self.tokens, self.rr).cmp(&(other.requests, other.tokens, other.rr)))
    }
}

impl PooledProvider {
    pub(super) fn new(
        provider: String,
        lane: Lane,
        keys: Vec<(ResolvedKey, Arc<dyn Provider>, Arc<Limiter>)>,
        budget: Arc<Budget>,
        max_tokens: u32,
        max_attempts: u32,
    ) -> Self {
        let slots = keys
            .into_iter()
            .map(|(key, client, limiter)| {
                let purse = Purse::new(&provider, Some(&key.id), &budget);
                let client: Arc<dyn Provider> = Arc::new(Paying { inner: client, purse: Arc::clone(&purse) });
                let client: Arc<dyn Provider> = if budget.is_budgeted_account(&key.billing_account) {
                    Arc::new(KeyBudgetedProvider {
                        inner: client,
                        budget: Arc::clone(&budget),
                        provider: provider.clone(),
                        billing_account: key.billing_account.clone(),
                        max_tokens,
                    })
                } else {
                    client
                };
                let limited = Arc::new(
                    LimitedProvider::new(client, Arc::clone(&limiter), lane, 1)
                        .with_key_name(key.id.clone())
                        .with_usage_sink(Arc::clone(&budget) as Arc<dyn UsageSink>),
                );
                Arc::new(KeySlot {
                    id: key.id,
                    billing_account: key.billing_account,
                    weight: key.weight.max(1),
                    client: limited,
                    limiter,
                    in_flight: AtomicU32::new(0),
                    quarantined: AtomicBool::new(false),
                    purse,
                    cooldown_until: Mutex::new(None),
                    limited_log: Mutex::new((None, 0)),
                })
            })
            .collect();
        Self { id: provider, lane, slots, max_attempts: max_attempts.max(1), cursor: AtomicUsize::new(0), budget }
    }

    /// Gives the keys the provider refused (401, 402, 403) another chance.
    pub(super) fn retry_refused_keys(&self) {
        for slot in &self.slots {
            slot.purse.try_again();
            if slot.quarantined.swap(false, Ordering::SeqCst) {
                tracing::info!(provider = %self.id, key = %slot.id, "a refused provider key is tried again");
            }
        }
    }

    pub(super) fn statuses(&self) -> Vec<KeyStatus> {
        self.slots
            .iter()
            .map(|s| KeyStatus {
                provider: self.id.clone(),
                id: s.id.clone(),
                billing_account: s.billing_account.clone(),
                in_use: s.in_flight.load(Ordering::Relaxed),
                quarantined: s.quarantined.load(Ordering::SeqCst) || s.purse.is_empty(),
                limiter: s.limiter.snapshot(),
            })
            .collect()
    }

    fn slot_eligible(&self, slot: &KeySlot) -> bool {
        !slot.quarantined.load(Ordering::SeqCst)
            && !slot.purse.is_empty()
            && slot.cooling_for().is_none()
            && self.budget.account_admits(&slot.billing_account)
    }

    /// The key for the next request, as its index in `slots`: the one `caller`'s session is on,
    /// whose prompt cache holds the conversation, unless it is paused or full or another key
    /// starts clearly sooner; else the least-loaded usable key among those that start about as
    /// soon as any, preferring keys that are not paused after a rate limit.
    fn select(&self, caller: Option<&Caller>) -> Option<usize> {
        let n = self.slots.len();
        if n == 0 {
            return None;
        }
        let cursor = self.cursor.load(Ordering::Relaxed) % n;
        let usable: Vec<(usize, &Arc<KeySlot>, Duration)> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| self.slot_eligible(slot))
            .map(|(idx, slot)| (idx, slot, slot.limiter.start_wait(self.lane)))
            .collect();
        let soonest = usable.iter().map(|(_, _, wait)| *wait).min()?;
        let current = caller.and_then(|c| c.key(&self.id));
        let mut best: Option<Score> = None;
        let mut kept: Option<usize> = None;
        for (idx, slot, wait) in usable {
            let snap = slot.limiter.snapshot();
            let waiting = snap.queued_control.saturating_add(snap.queued_bulk);
            // One count per key: the requests assigned to it (streaming or waiting), not the
            // assignment guard plus the limiter's permit count for the same requests.
            let in_flight = slot.in_flight.load(Ordering::Relaxed);
            let score = Score {
                idx,
                late: wait > soonest.saturating_add(KEY_WAIT_MARGIN),
                full: snap.in_use.saturating_add(waiting) >= slot.limiter.effective_concurrency(),
                paused_ms: snap.paused_ms,
                load: f64::from(in_flight) / f64::from(slot.weight),
                requests: snap.requests,
                tokens: snap.tokens_used,
                rr: (idx + n - cursor) % n,
            };
            if current.as_deref() == Some(slot.id.as_str()) && !score.late && !score.full && score.paused_ms == 0 {
                kept = Some(idx);
            }
            if best.as_ref().is_none_or(|b| score.cmp(b).is_lt()) {
                best = Some(score);
            }
        }
        let picked = kept.or(best.map(|b| b.idx))?;
        self.cursor.store((picked + 1) % n, Ordering::Relaxed);
        Some(picked)
    }

    /// The shortest remaining key cooldown, when any non-quarantined key is cooling down.
    fn min_cooldown(&self) -> Option<Duration> {
        self.slots.iter().filter(|s| !s.quarantined.load(Ordering::SeqCst)).filter_map(|s| s.cooling_for()).min()
    }

    fn has_usable(&self) -> bool {
        self.slots.iter().any(|s| self.slot_eligible(s))
    }

    fn has_ready_other(&self, skip: usize) -> bool {
        self.slots
            .iter()
            .enumerate()
            .any(|(i, s)| i != skip && self.slot_eligible(s) && s.limiter.snapshot().paused_ms == 0)
    }

    fn no_slot_error(&self, last_error: Option<ProviderError>) -> ProviderError {
        for slot in &self.slots {
            if !slot.quarantined.load(Ordering::SeqCst)
                && let Some(over) = self.budget.over_budget_for_account(&slot.billing_account)
            {
                return ProviderError::Unavailable(over.to_string());
            }
        }
        last_error.unwrap_or_else(|| ProviderError::Unavailable(format!("provider `{}` has no usable key", self.id)))
    }

    fn quarantine(&self, slot: &KeySlot, error: &ProviderError) {
        if !slot.quarantined.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                provider = %self.id,
                key = %slot.id,
                status = error.status(),
                "provider key was rejected: quarantined and skipped"
            );
        }
    }

    /// Why no key can take a request now.
    fn no_key_error(&self, last_error: Option<ProviderError>) -> ProviderError {
        match self.min_cooldown() {
            Some(wait) => ProviderError::Status {
                status: 429,
                message: format!("every key of provider `{}` is cooling down after a rate limit", self.id),
                retry_after: Some(wait),
            },
            None => self.no_slot_error(last_error),
        }
    }

    /// One request over the pool's keys, with its log line.
    async fn run(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        let mut trace = RequestTrace::new(&self.id, &req.model);
        match self.attempts(&req, &cancel, slots.as_ref(), &mut trace).await {
            Ok((stream, guard)) => Ok(hold_in_flight(trace.follow(stream), guard)),
            Err(error) => {
                trace.failed(&error);
                Err(error)
            }
        }
    }

    async fn attempts(
        &self,
        req: &ChatRequest,
        cancel: &CancellationToken,
        slots: Option<&Arc<dyn SlotSource>>,
        trace: &mut RequestTrace,
    ) -> Result<(EventStream, InFlight), ProviderError> {
        let caller = caller();
        let mut attempt = 0u32;
        let mut empty_replies = 0u32;
        let mut last_error: Option<ProviderError> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            if attempt >= self.max_attempts {
                return Err(last_error.unwrap_or_else(|| self.no_slot_error(None)));
            }
            // Nothing to wait for a stream for.
            if !self.has_usable() {
                return Err(self.no_key_error(last_error));
            }
            // The stream first, then the key: the choice is made when the request can go out.
            let stream_slot = Slot::take(slots, cancel, trace).await?;
            let Some((idx, slot)) =
                self.select(caller.as_deref()).and_then(|idx| Some((idx, self.slots.get(idx).cloned()?)))
            else {
                return Err(self.no_key_error(last_error));
            };
            if let Some(caller) = &caller {
                caller.set_key(&self.id, Some(&slot.id));
            }
            attempt += 1;
            let guard = InFlight::new(Arc::clone(&slot));
            match slot.client.attempt(req, cancel, stream_slot, trace).await {
                Ok(stream) => return Ok((stream, guard)),
                Err(error) => {
                    drop(guard);
                    // Whatever it was, the retry is free to take another key.
                    if let Some(caller) = &caller {
                        caller.set_key(&self.id, None);
                    }
                    if matches!(error, ProviderError::Cancelled) {
                        return Err(error);
                    }
                    last_error = Some(error.clone());
                    // A model-scoped limit is returned to the caller so the ladder can switch
                    // model; it is not key-specific by default.
                    if error.is_model_limited() {
                        return Err(error);
                    }
                    if let Some(status @ 401..=403) = error.status() {
                        if status != 402 {
                            self.quarantine(&slot, &error);
                        }
                        if attempt < self.max_attempts && self.has_usable() {
                            continue;
                        }
                        return Err(error);
                    }
                    if matches!(error, ProviderError::Unavailable(_)) {
                        if attempt < self.max_attempts && self.has_usable() {
                            continue;
                        }
                        return Err(error);
                    }
                    if error.is_rate_limited() {
                        slot.log_rate_limit(&self.id, &error);
                        let long = error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE);
                        if long {
                            // Out of quota on this key: cool it down for the wait so other
                            // sessions skip it, try another healthy key once, else tell the
                            // caller now instead of waiting the whole Retry-After.
                            slot.cool_down(error.retry_after().unwrap_or(MAX_RETRY_PAUSE));
                            if attempt < self.max_attempts && self.has_ready_other(idx) {
                                continue;
                            }
                            return Err(error);
                        }
                        if attempt >= self.max_attempts {
                            return Err(error);
                        }
                        // The failing key's limiter is paused; select again right away so a
                        // healthy key takes over, or wait for the earliest paused one.
                        continue;
                    }
                    if !error.is_retryable() {
                        return Err(error);
                    }
                    if attempt >= self.max_attempts {
                        return Err(error);
                    }
                    if error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE) {
                        return Err(error);
                    }
                    if matches!(error, ProviderError::EmptyReply) {
                        empty_replies += 1;
                        if empty_replies > MAX_EMPTY_RETRIES {
                            return Err(error);
                        }
                        tracing::warn!(
                            provider = %self.id,
                            key = %slot.id,
                            attempt,
                            max_attempts = self.max_attempts,
                            error = %error,
                            "retrying an empty model reply"
                        );
                        continue;
                    }
                    let wait = retry_delay(&error, attempt);
                    tracing::warn!(
                        provider = %self.id,
                        key = %slot.id,
                        attempt,
                        max_attempts = self.max_attempts,
                        wait_ms = wait.as_millis(),
                        error = %error,
                        "retrying a model request"
                    );
                    if !wait.is_zero() {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                            () = tokio::time::sleep(wait) => {}
                        }
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Provider for PooledProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn load(&self) -> ProviderLoad {
        let mut out = ProviderLoad::default();
        let mut seen: Vec<Arc<Limiter>> = Vec::new();
        let mut capacity_limiters: Vec<Arc<Limiter>> = Vec::new();
        for slot in &self.slots {
            // Shared-account limiters are snapshotted once: their queue and request counts are
            // the account's, not one copy per key.
            if !seen.iter().any(|l| Arc::ptr_eq(l, &slot.limiter)) {
                let snap = slot.limiter.snapshot();
                out.in_use = out.in_use.saturating_add(snap.in_use);
                out.queued = out.queued.saturating_add(snap.queued_control.saturating_add(snap.queued_bulk));
                out.requests = out.requests.saturating_add(snap.requests);
                seen.push(Arc::clone(&slot.limiter));
            }
            if self.slot_eligible(slot) && !capacity_limiters.iter().any(|l| Arc::ptr_eq(l, &slot.limiter)) {
                out.capacity = out.capacity.saturating_add(slot.limiter.effective_concurrency());
                capacity_limiters.push(Arc::clone(&slot.limiter));
            }
        }
        // A quarantined or cooling key must not hide a paused eligible key.
        let start_wait =
            self.slots.iter().filter(|s| self.slot_eligible(s)).map(|s| s.limiter.start_wait(self.lane)).min();
        out.start_wait_ms = u64::try_from(start_wait.unwrap_or_default().as_millis()).unwrap_or(u64::MAX);
        let mut any_eligible = false;
        let mut all_paused = true;
        let mut min_paused = u64::MAX;
        for slot in &self.slots {
            if !self.slot_eligible(slot) {
                continue;
            }
            any_eligible = true;
            let paused = slot.limiter.snapshot().paused_ms;
            if paused == 0 {
                all_paused = false;
            } else {
                min_paused = min_paused.min(paused);
            }
        }
        if any_eligible && all_paused && min_paused != u64::MAX {
            out.paused_ms = min_paused;
        }
        out
    }

    /// The mean of its usable keys' paces: a request may go to any of them.
    fn pace(&self, model: &str) -> Option<Duration> {
        let paces: Vec<Duration> =
            self.slots.iter().filter(|s| self.slot_eligible(s)).filter_map(|s| s.client.pace(model)).collect();
        let measured = u32::try_from(paces.len()).ok()?;
        paces.iter().sum::<Duration>().checked_div(measured)
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.run(req, cancel, None).await
    }

    async fn stream_with_slot(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        self.run(req, cancel, slots).await
    }
}

/// The client of a provider on a budgeted account: every request is admitted by the budget
/// before it is sent, and holds a reservation of the most it can cost (its [`Ceiling`]) until its
/// stream ends (see the module `budget` for the worst case). Past the cap it is refused with
/// [`ProviderError::Unavailable`], so a session that started under the cap stops spending there.
/// A request without `max_tokens` is sent with the provider's, so its ceiling holds.
pub struct BudgetedProvider {
    pub(super) inner: Arc<dyn Provider>,
    pub(super) budget: Arc<Budget>,
    /// The provider's `max_tokens`: the answer size of a request that names none.
    pub(super) max_tokens: u32,
}

impl std::fmt::Debug for BudgetedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetedProvider").field("provider", &self.inner.id()).finish_non_exhaustive()
    }
}

#[async_trait]
impl Provider for BudgetedProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        self.inner.load()
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.inner.pace(model)
    }

    async fn stream(&self, mut req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        req.max_tokens.get_or_insert(self.max_tokens);
        let ceiling = Ceiling::of(&req);
        let reservation = self
            .budget
            .reserve(self.inner.id(), ceiling.prompt_tokens(), ceiling.output_tokens())
            .map_err(|over| ProviderError::Unavailable(over.to_string()))?;
        let events = self.inner.stream(req, cancel).await?;
        Ok(hold(events, reservation))
    }
}

/// Keeps `reservation` while the stream runs: until its last event (`Finish` or an error), or
/// until it is dropped.
fn hold(events: EventStream, reservation: Reservation) -> EventStream {
    let mut inner = events;
    let mut reservation = Some(reservation);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        if matches!(&item, Poll::Ready(None | Some(Err(_)))) {
            drop(reservation.take());
        }
        item
    })
    .fuse()
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::budget::{Clock, ManualClock};
    use std::collections::HashMap;

    const NOON: i64 = 1_797_552_000_000 + 43_200_000;

    const CONFIG: &str = r#"
        [providers.deepseek]
        base_url_env = "T1_MODELS_DS_URL"
        api_key_env = "T1_MODELS_DS_KEY"
        model = "deepseek-v4-pro"
        lane = "control"
        streams = 4
        context_window = 128000
        max_tokens = 16000
        [providers.deepseek.prices]
        input_cache_hit = 0.1
        input_cache_miss = 1.0
        output = 2.0

        [providers.driftwood]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen-3.8-max"
        streams = 24
        context_window = 50000
        max_tokens = 8000

        [providers.driftwood2]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen-4-max"
        account = "driftwood"
        streams = 24
        context_window = 50000
        max_tokens = 8000

        [budget.deepseek]
        target_dollars_per_day = 2.0
        cap_dollars_per_day = 5.0

        [roles]
        overseer = { provider = "deepseek", model = "deepseek-v4-pro" }
        watchdog = { provider = "deepseek", model = "deepseek-flash" }
        [roles.master]
        provider = "deepseek"
        model = "deepseek-flash"
        fallback = { provider = "driftwood", model = "qwen-4-max" }
        [roles.worker]
        provider = "driftwood"
        model = "qwen-3.8-max"
        fallback = { provider = "driftwood2", model = "qwen-4-max" }
        rescue = { provider = "driftwood", model = "kimi-k3" }
    "#;

    fn env() -> Env {
        Env::new(HashMap::from([
            ("T1_MODELS_DS_URL".to_owned(), "http://127.0.0.1:9".to_owned()),
            ("T1_MODELS_DS_KEY".to_owned(), "sk-t1-models".to_owned()),
        ]))
    }

    fn models(env: &Env) -> (ProviderModels, Arc<ManualClock>) {
        let config = Config::parse(CONFIG).unwrap();
        let clock = ManualClock::new(NOON);
        let budget = Arc::new(Budget::new(&config, env, Arc::clone(&clock) as Arc<dyn Clock>));
        (ProviderModels::new(&config, env, &[], budget).unwrap(), clock)
    }

    type Feed = futures::channel::mpsc::UnboundedSender<Result<StreamEvent, ProviderError>>;

    /// A `deepseek` client whose every answer is fed by the test, through the senders it hands
    /// out in order.
    struct Fed(std::sync::Mutex<Vec<futures::channel::mpsc::UnboundedReceiver<Result<StreamEvent, ProviderError>>>>);

    impl Fed {
        fn new(answers: usize) -> (Arc<Self>, Vec<Feed>) {
            let (txs, rxs) = (0..answers).map(|_| futures::channel::mpsc::unbounded()).unzip::<_, _, Vec<_>, Vec<_>>();
            (Arc::new(Self(std::sync::Mutex::new(rxs.into_iter().rev().collect()))), txs)
        }
    }

    #[async_trait]
    impl Provider for Fed {
        fn id(&self) -> &str {
            "deepseek"
        }

        async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
            let rx = self.0.lock().unwrap().pop().expect("an answer for every request");
            Ok(rx.boxed())
        }
    }

    /// A request that may write 200k tokens: $0.40 at most at `CONFIG`'s prices.
    fn big_request() -> ChatRequest {
        ChatRequest {
            model: "deepseek-flash".into(),
            system: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: Some(200_000),
            temperature: None,
            tool_choice: andaime_core::ToolChoice::Auto,
        }
    }

    #[tokio::test]
    async fn a_budgeted_request_holds_the_most_it_can_cost_until_its_stream_ends() {
        let config = Config::parse(CONFIG).unwrap();
        let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
        let (inner, feeds) = Fed::new(3);
        let p = BudgetedProvider { inner, budget: Arc::clone(&budget), max_tokens: 16_000 };
        // $4.70 spent: one more $0.40 request fits under the $5 cap, a second does not.
        budget.record(
            UsageRole::Plan,
            "deepseek",
            "deepseek-flash",
            &Usage { input_tokens: 4_700_000, ..Usage::default() },
        );
        let mut first = p.stream(big_request(), CancellationToken::new()).await.unwrap();
        let refused = p.stream(big_request(), CancellationToken::new()).await.err().unwrap();
        assert!(matches!(refused, ProviderError::Unavailable(_)), "{refused:?}");
        assert!(!refused.is_retryable());
        // Output alone does not end the request.
        feeds[0].unbounded_send(Ok(StreamEvent::TextDelta { text: "hi".into() })).unwrap();
        assert!(first.next().await.unwrap().is_ok());
        assert!(p.stream(big_request(), CancellationToken::new()).await.is_err(), "still held");
        // Its finish alone does not release the reservation: the stream may still have trailing
        // events or be closing its connection.
        let finish = StreamEvent::Finish { reason: andaime_core::FinishReason::Stop };
        feeds[0].unbounded_send(Ok(finish)).unwrap();
        assert!(first.next().await.unwrap().is_ok());
        assert!(p.stream(big_request(), CancellationToken::new()).await.is_err(), "still held at Finish");
        // The reservation is held until the stream ends (or is dropped).
        drop(feeds);
        assert!(first.next().await.is_none());
        let second = p.stream(big_request(), CancellationToken::new()).await.unwrap();
        // A dropped stream releases it too.
        drop(second);
        let third = p.stream(big_request(), CancellationToken::new()).await.unwrap();
        // At the cap nothing starts, however small.
        budget.record(
            UsageRole::Plan,
            "deepseek",
            "deepseek-flash",
            &Usage { input_tokens: 300_000, ..Usage::default() },
        );
        drop(third);
        let mut small = big_request();
        small.max_tokens = Some(1);
        let e = p.stream(small, CancellationToken::new()).await.err().unwrap();
        assert_eq!(e.to_string(), "the model is unavailable: the deepseek budget for today is used up");
        drop(first);
    }

    fn cap(m: &ProviderModels) {
        m.usage(UsageRole::Plan, "deepseek", "deepseek-flash", &Usage { output_tokens: 2_500_000, ..Usage::default() });
    }

    fn names(r: &ModelRoute) -> (String, String) {
        (r.provider.id().to_owned(), r.model.clone())
    }

    #[test]
    fn roles_route_to_their_providers() {
        let (m, _) = models(&env());
        let overseer = m.routes(ModelRole::Overseer).unwrap();
        assert_eq!(names(&overseer.main), ("deepseek".into(), "deepseek-v4-pro".into()));
        assert_eq!((overseer.main.context_window, overseer.main.max_tokens), (128_000, 16_000));
        assert!(overseer.fallback.is_none() && overseer.rescue.is_none());
        let worker = m.routes(ModelRole::Worker).unwrap();
        assert_eq!(names(&worker.main), ("driftwood".into(), "qwen-3.8-max".into()));
        assert_eq!(names(worker.fallback.as_ref().unwrap()), ("driftwood2".into(), "qwen-4-max".into()));
        assert_eq!(names(worker.rescue.as_ref().unwrap()), ("driftwood".into(), "kimi-k3".into()));
        assert_eq!(worker.main.scheduler.pool(), "driftwood");
        assert!(
            Arc::ptr_eq(&worker.main.scheduler, &worker.fallback.as_ref().unwrap().scheduler),
            "providers of one account share its pool"
        );
        assert!(
            !Arc::ptr_eq(&worker.main.breaker, &worker.fallback.as_ref().unwrap().breaker),
            "one breaker per provider"
        );
        assert_eq!(names(&m.routes(ModelRole::Master).unwrap().main), ("deepseek".into(), "deepseek-flash".into()));
    }

    #[test]
    fn planner_and_audit_roles_fall_back_to_the_master_and_can_be_split() {
        let (m, _) = models(&env());
        for role in [ModelRole::Planner, ModelRole::Audit] {
            let r = m.routes(role).unwrap();
            let master = m.routes(ModelRole::Master).unwrap();
            assert_eq!(names(&r.main), names(&master.main), "{role:?} defaults to the master's routes");
            assert_eq!(
                r.fallback.as_ref().map(names),
                master.fallback.as_ref().map(names),
                "{role:?} takes the master's fallback when unset"
            );
        }
        // At the cap the master-like roles move to the worker model, including planner/audit.
        cap(&m);
        for role in [ModelRole::Master, ModelRole::Planner, ModelRole::Audit] {
            assert_eq!(
                names(&m.routes(role).unwrap().main),
                ("driftwood".into(), "qwen-3.8-max".into()),
                "{role:?} moves to the worker model at the cap"
            );
        }
        assert_eq!(m.role_model(ModelRole::Planner).unwrap().provider, "deepseek");
        assert_eq!(m.role_model(ModelRole::Planner).unwrap().state, SpendState::Capped);

        // Explicit planner/audit routes use their own provider and are unaffected by the
        // master's cap when their own provider is unbudgeted.
        let split = CONFIG.replace(
            "[roles.worker]",
            "[roles.planner]\nprovider = \"driftwood\"\nmodel = \"qwen-3.8-max\"\n\
             [roles.audit]\nprovider = \"driftwood2\"\nmodel = \"qwen-4-max\"\n[roles.worker]",
        );
        let config = Config::parse(&split).unwrap();
        let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &env(), &[], budget).unwrap();
        assert_eq!(names(&m.routes(ModelRole::Planner).unwrap().main), ("driftwood".into(), "qwen-3.8-max".into()));
        assert_eq!(names(&m.routes(ModelRole::Audit).unwrap().main), ("driftwood2".into(), "qwen-4-max".into()));
        assert_eq!(names(&m.routes(ModelRole::Master).unwrap().main), ("deepseek".into(), "deepseek-flash".into()));
        cap(&m);
        assert_eq!(
            names(&m.routes(ModelRole::Planner).unwrap().main),
            ("driftwood".into(), "qwen-3.8-max".into()),
            "an explicit unbudgeted planner route is not moved by the master's cap"
        );
        assert_eq!(names(&m.routes(ModelRole::Audit).unwrap().main), ("driftwood2".into(), "qwen-4-max".into()));
    }

    #[tokio::test]
    async fn a_pool_shared_with_control_roles_reserves_a_stream_for_control_turns() {
        let shared = r#"
            [providers.p]
            base_url = "http://127.0.0.1:9/v1"
            model = "m"
            streams = 2
            [roles.master]
            provider = "p"
            model = "m"
            [roles.worker]
            provider = "p"
            model = "m"
        "#;
        let config = Config::parse(shared).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &Env::default(), &[], budget).unwrap();
        let worker = m.routes(ModelRole::Worker).unwrap().main;
        let audit = m.routes(ModelRole::Audit).unwrap().main;
        assert!(Arc::ptr_eq(&worker.scheduler, &audit.scheduler), "one pool for the account");
        assert_eq!(worker.scheduler.control_reserve(), 1);
        let scheduler = Arc::clone(&worker.scheduler);
        let ticket = |agent: &str, priority: andaime_agent::Priority| andaime_agent::Ticket {
            agent: agent.into(),
            what: "turn".into(),
            priority,
            unblocks: 0,
        };
        let held = scheduler.acquire(ticket("master-plan", andaime_agent::Priority::Path)).await;
        let mut second = Box::pin(scheduler.acquire(ticket("master-plan-2", andaime_agent::Priority::Path)));
        assert!(
            tokio::time::timeout(Duration::from_millis(1), second.as_mut()).await.is_err(),
            "non-control turns cannot take the reserved control stream"
        );
        let control = tokio::time::timeout(
            Duration::from_millis(1),
            scheduler.acquire(ticket("master-audit", andaime_agent::Priority::Control)),
        )
        .await
        .expect("control takes the reserved stream");
        drop(held);
        let second = tokio::time::timeout(Duration::from_millis(1), second.as_mut())
            .await
            .expect("the waiting planner proceeds beside the audit once a stream is free");
        drop(second);
        drop(control);
        assert_eq!(scheduler.snapshot().in_use, 0);
    }

    #[test]
    fn limiter_snapshots_and_telemetry_are_exposed_through_models() {
        let (m, _) = models(&env());
        assert_eq!(m.limiter_snapshots().len(), 2);
        let telemetry = m.limit_telemetry();
        assert_eq!(telemetry.len(), 2);
        assert!(telemetry.iter().all(|t| t.effective_concurrency == t.max_concurrency));
        let limiter = m.limiters().into_iter().find(|l| l.account() == "deepseek").unwrap();
        limiter.on_concurrency_limited_with_limit(Some(1));
        let telemetry = m.limit_telemetry();
        let ds = telemetry.iter().find(|t| t.account == "deepseek").unwrap();
        assert_eq!((ds.effective_concurrency, ds.max_concurrency), (1, 64));
        assert_eq!(ds.concurrency_limited_15m, 1);
        assert!(
            m.limiter_snapshots().iter().all(|s| s.provider == "deepseek" || s.provider == "driftwood"),
            "every account limiter has a snapshot"
        );
    }

    #[test]
    fn each_account_has_one_pool_of_its_streams() {
        let (m, _) = models(&env());
        let pools: Vec<(String, u32)> = m.schedulers().into_iter().map(|s| (s.pool, s.total)).collect();
        assert_eq!(pools, [("deepseek".to_owned(), 4), ("driftwood".to_owned(), 24)]);
        assert_eq!(m.limiters().len(), 2);
        assert_eq!(m.breakers().len(), 3);
        assert!(m.scheduler("driftwood").is_some() && m.scheduler("driftwood2").is_none());
    }

    #[test]
    fn at_the_cap_masters_move_and_the_control_roles_stop() {
        let (m, clock) = models(&env());
        assert!(!m.masters_moved());
        cap(&m);
        assert_eq!(m.spend_state("deepseek"), SpendState::Capped);
        assert!(m.masters_moved());
        let over = Unavailable::OverBudget { provider: "deepseek".into() };
        assert_eq!(m.routes(ModelRole::Overseer).unwrap_err(), over);
        assert_eq!(m.routes(ModelRole::Desk).unwrap_err(), over, "the desk calls no model past the cap");
        assert_eq!(m.routes(ModelRole::Watchdog).unwrap_err(), over);
        let master = m.routes(ModelRole::Master).unwrap();
        assert_eq!(names(&master.main), ("driftwood".into(), "qwen-3.8-max".into()), "masters get the worker model");
        assert_eq!(names(&m.routes(ModelRole::Worker).unwrap().main), ("driftwood".into(), "qwen-3.8-max".into()));
        let spend = m.spend();
        assert_eq!((spend.len(), spend[0].state), (1, SpendState::Capped));
        // The next UTC day the control roles are back.
        clock.advance(Duration::from_secs(86_400));
        assert_eq!(names(&m.routes(ModelRole::Overseer).unwrap().main), ("deepseek".into(), "deepseek-v4-pro".into()));
        assert!(!m.masters_moved());
    }

    #[test]
    fn a_capped_primary_with_an_uncapped_pool_route_keeps_masters_on_the_pool_route() {
        let cfg = CONFIG.replace(
            "fallback = { provider = \"driftwood\", model = \"qwen-4-max\" }\n        [roles.worker]",
            "pool = [{ provider = \"driftwood\", model = \"qwen-3.8-max\" }]\n        \
             fallback = { provider = \"driftwood\", model = \"qwen-4-max\" }\n        [roles.worker]",
        );
        let config = Config::parse(&cfg).unwrap();
        let clock = ManualClock::new(NOON);
        let budget = Arc::new(Budget::new(&config, &env(), Arc::clone(&clock) as Arc<dyn Clock>));
        let m = ProviderModels::new(&config, &env(), &[], budget).unwrap();
        cap(&m);
        assert!(!m.masters_moved(), "an uncapped pool route keeps the masters in place");
        let master = m.routes(ModelRole::Master).unwrap();
        assert_eq!(names(&master.main), ("driftwood".into(), "qwen-3.8-max".into()));
        assert!(master.pool.is_empty());
        let role = m.role_model(ModelRole::Master).unwrap();
        assert_eq!(role.state, SpendState::Capped);
        assert!(role.pool_available, "the pool route keeps the role going while the primary is capped");
    }

    #[test]
    fn worker_capacity_reports_streams_spend_and_refusals() {
        let (m, _) = models(&env());
        let worker = m.capacity(ModelRole::Worker);
        assert_eq!(
            (
                worker.available,
                worker.spend,
                worker.budgeted,
                worker.streams,
                worker.in_use,
                worker.waiting,
                worker.longest_wait_ms
            ),
            (true, SpendState::Normal, false, 24, 0, 0, 0)
        );
        cap(&m);
        // The master's own provider is capped (and routes falls back to the worker route):
        // the spend state is still reported, and a refused role is unavailable with spend Capped.
        let master = m.capacity(ModelRole::Master);
        assert_eq!(
            (master.available, master.spend, master.budgeted, master.streams),
            (true, SpendState::Capped, true, 24),
            "a master capped onto the worker route still reports its own capped budget"
        );
        let overseer = m.capacity(ModelRole::Overseer);
        assert_eq!(
            (overseer.available, overseer.spend, overseer.budgeted, overseer.streams),
            (false, SpendState::Capped, true, 0),
            "a refused role reports its capped spend, not just no model"
        );

        // A role with no client/provider is unavailable and normal.
        let config = Config::parse("[providers.p]\nbase_url = \"http://127.0.0.1:9\"\nmodel = \"m\"").unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &Env::default(), &[], budget).unwrap();
        let none = m.capacity(ModelRole::Worker);
        assert_eq!((none.available, none.spend, none.budgeted, none.streams), (false, SpendState::Normal, false, 0));
    }

    struct DummyProvider;

    #[async_trait]
    impl Provider for DummyProvider {
        fn id(&self) -> &str {
            "dummy"
        }

        async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
            Err(ProviderError::Cancelled)
        }
    }

    struct TwoRoutes {
        main: ModelRoute,
        second: ModelRoute,
    }

    impl Models for TwoRoutes {
        fn routes(&self, _: ModelRole) -> Result<Routes, Unavailable> {
            Ok(Routes { main: self.main.clone(), fallback: None, rescue: None, pool: vec![self.second.clone()] })
        }

        fn usage(&self, _: UsageRole, _: &str, _: &str, _: &Usage) {}

        fn spend(&self) -> Vec<Spend> {
            Vec::new()
        }
    }

    #[test]
    fn capacity_counts_a_shared_scheduler_pool_once() {
        let scheduler = Scheduler::new("shared", 6, Duration::from_secs(60));
        let provider: Arc<dyn Provider> = Arc::new(DummyProvider);
        let route = |model: &str| ModelRoute {
            provider: Arc::clone(&provider),
            model: model.into(),
            scheduler: Arc::clone(&scheduler),
            breaker: Arc::new(andaime_agent::Breaker::new("dummy", BreakerConfig::default())),
            accepts_images: false,
            context_window: 10_000,
            max_tokens: 1_000,
        };
        let double = TwoRoutes { main: route("m1"), second: route("m2") };
        let counted = double.capacity(ModelRole::Worker);
        assert_eq!(
            (counted.available, counted.streams, counted.in_use, counted.waiting),
            (true, 6, 0, 0),
            "two routes sharing one scheduler count its streams once"
        );
    }

    #[test]
    fn a_role_on_an_unbudgeted_provider_is_not_limited_by_another_budget() {
        let cfg = CONFIG.replace(
            r#"overseer = { provider = "deepseek", model = "deepseek-v4-pro" }"#,
            r#"overseer = { provider = "driftwood", model = "qwen-3.8-max" }"#,
        );
        let config = Config::parse(&cfg).unwrap();
        let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &env(), &[], budget).unwrap();
        cap(&m);
        let overseer = m.role_model(ModelRole::Overseer).unwrap();
        assert_eq!(
            overseer,
            RoleModel {
                provider: "driftwood".into(),
                model: "qwen-3.8-max".into(),
                state: SpendState::Normal,
                budgeted: false,
                pool_available: false,
            }
        );
        assert!(m.routes(ModelRole::Overseer).is_ok(), "the capped deepseek budget does not stop it");
        assert!(m.routes(ModelRole::Master).is_ok(), "the master falls back to the worker model");
        assert_eq!(m.role_model(ModelRole::Master).unwrap().state, SpendState::Capped);
        assert!(m.role_model(ModelRole::Desk).is_some(), "the desk takes the overseer's unbudgeted model");
    }

    #[test]
    fn a_provider_without_its_key_or_endpoint_is_left_out() {
        let no_key = Env::new(HashMap::from([("T1_MODELS_DS_URL".to_owned(), "http://127.0.0.1:9".to_owned())]));
        let (m, _) = models(&no_key);
        assert_eq!(m.routes(ModelRole::Overseer).unwrap_err(), Unavailable::NotConfigured(ModelRole::Overseer));
        assert!(m.routes(ModelRole::Worker).is_ok());
        assert!(!format!("{m:?}").contains("sk-t1"));
        let (m, _) = models(&Env::default());
        assert_eq!(m.routes(ModelRole::Watchdog).unwrap_err(), Unavailable::NotConfigured(ModelRole::Watchdog));
    }

    #[test]
    fn a_role_without_models_is_not_configured() {
        let config = Config::parse("[providers.p]\nbase_url = \"http://127.0.0.1:9\"\nmodel = \"m\"").unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &Env::default(), &[], budget).unwrap();
        for role in crate::config::MODEL_ROLES {
            assert_eq!(m.routes(role).unwrap_err(), Unavailable::NotConfigured(role));
        }
    }

    #[test]
    fn given_limiters_are_shared() {
        let config = Config::parse(CONFIG).unwrap();
        let limiter = Limiter::new("driftwood", config.providers["driftwood"].limits.clone()).unwrap();
        let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &env(), &[Arc::clone(&limiter)], budget).unwrap();
        assert!(m.limiters().iter().any(|l| Arc::ptr_eq(l, &limiter)));
    }

    // ---- Explicit provider key pools -------------------------------------------------------

    const POOL_CONFIG: &str = r#"
        [providers.driftwood]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen"
        streams = 10
        [providers.driftwood.limits]
        max_rps = 1000
        max_concurrency = 64
        [[providers.driftwood.keys]]
        id = "k1"
        api_key_env = "K1"
        streams = 10
        [[providers.driftwood.keys]]
        id = "k2"
        api_key_env = "K2"
        streams = 6
        [roles]
        worker = { provider = "driftwood", model = "qwen" }
    "#;

    enum Reply {
        Events(Vec<StreamEvent>),
        Error(ProviderError),
        Held(futures::channel::mpsc::UnboundedReceiver<Result<StreamEvent, ProviderError>>),
    }

    struct KeyClient {
        calls: AtomicU32,
        replies: std::sync::Mutex<std::collections::VecDeque<Reply>>,
    }

    impl KeyClient {
        fn new(replies: Vec<Reply>) -> Arc<Self> {
            Arc::new(Self { calls: AtomicU32::new(0), replies: std::sync::Mutex::new(replies.into()) })
        }

        fn calls(&self) -> u32 {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Provider for KeyClient {
        fn id(&self) -> &str {
            "driftwood"
        }

        async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = self.replies.lock().unwrap().pop_front().expect("an answer for every call");
            match reply {
                Reply::Events(events) => Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed()),
                Reply::Error(error) => Err(error),
                Reply::Held(rx) => Ok(rx.boxed()),
            }
        }
    }

    fn ok_events() -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta { text: "hi".into() },
            StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 2, ..Usage::default() } },
            StreamEvent::Finish { reason: andaime_core::FinishReason::Stop },
        ]
    }

    fn simple_req() -> ChatRequest {
        ChatRequest {
            model: "qwen".into(),
            system: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: Some(100),
            temperature: None,
            tool_choice: andaime_core::ToolChoice::Auto,
        }
    }

    fn pool_models(config_text: &str, keys: &[(&str, Arc<KeyClient>)]) -> (ProviderModels, Arc<Budget>) {
        let config = Config::parse(config_text).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let clients: BTreeMap<(String, String), Arc<dyn Provider>> = keys
            .iter()
            .map(|(id, c)| (("driftwood".to_owned(), (*id).to_owned()), Arc::clone(c) as Arc<dyn Provider>))
            .collect();
        let m = ProviderModels::with_pool_clients(&config, &clients, &[], Arc::clone(&budget)).unwrap();
        (m, budget)
    }

    #[tokio::test]
    async fn a_key_pool_splits_traffic_and_reports_its_pool() {
        let k1 = KeyClient::new((0..4).map(|_| Reply::Events(ok_events())).collect());
        let k2 = KeyClient::new((0..4).map(|_| Reply::Events(ok_events())).collect());
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        for _ in 0..4 {
            let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
            drop(stream);
        }
        assert_eq!((k1.calls(), k2.calls()), (2, 2), "least-loaded selection alternates between keys");
        let pools: Vec<(String, u32)> = m.schedulers().into_iter().map(|s| (s.pool, s.total)).collect();
        assert_eq!(pools, [("driftwood".to_owned(), 16)], "pool total is the sum of the keys' streams");
        let mut names: Vec<String> = m.limiters().iter().map(|l| l.account().to_owned()).collect();
        names.sort();
        assert_eq!(names, ["driftwood/k1", "driftwood/k2"], "one limiter per key by default");
        let statuses = m.key_statuses();
        assert_eq!(statuses.len(), 2);
        assert!(statuses.iter().all(|s| !s.quarantined && s.in_use == 0));
        assert!(!format!("{m:?}").contains("sk-"));
    }

    #[tokio::test]
    async fn the_least_loaded_key_wins_while_another_is_busy() {
        let held = || {
            let (tx, rx) = futures::channel::mpsc::unbounded();
            tx.unbounded_send(Ok(StreamEvent::TextDelta { text: "hi".into() })).unwrap();
            drop(tx);
            Reply::Held(rx)
        };
        let k1 = KeyClient::new(vec![held(), Reply::Events(ok_events())]);
        let k2 = KeyClient::new(vec![held(), Reply::Events(ok_events())]);
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let first = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        let second = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        assert_eq!((k1.calls(), k2.calls()), (1, 1), "both keys are used while the first is in flight");
        let statuses = m.key_statuses();
        assert_eq!(statuses.iter().map(|s| s.in_use).sum::<u32>(), 2);
        drop(first);
        drop(second);
        assert!(m.key_statuses().iter().all(|s| s.in_use == 0), "in-flight counts return to zero");
    }

    #[tokio::test(start_paused = true)]
    async fn a_429_on_one_key_fails_over_to_another_without_waiting() {
        let k1 = KeyClient::new(vec![
            Reply::Error(ProviderError::Status {
                status: 429,
                message: "slow down".into(),
                retry_after: Some(Duration::from_secs(10)),
            }),
            Reply::Events(ok_events()),
        ]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events()), Reply::Events(ok_events())]);
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let started = tokio::time::Instant::now();
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "failover did not wait for the paused key: {:?}",
            started.elapsed()
        );
        drop(stream);
        assert_eq!((k1.calls(), k2.calls()), (1, 1));
        let statuses = m.key_statuses();
        let s1 = statuses.iter().find(|s| s.id == "k1").unwrap();
        let s2 = statuses.iter().find(|s| s.id == "k2").unwrap();
        assert_eq!((s1.limiter.rate_limited, s1.limiter.provider.as_str()), (1, "driftwood/k1"));
        assert!(s1.limiter.paused_ms > 0, "only the failing key's limiter paused");
        assert_eq!((s2.limiter.rate_limited, s2.limiter.paused_ms), (0, 0));
        // The next request skips the paused key and uses the healthy one at once.
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
        drop(stream);
        assert_eq!((k1.calls(), k2.calls()), (1, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn an_auth_failure_quarantines_that_key_and_uses_another() {
        let k1 = KeyClient::new(vec![
            Reply::Error(ProviderError::Status { status: 401, message: "bad key".into(), retry_after: None }),
            Reply::Events(ok_events()),
        ]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events()), Reply::Events(ok_events())]);
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        drop(stream);
        assert_eq!((k1.calls(), k2.calls()), (1, 1));
        let statuses = m.key_statuses();
        assert!(statuses.iter().find(|s| s.id == "k1").unwrap().quarantined);
        assert!(!statuses.iter().find(|s| s.id == "k2").unwrap().quarantined);
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        drop(stream);
        assert_eq!((k1.calls(), k2.calls()), (1, 2), "the quarantined key is not tried again");
    }

    #[tokio::test(start_paused = true)]
    async fn account_rate_scope_shares_one_limiter_across_keys() {
        let config = POOL_CONFIG.replace(
            "        streams = 10\n        [providers.driftwood.limits]",
            "        streams = 10\n        rate_scope = \"account\"\n        [providers.driftwood.limits]",
        );
        let k1 = KeyClient::new(vec![
            Reply::Error(ProviderError::Status {
                status: 429,
                message: "slow down".into(),
                retry_after: Some(Duration::ZERO),
            }),
            Reply::Events(ok_events()),
        ]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let (m, _) = pool_models(&config, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        drop(stream);
        let names: Vec<String> = m.limiters().iter().map(|l| l.account().to_owned()).collect();
        assert_eq!(names, ["driftwood"], "one limiter for the shared billing account");
        let statuses = m.key_statuses();
        assert_eq!(statuses.len(), 2);
        for s in &statuses {
            assert_eq!(s.limiter.provider, "driftwood");
            assert_eq!(s.limiter.rate_limited, 1, "the 429 on one key is seen on the shared limiter");
        }
    }

    #[tokio::test]
    async fn disabled_and_unset_keys_are_skipped() {
        let config = r#"
            [providers.driftwood]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            [[providers.driftwood.keys]]
            id = "k1"
            api_key_env = "T1_MODELS_K1"
            streams = 8
            [[providers.driftwood.keys]]
            id = "k2"
            api_key_env = "T1_MODELS_K2"
            enabled = false
            streams = 20
            [[providers.driftwood.keys]]
            id = "k3"
            api_key_env = "T1_MODELS_K3"
            streams = 12
            [roles]
            worker = { provider = "driftwood", model = "qwen" }
        "#;
        let config = Config::parse(config).unwrap();
        let env = Env::new(HashMap::from([("T1_MODELS_K1".to_owned(), "sk-t1-k1".to_owned())]));
        let budget = Arc::new(Budget::new(&config, &env, ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &env, &[], Arc::clone(&budget)).unwrap();
        let statuses = m.key_statuses();
        assert_eq!(statuses.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["k1"], "disabled/unset keys skipped");
        let pools: Vec<u32> = m.schedulers().into_iter().map(|s| s.total).collect();
        assert_eq!(pools, [8], "the skipped keys add no streams");
        assert_eq!(m.limiters().len(), 1);
        assert!(m.routes(ModelRole::Worker).is_ok());
        assert!(!format!("{m:?}").contains("sk-t1-k1"));
        // No usable key: the provider is left out like a provider without a key today.
        let none = Env::default();
        let budget = Arc::new(Budget::new(&config, &none, ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &none, &[], budget).unwrap();
        assert_eq!(m.routes(ModelRole::Worker).unwrap_err(), Unavailable::NotConfigured(ModelRole::Worker));
        assert!(m.key_statuses().is_empty());
    }

    #[tokio::test]
    async fn a_budget_cap_skips_the_capped_key_and_stops_when_all_are_capped() {
        let config = r#"
            [providers.p]
            base_url = "https://x/v1"
            api_key_env = "P_KEY"
            model = "m"
            account = "acct-a"
            [providers.p.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.p.keys]]
            id = "k1"
            [[providers.p.keys]]
            id = "k2"
            billing_account = "acct-b"
            [budget.p]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            [budget.acct-b]
            target_dollars_per_day = 1.0
            cap_dollars_per_day = 2.0
            [roles]
            overseer = { provider = "p", model = "m" }
        "#;
        let config = Config::parse(config).unwrap();
        let clock = ManualClock::new(NOON);
        let budget = Arc::new(Budget::new(&config, &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>));
        // Cap acct-a through the provider's default account.
        budget.record(UsageRole::Plan, "p", "m", &Usage { output_tokens: 2_500_000, ..Usage::default() });
        assert_eq!(budget.account_state("acct-a"), SpendState::Capped);
        assert_eq!(budget.state("p"), SpendState::Normal, "acct-b still has room");
        let k1 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events()), Reply::Events(ok_events())]);
        let clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::from([
            (("p".to_owned(), "k1".to_owned()), Arc::clone(&k1) as Arc<dyn Provider>),
            (("p".to_owned(), "k2".to_owned()), Arc::clone(&k2) as Arc<dyn Provider>),
        ]);
        let m = ProviderModels::with_pool_clients(&config, &clients, &[], Arc::clone(&budget)).unwrap();
        let route = m.routes(ModelRole::Overseer).unwrap().main;
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        drop(stream);
        assert_eq!((k1.calls(), k2.calls()), (0, 1), "the capped key is skipped");

        // Hold a reservation that fills acct-b's cap too: no key is usable.
        let held = budget.reserve_account("acct-b", "p", 2_000_001, 0).unwrap();
        let Err(error) = route.provider.stream(simple_req(), CancellationToken::new()).await else {
            panic!("a capped pool must not start");
        };
        assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains("budget for today is used up"), "{error}");
        assert_eq!((k1.calls(), k2.calls()), (0, 1), "no capped key was called");
        drop(held);
    }

    const ROLE_POOL_CONFIG: &str = r#"
        [providers.bulk]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen"
        accepts_images = true
        context_window = 64000
        max_tokens = 4000
        streams = 24
        [providers.yuca]
        base_url = "https://platform.yuca.example/v1"
        model = "deepseek-v4.1-flash"
        accepts_images = false
        context_window = 128000
        max_tokens = 8000
        streams = 32
        [providers.yuca.prices]
        input_cache_hit = 0.05
        input_cache_miss = 0.5
        output = 1.5
        [budget.yuca]
        target_dollars_per_day = 5.0
        cap_dollars_per_day = 10.0
        [roles.worker]
        provider = "bulk"
        model = "qwen"
        pool = [{ provider = "yuca", model = "deepseek-v4.1-flash" }]
        allow_budgeted = true
    "#;

    #[test]
    fn pool_routes_carry_capability_metadata_and_skip_a_capped_account() {
        let config = Config::parse(ROLE_POOL_CONFIG).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap();
        let routes = m.routes(ModelRole::Worker).unwrap();
        assert_eq!(names(&routes.main), ("bulk".into(), "qwen".into()));
        assert!(routes.main.accepts_images);
        assert_eq!((routes.main.context_window, routes.main.max_tokens), (64_000, 4_000));
        assert_eq!(routes.pool.len(), 1);
        let paid = &routes.pool[0];
        assert_eq!(names(paid), ("yuca".into(), "deepseek-v4.1-flash".into()));
        assert!(!paid.accepts_images, "yuca is text-only");
        assert_eq!((paid.context_window, paid.max_tokens), (128_000, 8_000));
        // Spend past the yuca cap: the paid route is excluded, the unbudgeted route remains.
        m.usage(
            UsageRole::Worker,
            "yuca",
            "deepseek-v4.1-flash",
            &Usage { output_tokens: 10_000_000, ..Usage::default() },
        );
        assert_eq!(m.spend_state("yuca"), SpendState::Capped);
        let routes = m.routes(ModelRole::Worker).unwrap();
        assert_eq!(names(&routes.main), ("bulk".into(), "qwen".into()));
        assert!(routes.pool.is_empty(), "a capped pooled route is not offered");

        // With the capped paid route as the primary and an unbudgeted pool route, the pool stays
        // usable: the uncapped route stands in as the effective primary.
        let flipped = ROLE_POOL_CONFIG
            .replace(
                "provider = \"bulk\"\n        model = \"qwen\"",
                "provider = \"yuca\"\n        model = \"deepseek-v4.1-flash\"",
            )
            .replace(
                "provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]",
                "provider = \"bulk\", model = \"qwen\" }]",
            );
        let config = Config::parse(&flipped).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap();
        m.usage(
            UsageRole::Worker,
            "yuca",
            "deepseek-v4.1-flash",
            &Usage { output_tokens: 10_000_000, ..Usage::default() },
        );
        assert_eq!(m.spend_state("yuca"), SpendState::Capped);
        let routes = m.routes(ModelRole::Worker).unwrap();
        assert_eq!(names(&routes.main), ("bulk".into(), "qwen".into()), "uncapped pool route takes over");
        assert!(routes.pool.is_empty());
    }

    #[test]
    fn master_uses_an_uncapped_pool_route_when_its_primary_is_capped() {
        let config_text = r#"
            [providers.yuca]
            base_url = "https://platform.yuca.example/v1"
            model = "paid-model"
            streams = 4
            [providers.yuca.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [budget.yuca]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            [providers.bulk]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            streams = 4
            [roles.master]
            provider = "yuca"
            model = "paid-model"
            pool = [{ provider = "bulk", model = "qwen" }]
            allow_budgeted = true
            [roles.worker]
            provider = "bulk"
            model = "qwen"
        "#;
        let config = Config::parse(config_text).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let m = ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap();
        assert_eq!(names(&m.routes(ModelRole::Master).unwrap().main), ("yuca".into(), "paid-model".into()));
        m.usage(UsageRole::Plan, "yuca", "paid-model", &Usage { output_tokens: 10_000_000, ..Usage::default() });
        assert_eq!(m.spend_state("yuca"), SpendState::Capped);
        let routes = m.routes(ModelRole::Master).unwrap();
        assert_eq!(
            names(&routes.main),
            ("bulk".into(), "qwen".into()),
            "a master also promotes its uncapped pool route instead of jumping to the worker model"
        );
        assert!(routes.pool.is_empty());
    }

    #[test]
    fn effective_capacity_is_min_of_streams_and_key_concurrency() {
        let config_text = r#"
            [providers.driftwood]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            streams = 10
            [providers.driftwood.limits]
            max_rps = 1000
            max_concurrency = 64
            [[providers.driftwood.keys]]
            id = "k1"
            api_key_env = "K1"
            streams = 10
            limits = { max_concurrency = 2 }
            [[providers.driftwood.keys]]
            id = "k2"
            api_key_env = "K2"
            streams = 6
            limits = { max_concurrency = 2 }
            [roles]
            worker = { provider = "driftwood", model = "qwen" }
        "#;
        let config = Config::parse(config_text).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let k1 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::from([
            (("driftwood".to_owned(), "k1".to_owned()), Arc::clone(&k1) as Arc<dyn Provider>),
            (("driftwood".to_owned(), "k2".to_owned()), Arc::clone(&k2) as Arc<dyn Provider>),
        ]);
        let m = ProviderModels::with_pool_clients(&config, &clients, &[], budget).unwrap();
        let pools: Vec<u32> = m.schedulers().into_iter().map(|s| s.total).collect();
        assert_eq!(pools, [4], "two keys capped at 2 concurrency each grant 4 streams, not 16");
        let route = m.routes(ModelRole::Worker).unwrap().main;
        assert_eq!(route.scheduler.snapshot().total, 4);
        assert_eq!(route.provider.load().capacity, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn account_rate_scope_shares_limiter_and_scheduler_across_providers() {
        let config_text = r#"
            [providers.pa]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            streams = 8
            rate_scope = "account"
            [providers.pa.limits]
            max_rps = 1000
            max_concurrency = 8
            [[providers.pa.keys]]
            id = "k1"
            api_key_env = "K1"
            billing_account = "shared"
            [providers.pb]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            streams = 8
            rate_scope = "account"
            [providers.pb.limits]
            max_rps = 1000
            max_concurrency = 8
            [[providers.pb.keys]]
            id = "k1"
            api_key_env = "K1"
            billing_account = "shared"
            [roles]
            worker = { provider = "pa", model = "qwen", pool = [{ provider = "pb", model = "qwen" }] }
        "#;
        let config = Config::parse(config_text).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let ka = KeyClient::new(vec![Reply::Events(ok_events())]);
        let kb = KeyClient::new(vec![Reply::Events(ok_events())]);
        let clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::from([
            (("pa".to_owned(), "k1".to_owned()), Arc::clone(&ka) as Arc<dyn Provider>),
            (("pb".to_owned(), "k1".to_owned()), Arc::clone(&kb) as Arc<dyn Provider>),
        ]);
        let m = ProviderModels::with_pool_clients(&config, &clients, &[], budget).unwrap();
        let routes = m.routes(ModelRole::Worker).unwrap();
        let pb = &routes.pool[0];
        assert!(Arc::ptr_eq(&routes.main.scheduler, &pb.scheduler), "one billing account, one scheduler");
        assert!(!Arc::ptr_eq(&routes.main.breaker, &pb.breaker), "model health stays per provider/model");
        assert_eq!(m.schedulers().len(), 1);
        assert_eq!(m.limiters().len(), 1);
        assert_eq!(m.schedulers()[0].total, 8, "shared scheduler keeps the shared account's streams");
        assert_eq!(routes.main.provider.load().capacity, 8);
    }

    #[tokio::test(start_paused = true)]
    async fn account_scope_pool_deduplicates_shared_limiter_counts() {
        let config = POOL_CONFIG.replace(
            "        streams = 10\n        [providers.driftwood.limits]",
            "        streams = 10\n        rate_scope = \"account\"\n        [providers.driftwood.limits]",
        );
        let k1 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let (m, _) = pool_models(&config, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        let _: Vec<_> = stream.collect().await;
        let load = route.provider.load();
        assert_eq!(load.requests, 1, "one shared limiter's start counted once, not once per key");
        assert_eq!(load.capacity, 64, "the shared limiter's concurrency is not multiplied by keys");
    }

    #[tokio::test(start_paused = true)]
    async fn pool_load_does_not_double_count_queued_requests() {
        let config_text = r#"
            [providers.driftwood]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            streams = 4
            [providers.driftwood.limits]
            max_rps = 1
            burst = 1
            max_concurrency = 1
            [[providers.driftwood.keys]]
            id = "k1"
            api_key_env = "K1"
            streams = 4
            [roles]
            worker = { provider = "driftwood", model = "qwen" }
        "#;
        let config = Config::parse(config_text).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let (tx, rx) = futures::channel::mpsc::unbounded();
        tx.unbounded_send(Ok(StreamEvent::TextDelta { text: "hi".into() })).unwrap();
        let k1 = KeyClient::new(vec![Reply::Held(rx), Reply::Events(ok_events())]);
        let clients: BTreeMap<(String, String), Arc<dyn Provider>> =
            BTreeMap::from([(("driftwood".to_owned(), "k1".to_owned()), Arc::clone(&k1) as Arc<dyn Provider>)]);
        let m = ProviderModels::with_pool_clients(&config, &clients, &[], budget).unwrap();
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let first = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        let mut second = Box::pin(route.provider.stream(simple_req(), CancellationToken::new()));
        assert!(tokio::time::timeout(Duration::from_millis(10), second.as_mut()).await.is_err());
        let load = route.provider.load();
        assert_eq!((load.in_use, load.queued), (1, 1), "one streaming request, one queued; not two in use");
        drop(second);
        drop(first);
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn pool_select_counts_each_request_once_across_streaming_and_queued_phases() {
        let k1 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let k2 = KeyClient::new(vec![Reply::Events(ok_events())]);
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
        // k1 has 2 streaming assignments (its limiter would add 2 again); k2 has 3 queued
        // assignments and no permit yet. Counting each request once: k1 load 2 < k2 load 3.
        pool.slots[0].in_flight.store(2, Ordering::SeqCst);
        pool.slots[1].in_flight.store(3, Ordering::SeqCst);
        pool.cursor.store(1, Ordering::Relaxed);
        assert_eq!(pool.select(None), Some(0), "streaming key wins over the queued key when both are counted once");
    }

    /// One start every ten seconds per key, two at once.
    fn slow_pool_config() -> String {
        POOL_CONFIG.replace("max_rps = 1000", "max_rps = 0.1\n        min_rps = 0.02\n        burst = 2")
    }

    fn answers(n: usize) -> Vec<Reply> {
        (0..n).map(|_| Reply::Events(ok_events())).collect()
    }

    /// Runs one request to its end, for `caller`'s session.
    async fn ask(pool: &Arc<PooledProvider>, caller: &Arc<Caller>) {
        let request = pool.stream(simple_req(), CancellationToken::new());
        let stream = andaime_provider::on_behalf_of(Arc::clone(caller), request).await.unwrap();
        let _: Vec<_> = stream.collect().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_stays_on_its_key_until_another_is_clearly_sooner() {
        let (k1, k2) = (KeyClient::new(answers(8)), KeyClient::new(answers(8)));
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
        let (one, two) = (Caller::new("builder-01"), Caller::new("builder-02"));
        for _ in 0..3 {
            ask(&pool, &one).await;
            ask(&pool, &two).await;
        }
        assert_eq!((k1.calls(), k2.calls()), (3, 3), "two sessions, a key each");
        assert_eq!((one.key("driftwood").as_deref(), two.key("driftwood").as_deref()), (Some("k1"), Some("k2")));
        // More load on its key is no reason to move, a pause is.
        pool.slots[0].in_flight.store(5, Ordering::SeqCst);
        ask(&pool, &one).await;
        assert_eq!((k1.calls(), k2.calls()), (4, 3));
        pool.slots[0].limiter.on_rate_limited(Some(Duration::from_secs(1)));
        ask(&pool, &one).await;
        assert_eq!((k1.calls(), k2.calls()), (4, 4), "its key is paused");
        assert_eq!(one.key("driftwood").as_deref(), Some("k2"), "and now it stays on the other");

        // Paced keys: the second start of a burst is free, the next one is ten seconds away.
        let (k1, k2) = (KeyClient::new(answers(8)), KeyClient::new(answers(8)));
        let (m, _) = pool_models(&slow_pool_config(), &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
        let started = tokio::time::Instant::now();
        let one = Caller::new("builder-01");
        for _ in 0..3 {
            ask(&pool, &one).await;
        }
        assert_eq!((k1.calls(), k2.calls()), (2, 1), "ten seconds later than the other key: it moves");
        assert_eq!(started.elapsed(), Duration::ZERO);
        ask(&pool, &one).await;
        assert_eq!((k1.calls(), k2.calls()), (2, 2));
        // Both keys are dry now, and the one it is on is as soon as the other.
        ask(&pool, &one).await;
        assert_eq!((k1.calls(), k2.calls()), (2, 3));
        assert!(started.elapsed() >= Duration::from_millis(9990), "{:?}", started.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_request_frees_its_session_from_the_key() {
        let busy = ProviderError::Status { status: 503, message: "busy".into(), retry_after: None };
        let silent = ProviderError::IdleTimeout(Duration::from_secs(120));
        let k1 = KeyClient::new(vec![Reply::Events(ok_events()), Reply::Error(busy), Reply::Error(silent)]);
        let k2 = KeyClient::new(answers(2));
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
        let caller = Caller::new("builder-01");
        ask(&pool, &caller).await;
        ask(&pool, &caller).await;
        assert_eq!((k1.calls(), k2.calls()), (2, 1), "the retry went to the key with fewer requests");
        // A failure that goes back to the session leaves its next request free too.
        caller.set_key("driftwood", Some("k1"));
        let request = pool.stream(simple_req(), CancellationToken::new());
        let error = andaime_provider::on_behalf_of(Arc::clone(&caller), request).await.err();
        assert!(matches!(error, Some(ProviderError::IdleTimeout(_))), "{error:?}");
        assert_eq!(caller.key("driftwood"), None);
    }

    /// A stream that comes once the test says so.
    struct Later(CancellationToken);

    struct Held;

    impl andaime_provider::SlotGuard for Held {}

    #[async_trait]
    impl SlotSource for Later {
        async fn acquire(&self, _: &CancellationToken) -> Option<Box<dyn andaime_provider::SlotGuard>> {
            self.0.cancelled().await;
            Some(Box::new(Held))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pool_request_takes_its_stream_before_a_key() {
        let k1 = KeyClient::new(answers(1));
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let free = CancellationToken::new();
        let source: Arc<dyn SlotSource> = Arc::new(Later(free.clone()));
        let mut waiting =
            Box::pin(route.provider.stream_with_slot(simple_req(), CancellationToken::new(), Some(source)));
        assert!(tokio::time::timeout(Duration::from_secs(60), waiting.as_mut()).await.is_err());
        let key = &m.key_statuses()[0];
        assert_eq!((key.in_use, key.limiter.in_use, key.limiter.requests), (0, 0, 0), "nothing is held or spent");
        free.cancel();
        drop(waiting.await.unwrap());
        assert_eq!(k1.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pool_reports_its_soonest_start_and_its_pace() {
        let (k1, k2) = (KeyClient::new(answers(4)), KeyClient::new(answers(4)));
        let (m, _) = pool_models(&slow_pool_config(), &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        assert_eq!(route.provider.pace("qwen"), None, "nothing measured yet");
        for _ in 0..3 {
            let stream = pool.stream(simple_req(), CancellationToken::new()).await.unwrap();
            let _: Vec<_> = stream.collect().await;
        }
        assert_eq!(route.provider.load().start_wait_ms, 0, "one key has a start left");
        assert_eq!(route.provider.pace("qwen"), Some(Duration::ZERO), "answered at once");
        let stream = pool.stream(simple_req(), CancellationToken::new()).await.unwrap();
        let _: Vec<_> = stream.collect().await;
        let wait = route.provider.load().start_wait_ms;
        assert!((9990..=10_010).contains(&wait), "both keys are dry: {wait}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_rate_limits_on_a_key_is_logged_once() {
        let refused = || {
            Reply::Error(ProviderError::Status {
                status: 429,
                message: "slow down".into(),
                retry_after: Some(Duration::from_secs(1)),
            })
        };
        let k1 = KeyClient::new(vec![refused(), refused(), refused(), Reply::Events(ok_events())]);
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1))]);
        let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
        ask(&pool, &Caller::new("builder-01")).await;
        let slot = &pool.slots[0];
        assert_eq!(slot.limited_log.lock().unwrap().1, 2, "the first was logged, the next two only counted");
        assert_eq!(slot.rate_limit_to_log(), None);
        tokio::time::advance(RATE_LIMIT_LOG_EVERY).await;
        assert_eq!(slot.rate_limit_to_log(), Some(3), "the next line says how many it stands for");
        assert_eq!(slot.rate_limit_to_log(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn quarantined_key_does_not_hide_a_paused_eligible_key() {
        let k1 = KeyClient::new(vec![Reply::Error(ProviderError::Status {
            status: 401,
            message: "bad key".into(),
            retry_after: None,
        })]);
        let limited = || {
            Reply::Error(ProviderError::Status {
                status: 429,
                message: "slow down".into(),
                retry_after: Some(Duration::from_secs(30)),
            })
        };
        let k2 = KeyClient::new(vec![limited(), limited(), limited(), limited()]);
        let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let error = route.provider.stream(simple_req(), CancellationToken::new()).await.err().unwrap();
        assert_eq!(error.status(), Some(429));
        let statuses = m.key_statuses();
        assert!(statuses.iter().find(|s| s.id == "k1").unwrap().quarantined);
        let load = route.provider.load();
        assert!(load.paused_ms > 0, "the only eligible key is paused; a quarantined key must not hide it");
    }
}
