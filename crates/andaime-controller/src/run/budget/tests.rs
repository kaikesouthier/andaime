//! What a day costs is counted once, and outlives a restart.

use super::testkit::{NOON, config, costing};
use super::*;
use andaime_provider::{Share, with_share};
use std::time::Duration;

#[test]
fn dollars_split_cached_and_uncached_input() {
    let prices = Prices { input_cache_hit: 0.07, input_cache_miss: 0.27, output: 1.10 };
    let u =
        Usage { input_tokens: 1_000_000, cache_read_tokens: 750_000, output_tokens: 200_000, reasoning_tokens: 50_000 };
    let expected = 0.75 * 0.07 + 0.25 * 0.27 + 0.2 * 1.10;
    assert!((dollars(&prices, &u) - expected).abs() < 1e-12, "{}", dollars(&prices, &u));
    // A provider reporting more cached than total input is clamped, never negative.
    let odd = Usage { input_tokens: 10, cache_read_tokens: 20, ..Usage::default() };
    assert!((dollars(&prices, &odd) - 10.0 * 0.07 / 1e6).abs() < 1e-15);
    assert!(dollars(&prices, &Usage::default()).abs() < f64::EPSILON);
}

#[test]
fn the_day_goes_normal_warn_capped() {
    let clock = ManualClock::new(NOON);
    let b = Budget::new(&config(""), &Env::default(), clock);
    let changes = b.changes();
    assert!(b.is_budgeted("deepseek") && !b.is_budgeted("bulk"));
    assert_eq!(b.state("deepseek"), SpendState::Normal);
    b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", None, &costing(2.0));
    assert_eq!(b.state("deepseek"), SpendState::Normal, "at the target is not past it");
    assert!(!changes.has_changed().unwrap(), "spending alone is no change of state");
    b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", None, &costing(1.0));
    assert_eq!(b.state("deepseek"), SpendState::Warn);
    assert_eq!(*changes.borrow(), 1, "each change of state is announced to the panel");
    b.record(UsageRole::Plan, "bulk", "qwen", None, &costing(100.0));
    assert_eq!(b.state("bulk"), SpendState::Normal, "an unbudgeted provider is never capped");
    b.record(UsageRole::Plan, "deepseek", "deepseek-flash", None, &costing(2.0));
    assert_eq!(b.state("deepseek"), SpendState::Capped);
    assert_eq!(*changes.borrow(), 2);
    let spend = b.spend();
    assert_eq!(spend.len(), 1);
    let s = &spend[0];
    assert_eq!((s.provider.as_str(), s.day.as_str(), s.state), ("deepseek", "2026-12-18", SpendState::Capped));
    assert!((s.dollars - 5.0).abs() < 1e-9 && (s.target - 2.0).abs() < 1e-9 && (s.cap - 5.0).abs() < 1e-9);
    assert_eq!(s.balance, None);
}

#[test]
fn a_new_utc_day_starts_from_zero() {
    let clock = ManualClock::new(NOON);
    let b = Budget::new(&config(""), &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>);
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(6.0));
    assert_eq!(b.state("deepseek"), SpendState::Capped);
    clock.advance(Duration::from_secs(11 * 3600 + 59 * 60));
    assert_eq!(b.state("deepseek"), SpendState::Capped, "23:59 is still the same day");
    clock.advance(Duration::from_secs(60));
    assert_eq!(b.state("deepseek"), SpendState::Normal);
    let s = &b.spend()[0];
    assert_eq!(s.day, "2026-12-19");
    assert!(s.dollars.abs() < f64::EPSILON);
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(3.0));
    assert_eq!(b.state("deepseek"), SpendState::Warn);
}

#[test]
fn the_day_never_rolls_back() {
    let clock = ManualClock::new(NOON);
    let b = Budget::new(&config(""), &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>);
    clock.advance(Duration::from_secs(12 * 3600));
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(3.0));
    // The clock steps back an hour, into yesterday.
    clock.set(NOON + 11 * 3_600_000);
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(0.5));
    let s = &b.spend()[0];
    assert_eq!(s.day, "2026-12-19");
    assert!((s.dollars - 3.5).abs() < 1e-9, "{}", s.dollars);
}

#[tokio::test]
async fn a_restart_keeps_the_days_spend() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("andaime.db");
    let clock = ManualClock::new(NOON);
    let cfg = config("");
    {
        let store = Store::open(&path).await.unwrap();
        let b = Budget::load(&cfg, &Env::default(), store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
        b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", None, &costing(1.5));
        b.record(
            UsageRole::Watchdog,
            "deepseek",
            "deepseek-flash",
            None,
            &Usage { input_tokens: 1_000_000, cache_read_tokens: 1_000_000, ..Usage::default() },
        );
        b.record(UsageRole::Overseer, "deepseek", "deepseek-v4-pro", None, &costing(1.5));
        b.record(UsageRole::Worker, "bulk", "qwen", None, &costing(1.0));
        b.flush().await;
        let events = store.recent_events(10).await.unwrap();
        assert!(events.iter().any(|e| e.kind == "budget" && e.subject == "deepseek"), "{events:?}");
        store.close().await;
    }
    let store = Store::open(&path).await.unwrap();
    let b = Budget::load(&cfg, &Env::default(), store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
    let s = &b.spend()[0];
    assert!((s.dollars - 3.1).abs() < 1e-9, "{}", s.dollars);
    assert_eq!(s.state, SpendState::Warn);
    let rows = store.usage_on("2026-12-18").await.unwrap();
    let flash = rows.iter().find(|r| r.model == "deepseek-flash").unwrap();
    assert_eq!((flash.requests, flash.input, flash.cached), (1, 1_000_000, 1_000_000));
    assert!(rows.iter().any(|r| r.provider == "bulk"), "every provider's usage is stored");
    let roles: Vec<(String, String, u64)> = store
        .usage_by_role_on("2026-12-18")
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.model, r.role, r.requests))
        .collect();
    let row = |model: &str, role: &str, n| (model.to_owned(), role.to_owned(), n);
    assert_eq!(
        roles,
        [
            row("qwen", "worker", 1),
            row("deepseek-flash", "watchdog", 1),
            row("deepseek-v4-pro", "overseer", 1),
            row("deepseek-v4-pro", "plan", 1),
        ],
        "each request is stored under its role too"
    );
    // The next day reads nothing back.
    clock.advance(Duration::from_secs(86_400));
    let b = Budget::load(&cfg, &Env::default(), store, clock).await.unwrap();
    assert!(b.spend()[0].dollars.abs() < f64::EPSILON);
}

#[tokio::test]
async fn each_request_is_stored_for_the_project_that_made_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let clock = ManualClock::new(NOON);
    let (cfg, env) = (config(""), Env::default());
    let b = Budget::load(&cfg, &env, store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
    let of = |project: &str, provider: &str| {
        let usage = Usage { input_tokens: 100, output_tokens: 10, reasoning_tokens: 4, cache_read_tokens: 60 };
        with_share(Share::new(project, 1.0), || b.record(UsageRole::Worker, provider, "m", None, &usage));
    };
    for (project, provider) in [("shop", "deepseek"), ("blog", "bulk"), ("shop", "deepseek"), ("shop", "bulk")] {
        of(project, provider);
    }
    // What no project asked for counts for the account alone.
    b.record(UsageRole::Worker, "deepseek", "m", None, &Usage::default());
    clock.advance(Duration::from_secs(86_400));
    of("blog", "bulk");
    b.flush().await;
    let on = async |day: &str| {
        let rows = store.usage_by_project_on(day).await.unwrap().into_iter();
        rows.map(|r| (r.project, r.provider, r.requests, r.input)).collect::<Vec<_>>()
    };
    let row = |project: &str, provider: &str, n: u64| (project.to_owned(), provider.to_owned(), n, 100 * n);
    assert_eq!(on("2026-12-18").await, [row("blog", "bulk", 1), row("shop", "bulk", 1), row("shop", "deepseek", 2)]);
    assert_eq!(on("2026-12-19").await, [row("blog", "bulk", 1)], "the next day begins with nothing");
}

fn keyed_config() -> Config {
    config(
        r#"
            [providers.p]
            base_url = "http://127.0.0.1:9"
            api_key_env = "P_KEY"
            model = "m"
            account = "acct-a"
            [providers.p.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.p.keys]]
            id = "k1"
            api_key_env = "P_KEY_1"
            [[providers.p.keys]]
            id = "k2"
            api_key_env = "P_KEY_2"
            billing_account = "acct-b"
            [budget.p]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            [budget.acct-b]
            target_dollars_per_day = 1.0
            cap_dollars_per_day = 2.0
        "#,
    )
}

#[test]
fn usage_is_charged_to_the_selected_keys_billing_account() {
    let cfg = keyed_config();
    let b = Budget::new(&cfg, &Env::default(), ManualClock::new(NOON));
    let dollars_of = |b: &Budget, name: &str| b.spend().into_iter().find(|s| s.provider == name).unwrap().dollars;
    let one_dollar = Usage { output_tokens: 500_000, ..Usage::default() };
    let half_dollar = Usage { output_tokens: 250_000, ..Usage::default() };
    b.record(UsageRole::Worker, "p", "m", Some("k1"), &one_dollar);
    b.record(UsageRole::Worker, "p", "m", Some("k2"), &half_dollar);
    assert!((dollars_of(&b, "p") - 1.0).abs() < 1e-9, "{}", dollars_of(&b, "p"));
    assert!((dollars_of(&b, "acct-b") - 0.5).abs() < 1e-9, "{}", dollars_of(&b, "acct-b"));
    // No key and an unknown key keep the provider's legacy account.
    b.record(UsageRole::Worker, "p", "m", None, &half_dollar);
    b.record(UsageRole::Worker, "p", "m", Some("nope"), &half_dollar);
    assert!((dollars_of(&b, "p") - 2.0).abs() < 1e-9, "{}", dollars_of(&b, "p"));
    assert!((dollars_of(&b, "acct-b") - 0.5).abs() < 1e-9, "{}", dollars_of(&b, "acct-b"));
}

#[test]
fn a_key_on_an_unbudgeted_account_is_not_charged_to_another_keys_budget() {
    let extra = r#"
            [providers.p]
            base_url = "http://127.0.0.1:9"
            api_key_env = "P_KEY"
            model = "m"
            account = "acct-a"
            [providers.p.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.p.keys]]
            id = "k1"
            api_key_env = "P_KEY_1"
            [[providers.p.keys]]
            id = "k2"
            api_key_env = "P_KEY_2"
            billing_account = "acct-b"
            [budget.p]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
        "#;
    let b = Budget::new(&config(extra), &Env::default(), ManualClock::new(NOON));
    b.record(UsageRole::Worker, "p", "m", Some("k2"), &costing(1.0));
    assert!(b.spend()[0].dollars.abs() < f64::EPSILON, "acct-b has no budget and k2's spend is not acct-a's");
    b.record(UsageRole::Worker, "p", "m", Some("k1"), &costing(1.0));
    assert!((b.spend()[0].dollars - 1.0).abs() < 1e-9, "{}", b.spend()[0].dollars);
}

#[tokio::test]
async fn a_restart_keeps_each_keys_billing_account_spend() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("andaime.db");
    let clock = ManualClock::new(NOON);
    let cfg = keyed_config();
    let one_dollar = Usage { output_tokens: 500_000, ..Usage::default() };
    let half_dollar = Usage { output_tokens: 250_000, ..Usage::default() };
    {
        let store = Store::open(&path).await.unwrap();
        let b = Budget::load(&cfg, &Env::default(), store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
        b.record(UsageRole::Worker, "p", "m", Some("k1"), &one_dollar);
        b.record(UsageRole::Worker, "p", "m", Some("k2"), &half_dollar);
        b.flush().await;
        let rows = store.usage_by_key_on("2026-12-18").await.unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!((rows[0].key.as_str(), rows[0].account.as_str()), ("k1", "acct-a"));
        assert_eq!((rows[1].key.as_str(), rows[1].account.as_str()), ("k2", "acct-b"));
        store.close().await;
    }
    let store = Store::open(&path).await.unwrap();
    let b = Budget::load(&cfg, &Env::default(), store, Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
    let spend = b.spend();
    let of = |name: &str| spend.iter().find(|s| s.provider == name).unwrap().dollars;
    assert!((of("p") - 1.0).abs() < 1e-9, "{}", of("p"));
    assert!((of("acct-b") - 0.5).abs() < 1e-9, "{}", of("acct-b"));
}
