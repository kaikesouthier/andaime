//! The Providers and limits page: each provider account's limiter, scheduler pool and recent
//! rate, each provider of `[providers]` with its breaker, the four roles and whether each can
//! run now, the paid accounts' day, today's bad turns and the settings of the retry ladder, the
//! breakers and the oversight.

use super::{History, RatePoint, day_start};
use crate::config::{Config, MODEL_ROLES, ModelRef, RateScope, RoleSection};
use crate::panel::PanelState;
use crate::run::api::{BadTurns, bad_turns};
use crate::run::model_hub::ModelHub;
use crate::run::models::{KeyStatus, breaker_config};
use crate::run::usage::{self, ProjectUsage, RoleUsage};
use crate::run::{ModelRole, Models, Spend, Unavailable, watch};
use andaime_agent::{BreakerSnapshot, LadderConfig, Priority, SchedulerSnapshot, ShareUse};
use andaime_provider::{Lane, LimiterSnapshot, Limits};
use andaime_store::{Level, StoreError, now_ms};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The account's scheduler pool: the API streams handed to agent turns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PoolView {
    pub in_use: u32,
    pub total: u32,
    /// Turns waiting for a stream, by the priority they are served at now (aging included).
    pub waiting: WaitingCounts,
    /// 0 when none waits.
    pub longest_wait_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WaitingCounts {
    pub control: u32,
    pub path: u32,
    pub normal: u32,
    pub improve: u32,
}

/// One provider account: what its limiter and pool are doing, and its last half hour.
#[derive(Clone, Debug, Serialize)]
pub struct Account {
    pub id: String,
    /// The `[providers.*]` ids that bill to it, sorted.
    pub providers: Vec<String>,
    /// Starts that may go at once after a quiet spell.
    pub burst: u32,
    /// `None` when none of its providers has a client.
    pub limiter: Option<LimiterSnapshot>,
    /// `None` likewise.
    pub pool: Option<PoolView>,
    /// Oldest first, at most 30.
    pub history: Vec<RatePoint>,
    /// What each project has of the pool now, by name; left out while none uses it. The panel does
    /// not show it yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<ShareUse>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderView {
    pub id: String,
    pub account: String,
    /// The endpoint's host only; `""` when unset.
    pub host: String,
    /// The variable's name, never its value.
    pub api_key_env: Option<String>,
    /// Its endpoint and key are set, so it has a client.
    pub ready: bool,
    pub lane: Lane,
    pub model: String,
    pub fast_model: Option<String>,
    pub context_window: u32,
    pub max_tokens: u32,
    /// `None` when not ready.
    pub breaker: Option<BreakerSnapshot>,
    /// `send_reasoning = true` in andaime.toml.
    pub send_reasoning: bool,
    /// Effective: reasoning goes back when configured, or to DeepSeek's own API (any enabled,
    /// built key for a key pool).
    pub sends_reasoning: bool,
    /// Explicit key slots (`[[providers.<id>.keys]]`); omitted when the provider has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<KeyView>,
}

/// One explicit key slot: its variable name, endpoint host and health, never a secret.
#[derive(Clone, Debug, Serialize)]
pub struct KeyView {
    pub id: String,
    pub api_key_env: Option<String>,
    /// The key's endpoint host (its override or the provider's); `""` when unset.
    pub host: String,
    pub rate_scope: RateScope,
    pub billing_account: String,
    pub streams: u32,
    pub weight: u32,
    pub enabled: bool,
    /// The key's client was built (enabled, endpoint and variable set).
    pub ready: bool,
    pub quarantined: bool,
    /// Requests currently assigned to this key.
    pub in_use: u32,
    /// The key's limiter now, when it has one.
    pub limiter: Option<LimiterSnapshot>,
    /// Effective: reasoning goes back when the provider sends it or this key's host is DeepSeek's
    /// own API.
    pub sends_reasoning: bool,
}

/// Whether a role can run now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleState {
    /// It runs on its own model.
    Ok,
    /// Masters past every control route's daily cap: they run on the worker model, behind the
    /// workers, until the next UTC day. A capped primary with another usable pool route stays
    /// `Ok`.
    Moved,
    /// No eligible route is left at its cap: watchdogs leave it to the rules in code, the
    /// overseer waits.
    OverBudget,
    /// No `[roles.<role>]`, or its provider has no endpoint or key.
    NotConfigured,
}

#[derive(Clone, Debug, Serialize)]
pub struct RoleView {
    pub role: ModelRole,
    /// `None`: no `[roles.<role>]`.
    pub main: Option<ModelRef>,
    pub fallback: Option<ModelRef>,
    pub rescue: Option<ModelRef>,
    pub state: RoleState,
}

/// A paid account's day, and when its balance was read.
#[derive(Clone, Debug, Serialize)]
pub struct SpendView {
    #[serde(flatten)]
    pub spend: Spend,
    pub balance_checked_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct LadderView {
    pub max_retries: u32,
    pub filter_streak: u32,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct BreakerView {
    pub window_secs: u32,
    pub threshold: f64,
    pub min_turns: u32,
    pub probe_every_secs: u32,
}

/// Tier 0, the rules in code.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Rules {
    pub stall_mins: u64,
    pub repeats: u32,
}

/// Today's (UTC) watchdog decisions.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct WatchToday {
    /// Every flag judged.
    pub flags: u32,
    /// Those that paused an agent (each escalates to the overseer).
    pub pauses: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Oversight {
    pub rules: Rules,
    /// Tier 1: one watchdog per lens, in parallel.
    pub lenses: Vec<&'static str>,
    pub votes_to_pause: usize,
    /// Tier 2: the overseer's review interval.
    pub review_every_mins: u64,
    pub today: WatchToday,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProvidersPage {
    /// Sorted by id.
    pub accounts: Vec<Account>,
    /// Sorted by id.
    pub providers: Vec<ProviderView>,
    /// The four roles, in order.
    pub roles: Vec<RoleView>,
    /// One per budgeted account.
    pub spend: Vec<SpendView>,
    pub bad_turns: BadTurns,
    pub ladder: LadderView,
    pub breaker: BreakerView,
    pub oversight: Oversight,
    /// Today's (UTC) usage per role; left out when nothing was used. The panel does not show it
    /// yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_by_role: Vec<RoleUsage>,
    /// Today's (UTC) usage per project, all on the same accounts and caps; left out when nothing
    /// was used. The panel does not show it yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_by_project: Vec<ProjectUsage>,
}

/// Whether `host` is DeepSeek's own API, where reasoning goes back without `send_reasoning`.
fn is_deepseek_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    host == "deepseek.com" || host.ends_with(".deepseek.com")
}

/// Whether reasoning goes back for a provider set as `send_reasoning` at `host`: when set, or for
/// DeepSeek's own API.
fn effective_reasoning(send_reasoning: bool, host: &str) -> bool {
    send_reasoning || is_deepseek_host(host)
}

/// Effective reasoning pass-back of a provider: for a key pool only its enabled keys that were
/// built can replay (all built keys agree by validation), so a disabled or unbuilt key does not
/// make the provider replay; a single provider uses its setting or its host.
fn provider_sends_reasoning(send_reasoning: bool, host: &str, keys: &[KeyView]) -> bool {
    if keys.is_empty() {
        effective_reasoning(send_reasoning, host)
    } else {
        keys.iter().any(|k| k.enabled && k.ready && k.sends_reasoning)
    }
}

/// The page now: the accounts as all projects use them, and `project`'s roles, run and settings.
/// Without a run the accounts are shown all the same.
///
/// # Errors
/// The store failed.
pub async fn page(st: &PanelState, project: &str) -> Result<ProvidersPage, StoreError> {
    let config = st.overview.config();
    let project_config = st.projects.project_config(project);
    let review_mins = project_config.as_ref().map_or(config.project.review_every_mins, |c| c.project.review_every_mins);
    let hub = st.projects.model_hub();
    let roles = project_config.as_ref().map_or_else(|| config.merged_roles(None), |c| config.roles_of(c));
    let ctx = st.projects.run_ctx(project);
    let mut page = if let Some(ctx) = &ctx {
        let since = day_start(now_ms());
        let counts = ctx.store.run_bad_turn_counts(ctx.run_id, since).await?;
        let watched = ctx.store.event_counts("watch", since).await?;
        let mut page = empty(&ctx.settings.ladder, ctx.settings.review_every.as_secs() / 60);
        page.bad_turns = bad_turns(&counts);
        page.oversight.today = WatchToday {
            flags: watched.iter().map(|(_, n)| n).sum(),
            pauses: watched.iter().filter(|(level, _)| *level == Level::Warn).map(|(_, n)| n).sum(),
        };
        page
    } else {
        empty(&LadderConfig::default(), u64::from(review_mins))
    };
    let models: Arc<dyn Models> = ctx.map_or_else(|| Arc::new(hub.view(&roles)) as Arc<dyn Models>, |ctx| ctx.models);
    let breakers = hub.breakers();
    let key_statuses = hub.key_statuses();
    page.accounts = accounts(st, config, hub, &breakers, &key_statuses);
    page.providers = config
        .providers
        .iter()
        .map(|(id, p)| {
            let breaker = breakers.iter().find(|b| &b.provider == id).cloned();
            let keys = if p.keys.is_empty() {
                Vec::new()
            } else {
                p.resolved_keys(id)
                    .into_iter()
                    .map(|key| {
                        let status = key_statuses.iter().find(|s| s.provider == *id && s.id == key.id);
                        let host = st.pages.key_host(id, &key.id).to_owned();
                        let sends_reasoning = effective_reasoning(p.send_reasoning, &host);
                        KeyView {
                            id: key.id.clone(),
                            api_key_env: key.api_key_env.clone(),
                            host,
                            rate_scope: p.rate_scope,
                            billing_account: key.billing_account.clone(),
                            streams: key.streams,
                            weight: key.weight,
                            enabled: key.enabled,
                            ready: status.is_some(),
                            quarantined: status.is_some_and(|s| s.quarantined),
                            in_use: status.map_or(0, |s| s.in_use),
                            limiter: status.map(|s| s.limiter.clone()),
                            sends_reasoning,
                        }
                    })
                    .collect()
            };
            let sends_reasoning = provider_sends_reasoning(p.send_reasoning, st.pages.host(id), &keys);
            ProviderView {
                id: id.clone(),
                account: p.account_id(id).to_owned(),
                host: st.pages.host(id).to_owned(),
                api_key_env: p.api_key_env.clone(),
                ready: breaker.is_some(),
                lane: p.lane,
                model: p.model.clone(),
                fast_model: p.fast_model.clone(),
                context_window: p.context_window,
                max_tokens: p.max_tokens,
                breaker,
                send_reasoning: p.send_reasoning,
                sends_reasoning,
                keys,
            }
        })
        .collect();
    page.roles = MODEL_ROLES
        .iter()
        .map(|&role| {
            let r = roles.get(role);
            RoleView {
                role,
                main: r.map(RoleSection::main),
                fallback: r.and_then(|r| r.fallback.clone()),
                rescue: r.and_then(|r| r.rescue.clone()),
                state: role_state(models.as_ref(), role),
            }
        })
        .collect();
    let budget = hub.budget();
    page.spend = budget
        .spend()
        .into_iter()
        .map(|spend| {
            let balance_checked_at = budget.balance_checked_at(&spend.provider);
            SpendView { spend, balance_checked_at }
        })
        .collect();
    page.usage_by_role = usage::today(&st.store, config).await?;
    page.usage_by_project = usage::projects_today(&st.store, config).await?;
    Ok(page)
}

fn empty(ladder: &LadderConfig, review_every_mins: u64) -> ProvidersPage {
    let breaker = breaker_config();
    ProvidersPage {
        accounts: Vec::new(),
        providers: Vec::new(),
        roles: Vec::new(),
        spend: Vec::new(),
        bad_turns: BadTurns::default(),
        ladder: LadderView { max_retries: ladder.max_retries, filter_streak: ladder.filter_streak },
        breaker: BreakerView {
            window_secs: breaker.window_secs,
            threshold: breaker.threshold,
            min_turns: breaker.min_turns,
            probe_every_secs: breaker.probe_every_secs,
        },
        oversight: Oversight {
            rules: Rules { stall_mins: watch::STALL.as_secs() / 60, repeats: watch::REPEATS },
            lenses: watch::lens_names().to_vec(),
            votes_to_pause: watch::VOTES_TO_PAUSE,
            review_every_mins,
            today: WatchToday::default(),
        },
        usage_by_role: Vec::new(),
        usage_by_project: Vec::new(),
    }
}

fn accounts(
    st: &PanelState,
    config: &Config,
    hub: &ModelHub,
    breakers: &[BreakerSnapshot],
    key_statuses: &[KeyStatus],
) -> Vec<Account> {
    let limiters = hub.limiters();
    let pools = hub.schedulers();
    let used = hub.shares();
    config
        .accounts()
        .into_iter()
        .map(|(id, limits)| {
            let providers: Vec<String> = config
                .providers
                .iter()
                .filter(|(p, _)| config.provider_bills_account(p, &id))
                .map(|(p, _)| p.clone())
                .collect();
            let has_client = providers.iter().any(|p| breakers.iter().any(|b| &b.provider == p));
            let limiter = limiters
                .iter()
                .find(|l| l.account() == id)
                .map(|l| l.snapshot())
                .or_else(|| {
                    let key_snaps: Vec<&LimiterSnapshot> =
                        key_statuses.iter().filter(|s| s.billing_account == id).map(|s| &s.limiter).collect();
                    aggregate_limiter(&id, &key_snaps)
                })
                .filter(|_| has_client);
            let pool = pools
                .iter()
                .find(|p| p.pool == id)
                .map(pool_view)
                .or_else(|| {
                    let matched: Vec<&SchedulerSnapshot> =
                        pools.iter().filter(|s| providers.iter().any(|p| p == &s.pool)).collect();
                    aggregate_pool(&matched)
                })
                .filter(|_| has_client);
            let history = account_history(st.pages.history(), config, &id);
            let own_pool = pools.iter().any(|p| p.pool == id);
            let shares = add_up(used.iter().filter_map(|(pool, used)| {
                (if own_pool { *pool == id } else { providers.contains(pool) }).then_some(used)
            }));
            Account { id, providers, burst: burst(&limits), limiter, pool, history, shares }
        })
        .collect()
}

/// For an account whose keys have per-key limiters (no limiter named for the account): the keys'
/// snapshots added up and relabelled to the account id. A limiter shared by several keys is
/// counted once.
fn aggregate_limiter(account: &str, snaps: &[&LimiterSnapshot]) -> Option<LimiterSnapshot> {
    let mut unique: BTreeMap<&str, &LimiterSnapshot> = BTreeMap::new();
    for snap in snaps {
        unique.entry(snap.provider.as_str()).or_insert(snap);
    }
    if unique.is_empty() {
        return None;
    }
    let mut out = LimiterSnapshot {
        provider: account.to_owned(),
        in_use: 0,
        in_use_control: 0,
        max_concurrency: 0,
        reserve_for_control: 0,
        queued_control: 0,
        queued_bulk: 0,
        rps: 0.0,
        max_rps: 0.0,
        tpm_available: 0.0,
        max_tpm: 0,
        paused_ms: 0,
        requests: 0,
        rate_limited: 0,
        tokens_used: 0,
        bound: None,
        last_cut: None,
    };
    let mut bound_queue = 0u32;
    for snap in unique.values() {
        out.in_use = out.in_use.saturating_add(snap.in_use);
        out.in_use_control = out.in_use_control.saturating_add(snap.in_use_control);
        out.max_concurrency = out.max_concurrency.saturating_add(snap.max_concurrency);
        out.reserve_for_control = out.reserve_for_control.saturating_add(snap.reserve_for_control);
        out.queued_control = out.queued_control.saturating_add(snap.queued_control);
        out.queued_bulk = out.queued_bulk.saturating_add(snap.queued_bulk);
        out.rps += snap.rps;
        out.max_rps += snap.max_rps;
        out.tpm_available += snap.tpm_available;
        out.max_tpm = out.max_tpm.saturating_add(snap.max_tpm);
        out.paused_ms = out.paused_ms.max(snap.paused_ms);
        out.requests = out.requests.saturating_add(snap.requests);
        out.rate_limited = out.rate_limited.saturating_add(snap.rate_limited);
        out.tokens_used = out.tokens_used.saturating_add(snap.tokens_used);
        let waiting = snap.queued_control.saturating_add(snap.queued_bulk);
        if let Some(bound) = snap.bound
            && (out.bound.is_none() || waiting > bound_queue)
        {
            out.bound = Some(bound);
            bound_queue = waiting;
        }
        if let Some(cut) = snap.last_cut
            && out.last_cut.is_none_or(|seen| cut.secs_ago < seen.secs_ago)
        {
            out.last_cut = Some(cut);
        }
    }
    Some(out)
}

/// The limiter names that serve `account`: its legacy provider's account limiter, or each enabled
/// key's limiter (`provider/key` under key scope, the billing account under account scope).
fn account_limiters(config: &Config, account: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (id, p) in &config.providers {
        if p.keys.is_empty() {
            let name = p.account_id(id);
            if name == account {
                names.push(name.to_owned());
            }
            continue;
        }
        for key in p.resolved_keys(id) {
            if key.enabled && key.billing_account == account {
                names.push(key.limiter_name(p.rate_scope));
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// `account`'s recent rate points, added up from every limiter that serves it.
fn account_history(history: &History, config: &Config, account: &str) -> Vec<RatePoint> {
    let names = account_limiters(config, account);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    history.points_of(&names)
}

/// Sums the provider pools of one billing account into the account's aggregate view.
fn aggregate_pool(pools: &[&SchedulerSnapshot]) -> Option<PoolView> {
    let mut iter = pools.iter();
    let first = *iter.next()?;
    let mut out = pool_view(first);
    for s in iter {
        let v = pool_view(s);
        let waiting = WaitingCounts {
            control: out.waiting.control.saturating_add(v.waiting.control),
            path: out.waiting.path.saturating_add(v.waiting.path),
            normal: out.waiting.normal.saturating_add(v.waiting.normal),
            improve: out.waiting.improve.saturating_add(v.waiting.improve),
        };
        out = PoolView {
            in_use: out.in_use.saturating_add(v.in_use),
            total: out.total.saturating_add(v.total),
            waiting,
            longest_wait_ms: out.longest_wait_ms.max(v.longest_wait_ms),
        };
    }
    Some(out)
}

/// What each project has of an account's pools together.
fn add_up<'a>(used: impl Iterator<Item = &'a ShareUse>) -> Vec<ShareUse> {
    let mut projects: BTreeMap<&str, ShareUse> = BTreeMap::new();
    for one in used {
        projects
            .entry(&one.project)
            .and_modify(|sum| {
                sum.in_use = sum.in_use.saturating_add(one.in_use);
                sum.waiting = sum.waiting.saturating_add(one.waiting);
            })
            .or_insert_with(|| one.clone());
    }
    projects.into_values().collect()
}

/// `limits.burst`; 0 means `ceil(max_rps)`.
// Validation keeps max_rps positive and finite; the clamp keeps the cast in range anyway.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn burst(limits: &Limits) -> u32 {
    if limits.burst > 0 { limits.burst } else { limits.max_rps.ceil().clamp(1.0, f64::from(u32::MAX)) as u32 }
}

fn pool_view(s: &SchedulerSnapshot) -> PoolView {
    let mut waiting = WaitingCounts::default();
    for w in &s.waiting {
        let n = match w.priority {
            Priority::Control => &mut waiting.control,
            Priority::Goal | Priority::Path => &mut waiting.path,
            Priority::Normal => &mut waiting.normal,
            Priority::Improve => &mut waiting.improve,
        };
        *n = n.saturating_add(1);
    }
    PoolView {
        in_use: s.in_use,
        total: s.total,
        waiting,
        longest_wait_ms: s.waiting.iter().map(|w| w.waited_ms).max().unwrap_or(0),
    }
}

fn role_state(models: &dyn Models, role: ModelRole) -> RoleState {
    match models.routes(role) {
        Err(Unavailable::NotConfigured(_)) => RoleState::NotConfigured,
        Err(Unavailable::OverBudget { .. }) => RoleState::OverBudget,
        Ok(_) if role == ModelRole::Master && models.masters_moved() => RoleState::Moved,
        Ok(_) => RoleState::Ok,
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::effective_reasoning;

    #[test]
    fn reasoning_is_on_when_configured_or_on_deepseek_hosts() {
        assert!(effective_reasoning(true, "api.example.com"));
        assert!(!effective_reasoning(false, "api.example.com"));
        assert!(effective_reasoning(false, "deepseek.com"));
        assert!(effective_reasoning(false, "api.deepseek.com"));
        assert!(effective_reasoning(false, " API.DEEPSEEK.COM. "));
        assert!(!effective_reasoning(false, "api.deepseek.com.example"));
        assert!(!effective_reasoning(false, "notdeepseek.com"));
        assert!(!effective_reasoning(false, ""));
    }
}

#[cfg(test)]
#[path = "providers_tests.rs"]
mod tests;
