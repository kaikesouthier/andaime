//! The Providers and limits page: each provider account's limiter, scheduler pool and recent
//! rate, each provider of `[providers]` with its breaker, the four roles and whether each can
//! run now, the paid accounts' day, today's bad turns and the settings of the retry ladder, the
//! breakers and the oversight.

use super::{RatePoint, day_start};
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
                        KeyView {
                            id: key.id.clone(),
                            api_key_env: key.api_key_env.clone(),
                            host: st.pages.key_host(id, &key.id).to_owned(),
                            rate_scope: p.rate_scope,
                            billing_account: key.billing_account.clone(),
                            streams: key.streams,
                            weight: key.weight,
                            enabled: key.enabled,
                            ready: status.is_some(),
                            quarantined: status.is_some_and(|s| s.quarantined),
                            in_use: status.map_or(0, |s| s.in_use),
                            limiter: status.map(|s| s.limiter.clone()),
                        }
                    })
                    .collect()
            };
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
                    worst_limiter(&id, &key_snaps)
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
            let history = st.pages.history().points(&id);
            let own_pool = pools.iter().any(|p| p.pool == id);
            let shares = add_up(used.iter().filter_map(|(pool, used)| {
                (if own_pool { *pool == id } else { providers.contains(pool) }).then_some(used)
            }));
            Account { id, providers, burst: burst(&limits), limiter, pool, history, shares }
        })
        .collect()
}

/// For an account whose keys have per-key limiters (no limiter named for the account): the
/// worst key's snapshot, relabelled to the account id.
fn worst_limiter(account: &str, snaps: &[&LimiterSnapshot]) -> Option<LimiterSnapshot> {
    let worst = snaps.iter().copied().max_by(|a, b| {
        (a.paused_ms, a.rate_limited, a.queued_bulk + a.queued_control).cmp(&(
            b.paused_ms,
            b.rate_limited,
            b.queued_bulk + b.queued_control,
        ))
    })?;
    let mut out = worst.clone();
    out.provider = account.to_owned();
    Some(out)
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
            Priority::Path => &mut waiting.path,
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
mod tests {
    use super::*;
    use andaime_agent::{Routes, Waiting};
    use andaime_core::{Usage, UsageRole};
    use andaime_provider::Limiter;

    #[test]
    fn a_burst_of_zero_is_the_rate_rounded_up() {
        let limits = |burst, max_rps| Limits { burst, max_rps, ..Limits::default() };
        assert_eq!(burst(&limits(3, 2.0)), 3);
        assert_eq!(burst(&limits(0, 2.5)), 3);
        assert_eq!(burst(&limits(0, 0.25)), 1);
    }

    #[test]
    fn a_pool_counts_its_waiting_turns_by_priority() {
        let wait =
            |priority, waited_ms| Waiting { agent: "a".into(), what: "x".into(), priority, unblocks: 0, waited_ms };
        let s = SchedulerSnapshot {
            pool: "driftwood".into(),
            in_use: 24,
            total: 24,
            waiting: vec![wait(Priority::Control, 10), wait(Priority::Normal, 900), wait(Priority::Normal, 40)],
        };
        let v = pool_view(&s);
        assert_eq!(v.waiting, WaitingCounts { control: 1, path: 0, normal: 2, improve: 0 });
        assert_eq!((v.in_use, v.total, v.longest_wait_ms), (24, 24, 900));
        let idle = SchedulerSnapshot { waiting: Vec::new(), ..s };
        assert_eq!(pool_view(&idle).longest_wait_ms, 0);
    }

    #[test]
    fn bad_turns_are_added_up_by_label() {
        let c = |kind: &str, resolution: &str, n| andaime_store::BadTurnCount {
            kind: kind.into(),
            resolution: resolution.into(),
            n,
        };
        let b = bad_turns(&[c("lazy", "retry", 3), c("lazy", "parked", 1), c("some_new_kind", "retry", 5)]);
        assert_eq!((b.today, b.fixed, b.parked), (9, 8, 1));
        assert_eq!(b.kinds.iter().map(|k| (k.label.as_str(), k.n)).collect::<Vec<_>>()[0], ("some new kind", 5));
        assert_eq!(b.kinds.len(), 2);
    }

    /// Models whose master is past its cap.
    struct Capped;

    impl Models for Capped {
        fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
            Err(match role {
                ModelRole::Overseer => Unavailable::OverBudget { provider: "deepseek".into() },
                other => Unavailable::NotConfigured(other),
            })
        }
        fn usage(&self, _: UsageRole, _: &str, _: &str, _: &Usage) {}
        fn spend(&self) -> Vec<Spend> {
            Vec::new()
        }
    }

    #[test]
    fn an_account_aggregates_its_key_limiters_and_pools() {
        let limiter = |provider: &str, rps: f64, requests: u64, rate_limited: u64, paused_ms: u64| {
            let l = Limiter::new(provider, Limits::default()).unwrap();
            LimiterSnapshot { provider: provider.into(), rps, requests, rate_limited, paused_ms, ..l.snapshot() }
        };
        let a = limiter("driftwood/k1", 1.8, 10, 3, 500);
        let b = limiter("driftwood/k2", 2.0, 4, 0, 0);
        let worst = worst_limiter("driftwood", &[&a, &b]).unwrap();
        assert_eq!(
            (worst.provider.as_str(), worst.rps, worst.rate_limited, worst.paused_ms),
            ("driftwood", 1.8, 3, 500),
            "the worst key's snapshot is relabelled to the account"
        );
        assert!(worst_limiter("driftwood", &[]).is_none());
        let s1 = SchedulerSnapshot { pool: "driftwood".into(), in_use: 2, total: 24, waiting: Vec::new() };
        let s2 = SchedulerSnapshot { pool: "driftwood2".into(), in_use: 1, total: 8, waiting: Vec::new() };
        let merged = aggregate_pool(&[&s1, &s2]).unwrap();
        assert_eq!((merged.in_use, merged.total), (3, 32));
        assert!(aggregate_pool(&[]).is_none());
    }

    #[test]
    fn a_role_says_why_it_cannot_run() {
        assert_eq!(role_state(&Capped, ModelRole::Overseer), RoleState::OverBudget);
        assert_eq!(role_state(&Capped, ModelRole::Worker), RoleState::NotConfigured);
    }
}
