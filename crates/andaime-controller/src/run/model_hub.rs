//! [`ModelHub`]: the providers' accounts, one for the whole controller.
//!
//! An account's limits, its money and what it has shown it can take do not depend on which project
//! asks. So the controller builds everything that belongs to an account once, at its start: each
//! provider's client behind its account's limiter ([`LimitedProvider`]), one scheduler pool per
//! account, one circuit breaker per provider and model (which also keeps how much of a prompt the
//! model was given whole), the state of every key, and the one [`Budget`].
//!
//! A run [joins](ModelHub::join) the hub and gets [`ProviderModels`]: its own roles over the shared
//! accounts, on its project's [`Share`]. Where several projects wait for the same account, its
//! scheduler and its limiter let them take turns by that share.

use super::budget::{Budget, SystemClock};
use super::models::{
    BudgetedProvider, KeyStatus, MAX_ATTEMPTS, ModelsError, PRIORITY_AGE, PooledProvider, ProviderModels,
    breaker_config,
};
use super::tie::Tie;
use super::unpaid::{Paying, Purse};
use super::{ModelRole, SpendState};
use crate::config::{Config, Env, RateScope, ResolvedKey, RolesSection};
use crate::pictures::{Pictures, ShowPictures};
use andaime_agent::{Breaker, BreakerSnapshot, Scheduler, SchedulerSnapshot, ShareUse};
use andaime_provider::{
    Lane, LimitedProvider, Limiter, OpenAiClient, OpenAiConfig, Provider, ProviderError, Secret, Share, UsageSink,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// One provider, ready to route to.
pub(super) struct Entry {
    pub(super) provider: Arc<dyn Provider>,
    /// Its scheduler pool: its account (legacy) or, for an explicit key pool, its own id.
    pub(super) pool: String,
    pub(super) accepts_images: bool,
    pub(super) context_window: u32,
    pub(super) max_tokens: u32,
}

/// The providers' accounts, as every project's run uses them (see the module's docs).
pub struct ModelHub {
    providers: BTreeMap<String, Entry>,
    /// Providers that could not be built, and why.
    failed: BTreeMap<String, ProviderError>,
    /// By account (legacy) or provider id (explicit key pools).
    schedulers: BTreeMap<String, Arc<Scheduler>>,
    /// By limiter name (account, `provider/key` or shared billing account).
    limiters: BTreeMap<String, Arc<Limiter>>,
    /// The explicit key pools, by provider id, for the panel's key rows.
    pub(super) key_pools: BTreeMap<String, Arc<PooledProvider>>,
    /// Breakers by `(provider id, model)`: one model's failures do not suppress another model
    /// of the same provider.
    breakers: Mutex<BTreeMap<(String, String), Arc<Breaker>>>,
    budget: Arc<Budget>,
    /// Whether the providers without a key pool pay.
    purses: Vec<Arc<Purse>>,
    /// Pools with a provider in the control lane: they always keep a stream for control turns.
    control_lane: BTreeSet<String>,
    /// How many runs have a control role on each pool: it keeps one while there is any.
    control_runs: Mutex<BTreeMap<String, u32>>,
}

impl std::fmt::Debug for ModelHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelHub")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .field("accounts", &self.schedulers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl ModelHub {
    /// Builds an OpenAI-compatible client for every provider whose endpoint and key are set
    /// (keys come from `env` by variable name and are never logged). A provider without them
    /// is left out with a warning: the roles that need it are not configured until it has them.
    /// For an explicit key pool, unusable keys are skipped with a warning; the provider is left
    /// out only when none of its keys is usable. A provider whose client cannot be built (a
    /// malformed endpoint, a key a header cannot carry) is left out too, and only a project whose
    /// roles name it cannot start.
    ///
    /// `limiters` are the limiters the controller already made (one per account, or per key /
    /// billing account for explicit pools); a missing one gets a new one.
    ///
    /// # Errors
    /// An account's limits are invalid.
    pub fn new(
        config: &Config,
        env: &Env,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Arc<Self>, ModelsError> {
        let mut failed = BTreeMap::new();
        let mut clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::new();
        let pictures = Pictures::new(&config.controller.data_dir);
        let sending = |client: OpenAiClient| -> Arc<dyn Provider> {
            Arc::new(ShowPictures::new(Arc::new(client), pictures.clone()))
        };
        for (id, p) in &config.providers {
            if p.keys.is_empty() {
                let Some(base_url) = p.base_url(env) else {
                    tracing::warn!(provider = %id, "the provider has no endpoint: its roles wait until it has one");
                    continue;
                };
                let key = p.api_key_env.as_deref().map(|name| (name, env.get(name)));
                if let Some((name, None)) = key {
                    tracing::warn!(provider = %id, variable = %name, "the provider's key variable is unset: its roles wait until it is set");
                    continue;
                }
                let api_key = key.and_then(|(_, value)| value).map(Secret::new);
                match OpenAiClient::new(OpenAiConfig { api_key, ..OpenAiConfig::new(id.clone(), base_url) }) {
                    Ok(client) => {
                        clients.insert((id.clone(), "default".to_owned()), sending(client));
                    }
                    Err(source) => {
                        tracing::warn!(provider = %id, error = %source, "the provider cannot be built: a project whose roles name it cannot start");
                        failed.insert(id.clone(), source);
                    }
                }
                continue;
            }
            let mut usable = 0usize;
            for key in p.resolved_keys(id) {
                if !key.enabled {
                    tracing::debug!(provider = %id, key = %key.id, "provider key is disabled: skipped");
                    continue;
                }
                let Some(base_url) = key.base_url(env) else {
                    tracing::warn!(provider = %id, key = %key.id, "the provider key has no endpoint: skipped");
                    continue;
                };
                let Some(name) = key.api_key_env.as_deref() else {
                    tracing::warn!(provider = %id, key = %key.id, "the provider key names no api_key_env: skipped");
                    continue;
                };
                let Some(value) = env.get(name) else {
                    tracing::warn!(provider = %id, key = %key.id, variable = %name, "the provider key's variable is unset: skipped");
                    continue;
                };
                let api_key = Some(Secret::new(value));
                let client = match OpenAiClient::new(OpenAiConfig {
                    api_key,
                    ..OpenAiConfig::new(id.clone(), base_url)
                }) {
                    Ok(client) => client,
                    Err(error) => {
                        tracing::warn!(provider = %id, key = %key.id, error = %error, "the provider key could not be built: skipped");
                        continue;
                    }
                };
                clients.insert((id.clone(), key.id.clone()), sending(client));
                usable += 1;
            }
            if usable == 0 {
                tracing::warn!(provider = %id, "the provider has no usable key: its roles wait until one is set");
            }
        }
        Self::build(config, &clients, failed, limiters, budget)
    }

    /// As [`new`](Self::new), with the usage counted in memory only: for tests.
    ///
    /// # Errors
    /// As [`new`](Self::new).
    pub fn in_memory(config: &Config, env: &Env) -> Result<Arc<Self>, ModelsError> {
        Self::new(config, env, &[], Arc::new(Budget::new(config, env, Arc::new(SystemClock))))
    }

    /// As [`new`](Self::new), with the providers' clients given: each legacy provider's client is
    /// wrapped in its account's limiter and, for a budgeted account, in a [`BudgetedProvider`];
    /// explicit key pools are built from the clients keyed by `(provider, key id)`. Providers of
    /// `config` without a client are left out. For tests and for clients other than the OpenAI one.
    ///
    /// # Errors
    /// An account's limits are invalid.
    pub fn with_clients(
        config: &Config,
        clients: BTreeMap<String, Arc<dyn Provider>>,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Arc<Self>, ModelsError> {
        let mut pool_clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::new();
        for (id, client) in clients {
            let Some(p) = config.providers.get(&id) else {
                tracing::warn!(provider = %id, "a client for a provider the configuration does not name is ignored");
                continue;
            };
            if p.keys.is_empty() {
                pool_clients.insert((id, "default".to_owned()), client);
            } else {
                for key in p.resolved_keys(&id) {
                    if key.enabled {
                        pool_clients.insert((id.clone(), key.id), Arc::clone(&client));
                    }
                }
            }
        }
        Self::with_pool_clients(config, &pool_clients, limiters, budget)
    }

    /// As [`with_clients`](Self::with_clients), from per-key clients keyed by `(provider id, key
    /// id)`. Legacy providers use the synthesized key id `"default"`.
    ///
    /// # Errors
    /// An account's or key's limits are invalid.
    pub fn with_pool_clients(
        config: &Config,
        clients: &BTreeMap<(String, String), Arc<dyn Provider>>,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Arc<Self>, ModelsError> {
        Self::build(config, clients, BTreeMap::new(), limiters, budget)
    }

    fn build(
        config: &Config,
        clients: &BTreeMap<(String, String), Arc<dyn Provider>>,
        failed: BTreeMap<String, ProviderError>,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Result<Arc<Self>, ModelsError> {
        let mut by_account: BTreeMap<String, Arc<Limiter>> =
            limiters.iter().map(|l| (l.account().to_owned(), Arc::clone(l))).collect();
        let mut schedulers: BTreeMap<String, Arc<Scheduler>> = BTreeMap::new();
        let mut providers = BTreeMap::new();
        let mut key_pools = BTreeMap::new();
        let mut control_lane = BTreeSet::new();
        let mut purses = Vec::new();
        let mut breakers: BTreeMap<(String, String), Arc<Breaker>> = BTreeMap::new();
        for (id, p) in &config.providers {
            let mut seed_breaker = |model: &str| {
                if !model.is_empty() {
                    breakers
                        .entry((id.clone(), model.to_owned()))
                        .or_insert_with(|| Arc::new(Breaker::new(id.clone(), breaker_config())));
                }
            };
            if p.keys.is_empty() {
                let Some(client) = clients.get(&(id.clone(), "default".to_owned())).cloned() else { continue };
                let account = p.account_id(id).to_owned();
                let limiter = if let Some(l) = by_account.get(&account) {
                    Arc::clone(l)
                } else {
                    let l = Limiter::new(account.clone(), p.limits.clone())
                        .map_err(|source| ModelsError::Limits { account: account.clone(), source })?;
                    by_account.insert(account.clone(), Arc::clone(&l));
                    l
                };
                // The scheduler pool never grants more streams than the limiter's concurrency:
                // effective capacity is the smaller of the two.
                let streams = p.streams.min(p.limits.max_concurrency.max(1));
                schedulers
                    .entry(account.clone())
                    .or_insert_with(|| Scheduler::new(account.clone(), streams, PRIORITY_AGE));
                if p.lane == Lane::Control {
                    control_lane.insert(account.clone());
                }
                let purse = Purse::new(id, None, &budget);
                purses.push(Arc::clone(&purse));
                let client = Arc::new(Paying { inner: client, purse });
                let limited = LimitedProvider::new(client, limiter, p.lane, MAX_ATTEMPTS)
                    .with_usage_sink(Arc::clone(&budget) as Arc<dyn UsageSink>);
                let provider: Arc<dyn Provider> = if budget.is_budgeted(id) {
                    Arc::new(BudgetedProvider {
                        inner: Arc::new(limited),
                        budget: Arc::clone(&budget),
                        max_tokens: p.max_tokens,
                    })
                } else {
                    Arc::new(limited)
                };
                seed_breaker(&p.model);
                providers.insert(
                    id.clone(),
                    Entry {
                        provider,
                        pool: account,
                        accepts_images: p.accepts_images,
                        context_window: p.context_window,
                        max_tokens: p.max_tokens,
                    },
                );
                continue;
            }
            let scope = p.rate_scope;
            let mut keys: Vec<(ResolvedKey, Arc<dyn Provider>, Arc<Limiter>)> = Vec::new();
            for key in p.resolved_keys(id) {
                if !key.enabled {
                    continue;
                }
                let Some(client) = clients.get(&(id.clone(), key.id.clone())).cloned() else { continue };
                let limiter_name = key.limiter_name(scope);
                let limiter = if let Some(l) = by_account.get(&limiter_name) {
                    Arc::clone(l)
                } else {
                    let l = Limiter::new(limiter_name.clone(), key.limits.clone())
                        .map_err(|source| ModelsError::Limits { account: limiter_name.clone(), source })?;
                    by_account.insert(limiter_name, Arc::clone(&l));
                    l
                };
                keys.push((key, client, limiter));
            }
            if keys.is_empty() {
                continue;
            }
            // Effective pool streams: each key's streams capped by its limiter's concurrency,
            // with keys sharing one limiter sharing that cap rather than multiplying it.
            let mut groups: BTreeMap<String, (u32, Arc<Limiter>)> = BTreeMap::new();
            for (key, _, limiter) in &keys {
                let name = key.limiter_name(scope);
                let entry = groups.entry(name).or_insert((0, Arc::clone(limiter)));
                entry.0 = entry.0.saturating_add(key.streams);
            }
            let total_streams: u32 =
                groups.values().map(|(streams, limiter)| (*streams).min(limiter.limits().max_concurrency.max(1))).sum();
            let pool = Arc::new(PooledProvider::new(
                id.clone(),
                p.lane,
                keys,
                Arc::clone(&budget),
                p.max_tokens,
                MAX_ATTEMPTS,
            ));
            // Under rate_scope = "account" the keys share one billing account's limiter, so
            // providers billing the same account share its scheduler pool too. Per-key pools
            // keep one scheduler per provider.
            let scheduler_name = if scope == RateScope::Account && groups.len() == 1 {
                groups.keys().next().cloned().unwrap_or_else(|| id.clone())
            } else {
                id.clone()
            };
            if let Some(existing) = schedulers.get(&scheduler_name) {
                let current = existing.snapshot().total;
                if current != total_streams {
                    existing.set_streams(current.min(total_streams).max(1));
                }
            } else {
                let created = Scheduler::new(scheduler_name.clone(), total_streams.max(1), PRIORITY_AGE);
                schedulers.insert(scheduler_name.clone(), created);
            }
            if p.lane == Lane::Control {
                control_lane.insert(scheduler_name.clone());
            }
            seed_breaker(&p.model);
            providers.insert(
                id.clone(),
                Entry {
                    provider: Arc::clone(&pool) as Arc<dyn Provider>,
                    pool: scheduler_name,
                    accepts_images: p.accepts_images,
                    context_window: p.context_window,
                    max_tokens: p.max_tokens,
                },
            );
            key_pools.insert(id.clone(), pool);
        }
        let hub = Self {
            providers,
            failed,
            schedulers,
            limiters: by_account,
            key_pools,
            breakers: Mutex::new(breakers),
            budget,
            purses,
            control_lane,
            control_runs: Mutex::default(),
        };
        for pool in &hub.control_lane {
            hub.keep_for_control(pool, 0);
        }
        Ok(Arc::new(hub))
    }

    /// The models of a run that starts: `roles` are its project's, `share` how it stands beside the
    /// other projects, and `tie` the only servers it may use. While it runs, the pools of its control roles keep a stream for control
    /// turns. Keys an account refused are tried again, as after a restart: the owner may have put
    /// them right since.
    ///
    /// # Errors
    /// One of `roles` names a provider that could not be built. No other project minds.
    pub fn join(
        self: &Arc<Self>,
        roles: &RolesSection,
        share: Share,
        tie: &Tie,
    ) -> Result<ProviderModels, ModelsError> {
        let named = named_providers(roles, &EVERY_ROLE);
        if let Some((provider, source)) = self.failed.iter().find(|(id, _)| named.contains(id.as_str())) {
            return Err(ModelsError::Provider { provider: provider.clone(), source: source.clone() });
        }
        for pool in self.key_pools.values() {
            pool.retry_refused_keys();
        }
        self.purses.iter().for_each(|purse| purse.try_again());
        Ok(ProviderModels::over(self, roles, share, tie, Some(ControlReserve::new(self, roles))))
    }

    /// `roles` over the hub, to look at: which can run now, and on what. Not for a run, which
    /// [joins](Self::join).
    #[must_use]
    pub fn view(self: &Arc<Self>, roles: &RolesSection) -> ProviderModels {
        ProviderModels::over(self, roles, Share::default(), &Tie::default(), None)
    }

    /// The first provider that could not be built, if any.
    pub(super) fn first_failure(&self) -> Option<ModelsError> {
        let (provider, source) = self.failed.first_key_value()?;
        Some(ModelsError::Provider { provider: provider.clone(), source: source.clone() })
    }

    pub(super) fn entry(&self, provider: &str) -> Option<&Entry> {
        self.providers.get(provider)
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = (&str, &Entry)> {
        self.providers.iter().map(|(id, e)| (id.as_str(), e))
    }

    /// Every scheduler pool, for turns of no project.
    pub(super) fn pools(&self) -> impl Iterator<Item = &Arc<Scheduler>> {
        self.schedulers.values()
    }

    fn breakers_by_model(&self) -> MutexGuard<'_, BTreeMap<(String, String), Arc<Breaker>>> {
        self.breakers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn breaker(&self, provider: &str, model: &str) -> Arc<Breaker> {
        Arc::clone(
            self.breakers_by_model()
                .entry((provider.to_owned(), model.to_owned()))
                .or_insert_with(|| Arc::new(Breaker::new(provider, breaker_config()))),
        )
    }

    /// The budgets, for the balance loop and the panel.
    #[must_use]
    pub fn budget(&self) -> &Arc<Budget> {
        &self.budget
    }

    /// Where `provider`'s day stands; [`SpendState::Normal`] without a budget.
    #[must_use]
    pub fn spend_state(&self, provider: &str) -> SpendState {
        self.budget.state(provider)
    }

    /// Every scheduler pool now, by account, with the waiting turns of every project.
    #[must_use]
    pub fn schedulers(&self) -> Vec<SchedulerSnapshot> {
        self.schedulers.values().map(|s| s.snapshot_all()).collect()
    }

    /// What each project has of each scheduler pool now, by pool name; only pools in use.
    #[must_use]
    pub fn shares(&self) -> Vec<(String, ShareUse)> {
        self.schedulers.iter().flat_map(|(pool, s)| s.shares().into_iter().map(|used| (pool.clone(), used))).collect()
    }

    /// Every provider's breakers now.
    #[must_use]
    pub fn breakers(&self) -> Vec<BreakerSnapshot> {
        self.breakers_by_model().values().map(|b| b.snapshot()).collect()
    }

    /// The accounts' limiters, by limiter name (account, `provider/key` or shared billing account).
    #[must_use]
    pub fn limiters(&self) -> Vec<Arc<Limiter>> {
        self.limiters.values().cloned().collect()
    }

    /// Every explicit key slot's health and limiter now, for the panel.
    #[must_use]
    pub fn key_statuses(&self) -> Vec<KeyStatus> {
        self.key_pools.values().flat_map(|p| p.statuses()).collect()
    }

    /// Sets what `pool` keeps for control turns while `runs` runs have a control role on it: one
    /// stream, so that a burst of planners or workers cannot occupy the last one an audit or an
    /// overseer needs.
    fn keep_for_control(&self, pool: &str, runs: u32) {
        if let Some(scheduler) = self.schedulers.get(pool) {
            scheduler.set_control_reserve(u32::from(runs > 0 || self.control_lane.contains(pool)));
        }
    }

    /// Counts a run more or less on `pool`.
    fn count_control_run(&self, pool: &str, starts: bool) {
        // The pool is set under the lock, so that the last word is the last count's.
        let mut runs = self.control_runs.lock().unwrap_or_else(PoisonError::into_inner);
        let n = runs.entry(pool.to_owned()).or_default();
        *n = if starts { n.saturating_add(1) } else { n.saturating_sub(1) };
        self.keep_for_control(pool, *n);
    }
}

/// A run's reason for the pools of its control roles to keep a stream for control turns. It ends
/// when this is dropped.
pub(super) struct ControlReserve {
    hub: Arc<ModelHub>,
    pools: BTreeSet<String>,
}

impl ControlReserve {
    fn new(hub: &Arc<ModelHub>, roles: &RolesSection) -> Self {
        let named = named_providers(roles, &CONTROL_ROLES);
        let pools: BTreeSet<String> = named.iter().filter_map(|id| Some(hub.entry(id)?.pool.clone())).collect();
        for pool in &pools {
            hub.count_control_run(pool, true);
        }
        Self { hub: Arc::clone(hub), pools }
    }
}

impl Drop for ControlReserve {
    fn drop(&mut self) {
        for pool in &self.pools {
            self.hub.count_control_run(pool, false);
        }
    }
}

const CONTROL_ROLES: [ModelRole; 6] = [
    ModelRole::Overseer,
    ModelRole::Desk,
    ModelRole::Master,
    ModelRole::Planner,
    ModelRole::Audit,
    ModelRole::Watchdog,
];

const EVERY_ROLE: [ModelRole; 7] = [
    ModelRole::Overseer,
    ModelRole::Desk,
    ModelRole::Master,
    ModelRole::Planner,
    ModelRole::Audit,
    ModelRole::Watchdog,
    ModelRole::Worker,
];

/// The providers of every main, fallback, rescue and pool route of `which` roles.
fn named_providers<'a>(roles: &'a RolesSection, which: &[ModelRole]) -> BTreeSet<&'a str> {
    let sections = which.iter().filter_map(|role| roles.get(*role));
    sections
        .flat_map(|r| {
            let more = r.fallback.iter().chain(&r.rescue).chain(&r.pool);
            std::iter::once(r.provider.as_str()).chain(more.map(|m| m.provider.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests;
