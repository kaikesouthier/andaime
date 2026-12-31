use super::*;
use andaime_agent::{Routes, Waiting};
use andaime_core::{Usage, UsageRole};
use andaime_provider::{Bound, Limiter, RateCut};

#[test]
fn a_burst_of_zero_is_the_rate_rounded_up() {
    let limits = |burst, max_rps| Limits { burst, max_rps, ..Limits::default() };
    assert_eq!(burst(&limits(3, 2.0)), 3);
    assert_eq!(burst(&limits(0, 2.5)), 3);
    assert_eq!(burst(&limits(0, 0.25)), 1);
}

#[test]
fn a_pool_counts_its_waiting_turns_by_priority() {
    let wait = |priority, waited_ms| Waiting { agent: "a".into(), what: "x".into(), priority, unblocks: 0, waited_ms };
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
    fn usage(&self, _: UsageRole, _: &str, _: &str, _: Option<&str>, _: &Usage) {}
    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

#[test]
fn an_account_aggregates_its_key_limiters_and_pools() {
    let limiter = |provider: &str,
                   rps: f64,
                   requests: u64,
                   rate_limited: u64,
                   paused_ms: u64,
                   in_use: u32,
                   queued: (u32, u32)| {
        let limits = Limits { max_concurrency: 48, reserve_for_control: 4, ..Limits::default() };
        let l = Limiter::new(provider, limits).unwrap();
        LimiterSnapshot {
            provider: provider.into(),
            in_use,
            queued_control: queued.0,
            queued_bulk: queued.1,
            rps,
            requests,
            rate_limited,
            paused_ms,
            ..l.snapshot()
        }
    };
    let a = LimiterSnapshot {
        bound: Some(Bound::Concurrency),
        last_cut: Some(RateCut { from_rps: 2.0, to_rps: 1.6, secs_ago: 140.0 }),
        ..limiter("driftwood/k1", 1.8, 10, 3, 500, 6, (1, 0))
    };
    let b = LimiterSnapshot {
        bound: Some(Bound::RequestRate),
        last_cut: Some(RateCut { from_rps: 2.0, to_rps: 1.8, secs_ago: 20.0 }),
        ..limiter("driftwood/k2", 2.0, 4, 0, 0, 4, (0, 2))
    };
    let merged = aggregate_limiter("driftwood", &[&a, &b]).unwrap();
    assert_eq!(
        (
            merged.provider.as_str(),
            merged.in_use,
            merged.max_concurrency,
            merged.reserve_for_control,
            merged.queued_control,
            merged.queued_bulk,
        ),
        ("driftwood", 10, 96, 8, 1, 2),
        "the keys' streams, queues and concurrency add up under the account id"
    );
    assert_eq!(
        (merged.rps, merged.max_rps, merged.requests, merged.rate_limited, merged.paused_ms),
        (3.8, 4.0, 14, 3, 500),
        "rates, counters and the longest pause add up"
    );
    assert_eq!(merged.bound, Some(Bound::RequestRate), "the bound of the key with the most waiting");
    assert_eq!(merged.last_cut, Some(RateCut { from_rps: 2.0, to_rps: 1.8, secs_ago: 20.0 }), "the latest cut");
    assert_eq!(
        aggregate_limiter("driftwood", &[&a]).map(|s| (s.in_use, s.max_concurrency)),
        Some((6, 48)),
        "a single key is itself"
    );
    assert_eq!(
        aggregate_limiter("driftwood", &[&a, &a]).map(|s| (s.in_use, s.max_concurrency)),
        Some((6, 48)),
        "a shared limiter is counted once, not once per key"
    );
    assert!(aggregate_limiter("driftwood", &[]).is_none());
    let s1 = SchedulerSnapshot { pool: "driftwood".into(), in_use: 2, total: 24, waiting: Vec::new() };
    let s2 = SchedulerSnapshot { pool: "driftwood2".into(), in_use: 1, total: 8, waiting: Vec::new() };
    let merged = aggregate_pool(&[&s1, &s2]).unwrap();
    assert_eq!((merged.in_use, merged.total), (3, 32));
    assert!(aggregate_pool(&[]).is_none());
}

#[test]
fn an_accounts_history_adds_its_key_limiters_and_keeps_account_names() {
    let config = Config::parse(
        r#"
        [providers.pool]
        base_url = "https://pool.example/v1"
        model = "m"
        [[providers.pool.keys]]
        id = "k1"
        api_key_env = "POOL_KEY_1"
        [[providers.pool.keys]]
        id = "k2"
        api_key_env = "POOL_KEY_2"
        [providers.legacy]
        base_url = "https://legacy.example/v1"
        model = "m"
        "#,
    )
    .unwrap();
    assert_eq!(account_limiters(&config, "pool"), ["pool/k1", "pool/k2"]);
    assert_eq!(account_limiters(&config, "legacy"), ["legacy"]);
    let shared = Config::parse(
        r#"
        [providers.pool]
        base_url = "https://pool.example/v1"
        model = "m"
        rate_scope = "account"
        [[providers.pool.keys]]
        id = "k1"
        api_key_env = "POOL_KEY_1"
        [[providers.pool.keys]]
        id = "k2"
        api_key_env = "POOL_KEY_2"
        "#,
    )
    .unwrap();
    assert_eq!(account_limiters(&shared, "pool"), ["pool"], "account-scope keys keep the account's limiter name");

    let history = History::default();
    let snap = |name: &str, rps: f64, requests: u64, rate_limited: u64| {
        let l = Limiter::new(name, Limits::default()).unwrap();
        LimiterSnapshot { provider: name.into(), rps, requests, rate_limited, ..l.snapshot() }
    };
    history.record(0, &[snap("pool/k1", 2.0, 10, 0), snap("pool/k2", 2.0, 5, 0), snap("legacy", 2.0, 0, 0)]);
    history.record(60_000, &[snap("pool/k1", 1.6, 130, 2), snap("pool/k2", 2.0, 65, 1), snap("legacy", 2.0, 60, 0)]);
    assert_eq!(
        account_history(&history, &config, "pool"),
        [RatePoint { at: 60_000, rps: 3.6, used_rps: 3.0, rate_limited: 3 }],
        "the key limiters' points are added into the account's series"
    );
    assert_eq!(
        account_history(&history, &config, "legacy"),
        [RatePoint { at: 60_000, rps: 2.0, used_rps: 1.0, rate_limited: 0 }],
        "a legacy account keeps its own limiter's history"
    );
    assert!(account_history(&history, &config, "gone").is_empty());
}

#[test]
fn a_role_says_why_it_cannot_run() {
    assert_eq!(role_state(&Capped, ModelRole::Overseer), RoleState::OverBudget);
    assert_eq!(role_state(&Capped, ModelRole::Worker), RoleState::NotConfigured);
}

#[test]
fn a_key_pool_replays_reasoning_only_through_enabled_built_keys() {
    let key = |enabled: bool, ready: bool, sends_reasoning: bool| KeyView {
        id: "k".into(),
        api_key_env: None,
        host: "api.example.com".into(),
        rate_scope: RateScope::Key,
        billing_account: "p".into(),
        streams: 1,
        weight: 1,
        enabled,
        ready,
        quarantined: false,
        in_use: 0,
        limiter: None,
        sends_reasoning,
    };
    assert!(provider_sends_reasoning(false, "api.deepseek.com", &[]), "a single provider on DeepSeek's API");
    assert!(!provider_sends_reasoning(false, "api.example.com", &[]), "a single provider elsewhere");
    assert!(provider_sends_reasoning(true, "api.example.com", &[]), "send_reasoning = true");
    assert!(provider_sends_reasoning(false, "", &[key(true, true, true)]));
    assert!(!provider_sends_reasoning(false, "", &[key(true, true, false)]));
    assert!(
        !provider_sends_reasoning(false, "", &[key(true, false, true)]),
        "an enabled key that was not built does not replay"
    );
    assert!(!provider_sends_reasoning(false, "", &[key(false, false, true)]), "a disabled key does not replay");
    assert!(provider_sends_reasoning(false, "", &[key(false, false, false), key(true, true, true)]));
}
