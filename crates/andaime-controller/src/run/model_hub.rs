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
//!
//! [`LimitedProvider`]: andaime_provider::LimitedProvider

mod build;

use super::budget::Budget;
use super::models::{KeyStatus, ModelsError, PooledProvider, ProviderModels, breaker_config};
use super::tie::Tie;
use super::unpaid::Purse;
use super::{ModelRole, SpendState};
use crate::config::RolesSection;
use andaime_agent::{Breaker, BreakerSnapshot, Scheduler, SchedulerSnapshot, ShareUse};
use andaime_provider::{Limiter, Provider, ProviderError, Share};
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
    /// The models of a run that starts: `roles` are its project's, `share` how it stands beside the
    /// other projects, and `tie` the only servers it may use. While it runs, the pools of its control roles keep a stream for control
    /// turns. Key health is shared by every project and is not reset when a run starts: an unpaid
    /// key recovers through its backoff probe, a balance check ([`ModelHub::retry_unpaid_for_account`])
    /// or a controller restart, and a refused key through a balance check or a restart.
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

    /// Re-enables unpaid keys after a balance check found `account` funded: every explicit key
    /// billing to it and every legacy provider of it tries again now. Returns how many unpaid
    /// episodes ended. Refused (401/403) keys are not changed.
    pub fn retry_unpaid_for_account(&self, account: &str) -> usize {
        let pools = self.key_pools.values().map(|pool| pool.retry_unpaid(Some(account))).sum::<usize>();
        let legacy =
            self.purses.iter().filter(|purse| purse.account() == account).filter(|purse| purse.retry_unpaid()).count();
        pools + legacy
    }

    /// The same for every key and legacy provider of `provider`, whatever billing account it uses.
    pub fn retry_unpaid_for_provider(&self, provider: &str) -> usize {
        let pools = self.key_pools.get(provider).map_or(0, |pool| pool.retry_unpaid(None));
        let legacy = self
            .purses
            .iter()
            .filter(|purse| purse.provider() == provider)
            .filter(|purse| purse.retry_unpaid())
            .count();
        pools + legacy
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
