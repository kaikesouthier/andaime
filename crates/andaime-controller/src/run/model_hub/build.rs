//! How the hub is built, once at the controller's start: each account's clients, limiters, pools and breakers.

use super::{Entry, ModelHub};
use crate::config::{Config, Env, ProviderSection, RateScope, ResolvedKey};
use crate::pictures::{Pictures, ShowPictures};
use crate::run::budget::{Budget, SystemClock};
use crate::run::models::{BudgetedProvider, MAX_ATTEMPTS, ModelsError, PRIORITY_AGE, PooledProvider, breaker_config};
use crate::run::unpaid::{Paying, Purse};
use andaime_agent::{Breaker, Scheduler};
use andaime_provider::{
    Lane, LimitedProvider, Limiter, Limits, OpenAiClient, OpenAiConfig, Provider, ProviderError, Secret, UsageSink,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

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
    /// An account's limits are invalid, or a provider's built keys disagree on reasoning
    /// pass-back.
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
                match OpenAiClient::new(openai_config(id, base_url, api_key, p)) {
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
                let client = match OpenAiClient::new(openai_config(id, base_url, api_key, p)) {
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
    /// An account's limits are invalid, or a provider's built keys disagree on reasoning
    /// pass-back.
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
    /// An account's or key's limits are invalid, or a provider's built keys disagree on
    /// reasoning pass-back.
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
        let mut parts = Parts::new(clients, limiters, budget);
        for (id, p) in &config.providers {
            if p.keys.is_empty() {
                parts.add_single(id, p)?;
            } else {
                parts.add_key_pool(id, p)?;
            }
        }
        let hub = parts.into_hub(failed);
        for pool in &hub.control_lane {
            hub.keep_for_control(pool, 0);
        }
        Ok(Arc::new(hub))
    }
}

/// The OpenAI client configuration for one provider (or key): `api_key` and the endpoint are
/// resolved from its environment, `send_reasoning` from the provider and its endpoint.
fn openai_config(id: &str, base_url: String, api_key: Option<Secret>, p: &ProviderSection) -> OpenAiConfig {
    let send_reasoning = p.sends_reasoning(&base_url);
    OpenAiConfig { api_key, send_reasoning, ..OpenAiConfig::new(id, base_url) }
}

/// A key of a pool, with its client and the limiter it goes through.
type PoolKey = (ResolvedKey, Arc<dyn Provider>, Arc<Limiter>);

/// What the hub is made of, while one provider after the other is added.
struct Parts<'a> {
    clients: &'a BTreeMap<(String, String), Arc<dyn Provider>>,
    budget: Arc<Budget>,
    providers: BTreeMap<String, Entry>,
    schedulers: BTreeMap<String, Arc<Scheduler>>,
    limiters: BTreeMap<String, Arc<Limiter>>,
    key_pools: BTreeMap<String, Arc<PooledProvider>>,
    breakers: BTreeMap<(String, String), Arc<Breaker>>,
    purses: Vec<Arc<Purse>>,
    control_lane: BTreeSet<String>,
}

impl<'a> Parts<'a> {
    fn new(
        clients: &'a BTreeMap<(String, String), Arc<dyn Provider>>,
        limiters: &[Arc<Limiter>],
        budget: Arc<Budget>,
    ) -> Self {
        Self {
            clients,
            budget,
            providers: BTreeMap::new(),
            schedulers: BTreeMap::new(),
            limiters: limiters.iter().map(|l| (l.account().to_owned(), Arc::clone(l))).collect(),
            key_pools: BTreeMap::new(),
            breakers: BTreeMap::new(),
            purses: Vec::new(),
            control_lane: BTreeSet::new(),
        }
    }

    fn into_hub(self, failed: BTreeMap<String, ProviderError>) -> ModelHub {
        ModelHub {
            providers: self.providers,
            failed,
            schedulers: self.schedulers,
            limiters: self.limiters,
            key_pools: self.key_pools,
            breakers: Mutex::new(self.breakers),
            budget: self.budget,
            purses: self.purses,
            control_lane: self.control_lane,
            control_runs: Mutex::default(),
        }
    }

    /// Adds a provider without keys of its own, unless it has no client.
    fn add_single(&mut self, id: &str, p: &ProviderSection) -> Result<(), ModelsError> {
        let Some(client) = self.client(id, "default") else { return Ok(()) };
        let account = p.account_id(id).to_owned();
        let limiter = self.limiter(&account, &p.limits)?;
        // The scheduler pool never grants more streams than the limiter's concurrency:
        // effective capacity is the smaller of the two.
        let streams = p.streams.min(p.limits.max_concurrency.max(1));
        self.schedulers
            .entry(account.clone())
            .or_insert_with(|| Scheduler::new(account.clone(), streams, PRIORITY_AGE));
        let provider = self.within_limits(id, p, client, limiter);
        self.add(id, p, provider, account);
        Ok(())
    }

    /// Adds a provider with keys, unless none of them has a client.
    fn add_key_pool(&mut self, id: &str, p: &ProviderSection) -> Result<(), ModelsError> {
        let keys = self.pool_keys(id, p)?;
        if keys.is_empty() {
            return Ok(());
        }
        let (scheduler, streams) = pool_streams(id, p.rate_scope, &keys);
        let budget = Arc::clone(&self.budget);
        let pool = Arc::new(PooledProvider::new(id.to_owned(), p.lane, keys, budget, p.max_tokens, MAX_ATTEMPTS)?);
        self.schedule_pool(&scheduler, streams);
        self.add(id, p, Arc::clone(&pool) as Arc<dyn Provider>, scheduler);
        self.key_pools.insert(id.to_owned(), pool);
        Ok(())
    }

    fn client(&self, id: &str, key: &str) -> Option<Arc<dyn Provider>> {
        self.clients.get(&(id.to_owned(), key.to_owned())).cloned()
    }

    /// The limiter `name`: the one that is there, else a new one with `limits`.
    fn limiter(&mut self, name: &str, limits: &Limits) -> Result<Arc<Limiter>, ModelsError> {
        if let Some(there) = self.limiters.get(name) {
            return Ok(Arc::clone(there));
        }
        let new = Limiter::new(name.to_owned(), limits.clone())
            .map_err(|source| ModelsError::Limits { account: name.to_owned(), source })?;
        self.limiters.insert(name.to_owned(), Arc::clone(&new));
        Ok(new)
    }

    /// The client of a provider without keys behind its purse, its limiter and, if it has one, its budget.
    /// The purse is the outer layer so a known-unpaid or refused account is refused before a
    /// limiter token or scheduler stream is spent.
    fn within_limits(
        &mut self,
        id: &str,
        p: &ProviderSection,
        client: Arc<dyn Provider>,
        limiter: Arc<Limiter>,
    ) -> Arc<dyn Provider> {
        let account = p.account_id(id);
        let purse = Purse::new(id, None, account, &self.budget);
        self.purses.push(Arc::clone(&purse));
        let limited: Arc<dyn Provider> = Arc::new(
            LimitedProvider::new(client, limiter, p.lane, MAX_ATTEMPTS)
                .with_usage_sink(Arc::clone(&self.budget) as Arc<dyn UsageSink>),
        );
        let inner: Arc<dyn Provider> = if self.budget.is_budgeted(id) {
            Arc::new(BudgetedProvider { inner: limited, budget: Arc::clone(&self.budget), max_tokens: p.max_tokens })
        } else {
            limited
        };
        Arc::new(Paying { inner, purse })
    }

    /// The enabled keys of a provider that have a client.
    fn pool_keys(&mut self, id: &str, p: &ProviderSection) -> Result<Vec<PoolKey>, ModelsError> {
        let mut keys = Vec::new();
        for key in p.resolved_keys(id).into_iter().filter(|key| key.enabled) {
            let Some(client) = self.client(id, &key.id) else { continue };
            let limiter = self.limiter(&key.limiter_name(p.rate_scope), &key.limits)?;
            keys.push((key, client, limiter));
        }
        Ok(keys)
    }

    /// Has the scheduler `name` hand out `streams` streams, or fewer if a provider before it had fewer.
    fn schedule_pool(&mut self, name: &str, streams: u32) {
        if let Some(existing) = self.schedulers.get(name) {
            let current = existing.snapshot().total;
            if current != streams {
                existing.set_streams(current.min(streams).max(1));
            }
        } else {
            let created = Scheduler::new(name.to_owned(), streams.max(1), PRIORITY_AGE);
            self.schedulers.insert(name.to_owned(), created);
        }
    }

    /// Adds `provider`, whose turns wait in the scheduler `pool`, with a breaker for its model.
    fn add(&mut self, id: &str, p: &ProviderSection, provider: Arc<dyn Provider>, pool: String) {
        if p.lane == Lane::Control {
            self.control_lane.insert(pool.clone());
        }
        if !p.model.is_empty() {
            self.breakers
                .entry((id.to_owned(), p.model.clone()))
                .or_insert_with(|| Arc::new(Breaker::new(id, breaker_config())));
        }
        let entry = Entry {
            provider,
            pool,
            accepts_images: p.accepts_images,
            context_window: p.context_window,
            max_tokens: p.max_tokens,
        };
        self.providers.insert(id.to_owned(), entry);
    }
}

/// The scheduler of a key pool, by its name, and how many streams the pool has.
fn pool_streams(id: &str, scope: RateScope, keys: &[PoolKey]) -> (String, u32) {
    // Effective pool streams: each key's streams capped by its limiter's concurrency,
    // with keys sharing one limiter sharing that cap rather than multiplying it.
    let mut groups: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    for (key, _, limiter) in keys {
        let cap = limiter.limits().max_concurrency.max(1);
        let (streams, _) = groups.entry(key.limiter_name(scope)).or_insert((0, cap));
        *streams = streams.saturating_add(key.streams);
    }
    let streams = groups.values().map(|(streams, cap)| (*streams).min(*cap)).sum();
    // Under rate_scope = "account" the keys share one billing account's limiter, so
    // providers billing the same account share its scheduler pool too. Per-key pools
    // keep one scheduler per provider.
    let scheduler = match groups.first_key_value() {
        Some((account, _)) if scope == RateScope::Account && groups.len() == 1 => account.clone(),
        _ => id.to_owned(),
    };
    (scheduler, streams)
}
