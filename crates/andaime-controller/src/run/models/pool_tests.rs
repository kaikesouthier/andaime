//! Which key a request takes, and what a refused key does to the others.

use super::*;
use crate::config::{Config, Env};
use crate::run::budget::{Clock, ManualClock};
use crate::run::models::KeyState;
use crate::run::models::ProviderModels;
use crate::run::models::key::RATE_LIMIT_LOG_EVERY;
use crate::run::models::testkit::{
    Held, KeyClient, NOON, POOL_CONFIG, Reply, answers, ok_events, pool_models, simple_req,
};
use crate::run::{ModelRole, Models, SpendState, Unavailable};
use andaime_core::{StreamEvent, Usage, UsageRole};
use futures::StreamExt;
use std::collections::{BTreeMap, HashMap};

#[test]
fn a_pool_refuses_keys_that_disagree_on_reasoning() {
    let build = |k1: Arc<KeyClient>, k2: Arc<KeyClient>| -> Result<ProviderModels, ModelsError> {
        let config = Config::parse(POOL_CONFIG).unwrap();
        let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
        let clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::from([
            (("driftwood".to_owned(), "k1".to_owned()), k1 as Arc<dyn Provider>),
            (("driftwood".to_owned(), "k2".to_owned()), k2 as Arc<dyn Provider>),
        ]);
        ProviderModels::with_pool_clients(&config, &clients, &[], budget)
    };
    let error = build(KeyClient::with_reasoning(answers(1), true), KeyClient::new(answers(1))).unwrap_err();
    assert!(
        matches!(
            &error,
            ModelsError::MixedReasoning { provider, first, key }
                if provider == "driftwood" && first == "k1" && key == "k2"
        ),
        "{error}"
    );
    assert!(error.to_string().contains("send_reasoning"), "{error}");
    // A homogeneous pool reports its keys' common value.
    for sends in [false, true] {
        let m =
            build(KeyClient::with_reasoning(answers(1), sends), KeyClient::with_reasoning(answers(1), sends)).unwrap();
        let route = m.routes(ModelRole::Worker).unwrap().main;
        assert_eq!(route.provider.sends_reasoning(), sends);
    }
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
async fn usage_from_each_key_books_to_that_keys_billing_account() {
    let config = r#"
            [providers.driftwood]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            account = "acct-a"
            streams = 10
            [providers.driftwood.limits]
            max_rps = 1000
            max_concurrency = 64
            [providers.driftwood.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.driftwood.keys]]
            id = "k1"
            api_key_env = "K1"
            [[providers.driftwood.keys]]
            id = "k2"
            api_key_env = "K2"
            billing_account = "acct-b"
            [budget.driftwood]
            target_dollars_per_day = 4.0
            cap_dollars_per_day = 5.0
            [budget.acct-b]
            target_dollars_per_day = 4.0
            cap_dollars_per_day = 5.0
            [roles.worker]
            provider = "driftwood"
            model = "qwen"
            allow_budgeted = true
        "#;
    let k1 = KeyClient::new(answers(2));
    let k2 = KeyClient::new(answers(2));
    let (m, budget) = pool_models(config, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    for expected in ["k1", "k2"] {
        let caller = Caller::new("builder-01");
        let request = route.provider.stream(simple_req(), CancellationToken::new());
        let mut stream = andaime_provider::on_behalf_of(Arc::clone(&caller), request).await.unwrap();
        let mut usage = Usage::default();
        while let Some(event) = stream.next().await {
            if let StreamEvent::Usage { usage: u } = event.unwrap() {
                usage = u;
            }
        }
        assert_eq!(caller.key("driftwood").as_deref(), Some(expected), "the pool names the key that served it");
        m.usage(UsageRole::Worker, "driftwood", "qwen", caller.key("driftwood").as_deref(), &usage);
    }
    let spend = budget.spend();
    let of = |name: &str| spend.iter().find(|s| s.provider == name).unwrap().dollars;
    // `ok_events` reports 10 input at $1/M and 2 output at $2/M: $0.000014 each.
    let each = (10.0 + 2.0 * 2.0) / 1_000_000.0;
    assert!((of("driftwood") - each).abs() < 1e-12, "{}", of("driftwood"));
    assert!((of("acct-b") - each).abs() < 1e-12, "{}", of("acct-b"));
    assert_eq!((k1.calls(), k2.calls()), (1, 1), "one request per key");
}

#[tokio::test]
async fn a_failed_attempts_usage_is_booked_to_the_key_that_made_it() {
    let config = r#"
            [providers.driftwood]
            base_url = "http://127.0.0.1:9/v1"
            model = "qwen"
            account = "acct-x"
            streams = 10
            [providers.driftwood.limits]
            max_rps = 1000
            max_concurrency = 64
            [providers.driftwood.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.driftwood.keys]]
            id = "k1"
            api_key_env = "K1"
            billing_account = "acct-b"
            [[providers.driftwood.keys]]
            id = "k2"
            api_key_env = "K2"
            billing_account = "acct-a"
            [budget.acct-a]
            target_dollars_per_day = 4.0
            cap_dollars_per_day = 5.0
            [budget.acct-b]
            target_dollars_per_day = 4.0
            cap_dollars_per_day = 5.0
            [roles.worker]
            provider = "driftwood"
            model = "qwen"
            allow_budgeted = true
        "#;
    // k1 reports $1 of usage and then answers empty: the limiter's sink books it on k1's account
    // and the pool fails over to k2, whose answer the session books on k2's account.
    let (tx, rx) = futures::channel::mpsc::unbounded();
    tx.unbounded_send(Ok(StreamEvent::Usage { usage: Usage { input_tokens: 1_000_000, ..Usage::default() } })).unwrap();
    tx.unbounded_send(Err(ProviderError::EmptyReply)).unwrap();
    drop(tx);
    let k1 = KeyClient::new(vec![Reply::Held(rx)]);
    let k2 = KeyClient::new(vec![Reply::Events(ok_events())]);
    let (m, budget) = pool_models(config, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    let caller = Caller::new("builder-01");
    let request = route.provider.stream(simple_req(), CancellationToken::new());
    let mut stream = andaime_provider::on_behalf_of(Arc::clone(&caller), request).await.unwrap();
    let mut usage = Usage::default();
    while let Some(event) = stream.next().await {
        if let StreamEvent::Usage { usage: u } = event.unwrap() {
            usage = u;
        }
    }
    assert_eq!(caller.key("driftwood").as_deref(), Some("k2"), "the second key served the answer");
    m.usage(UsageRole::Worker, "driftwood", "qwen", caller.key("driftwood").as_deref(), &usage);
    let spend = budget.spend();
    let of = |name: &str| spend.iter().find(|s| s.provider == name).unwrap().dollars;
    assert!((of("acct-b") - 1.0).abs() < 1e-9, "the failed attempt is charged to k1's account: {}", of("acct-b"));
    let each = (10.0 + 2.0 * 2.0) / 1_000_000.0;
    assert!((of("acct-a") - each).abs() < 1e-12, "the answer is charged to k2's account: {}", of("acct-a"));
    assert_eq!((k1.calls(), k2.calls()), (1, 1));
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
    let config = POOL_CONFIG
        .replace(
            "        streams = 10\n        [providers.driftwood.limits]",
            "        streams = 10\n        rate_scope = \"account\"\n        [providers.driftwood.limits]",
        )
        .replace("        streams = 6", "        streams = 10");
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
            api_key_env = "P_KEY_2"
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
    // Cap acct-a through k1's billing account.
    budget.record(UsageRole::Plan, "p", "m", Some("k1"), &Usage { output_tokens: 2_500_000, ..Usage::default() });
    assert_eq!(budget.account_state("acct-a"), SpendState::Capped);
    assert_eq!(budget.account_state("acct-b"), SpendState::Normal);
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

/// One start every ten seconds per key, two at once.
fn slow_pool_config() -> String {
    POOL_CONFIG.replace("max_rps = 1000", "max_rps = 0.1\n        min_rps = 0.02\n        burst = 2")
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
    let mut waiting = Box::pin(route.provider.stream_with_slot(simple_req(), CancellationToken::new(), Some(source)));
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

/// Runs one request through `route` to the end, optionally for `caller`'s session.
async fn served(route: &andaime_agent::ModelRoute, caller: Option<&Arc<Caller>>) -> Result<(), ProviderError> {
    let request = route.provider.stream(simple_req(), CancellationToken::new());
    let stream = match caller {
        Some(caller) => andaime_provider::on_behalf_of(Arc::clone(caller), request).await?,
        None => request.await?,
    };
    let _: Vec<_> = stream.collect().await;
    Ok(())
}

fn no_money(message: &str) -> Reply {
    Reply::Error(ProviderError::Status { status: 402, message: message.into(), retry_after: None })
}

#[tokio::test(start_paused = true)]
async fn a_402_marks_only_that_key_unpaid_and_a_sibling_keeps_serving() {
    let k1 = KeyClient::new(vec![no_money("payment required"), Reply::Events(ok_events())]);
    let k2 = KeyClient::new(answers(4));
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    served(&route, None).await.unwrap();
    assert_eq!((k1.calls(), k2.calls()), (1, 1), "the sibling served at once");
    let statuses = m.key_statuses();
    let s1 = statuses.iter().find(|s| s.id == "k1").unwrap();
    assert_eq!((s1.state, s1.quarantined, s1.attempts), (KeyState::Unpaid, true, 1));
    assert!(s1.reason.as_deref().is_some_and(|r| r.contains("HTTP 402") && r.contains("payment required")), "{s1:?}");
    assert_eq!(s1.retry_in_ms, Some(60_000));
    assert!(s1.retry_at_ms.is_some() && s1.since_ms.is_some());
    let json = serde_json::to_value(s1).unwrap();
    assert_eq!(json["state"], "unpaid");
    assert!(json["reason"].as_str().is_some_and(|r| r.contains("payment required")), "{json}");
    assert_eq!(json["retry_in_ms"], 60_000);
    let s2 = statuses.iter().find(|s| s.id == "k2").unwrap();
    assert_eq!((s2.state, s2.quarantined, s2.attempts, s2.retry_in_ms), (KeyState::Ready, false, 0, None));
    assert!(s2.reason.is_none());

    // Other requests keep using the healthy sibling without touching the unpaid key.
    for _ in 0..3 {
        served(&route, None).await.unwrap();
    }
    assert_eq!((k1.calls(), k2.calls()), (1, 4));
}

#[tokio::test(start_paused = true)]
async fn a_402_probe_backs_off_and_prefers_the_due_key_until_it_recovers() {
    let k1 = KeyClient::new(vec![no_money("payment required"), no_money("still unpaid"), Reply::Events(ok_events())]);
    let k2 = KeyClient::new(answers(20));
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    let pool = Arc::clone(&m.hub.key_pools["driftwood"]);
    served(&route, None).await.unwrap();
    assert_eq!((k1.calls(), k2.calls()), (1, 1), "the first 402 failed over");
    assert_eq!(pool.slots[0].purse.status().attempts, 1);
    assert_eq!(pool.slots[0].purse.status().retry_in.unwrap(), Duration::from_secs(60));

    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(!pool.slots[0].purse.probe_due(), "still before the first check");
    served(&route, None).await.unwrap();
    assert_eq!(k1.calls(), 1, "not due yet");
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(pool.slots[0].purse.probe_due(), "due at one minute");
    // Even a session that is stuck on the healthy sibling probes the due key once.
    let caller = Caller::new("builder-01");
    caller.set_key("driftwood", Some("k2"));
    served(&route, Some(&caller)).await.unwrap();
    assert_eq!(k1.calls(), 2, "the due probe was preferred over the healthy key");
    let status = pool.slots[0].purse.status();
    assert_eq!((status.state, status.attempts), (KeyState::Unpaid, 2));
    assert_eq!(status.retry_in, Some(Duration::from_secs(300)), "the second backoff is five minutes");
    assert_eq!(pool.slots[1].purse.status().state, KeyState::Ready, "the sibling stayed healthy");

    tokio::time::advance(Duration::from_secs(299)).await;
    served(&route, None).await.unwrap();
    assert_eq!(k1.calls(), 2, "one second before the second probe");
    tokio::time::advance(Duration::from_secs(1)).await;
    served(&route, None).await.unwrap();
    assert_eq!(k1.calls(), 3, "the second probe ran");
    let status = pool.slots[0].purse.status();
    assert_eq!(status.state, KeyState::Ready, "a successful answer cleared unpaid");
    assert_eq!((status.attempts, status.retry_in), (0, None));
    assert!(!m.key_statuses()[0].quarantined);
}

#[tokio::test(start_paused = true)]
async fn all_keys_unpaid_returns_a_clear_error_with_the_earliest_retry() {
    let k1 = KeyClient::new(vec![no_money("first no money")]);
    let k2 = KeyClient::new(vec![no_money("second no money")]);
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    let error = route.provider.stream(simple_req(), CancellationToken::new()).await.err().unwrap();
    assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}");
    assert!(error.is_route_unavailable(), "{error}");
    let text = error.to_string();
    assert!(text.contains("provider `driftwood`"), "{text}");
    assert!(text.contains("key `k1` is unpaid") && text.contains("key `k2` is unpaid"), "{text}");
    assert!(text.contains("first no money") && text.contains("second no money"), "{text}");
    assert!(text.contains("earliest retry in 1m"), "{text}");
    assert_ne!(text, "the model is unavailable: provider `driftwood` has no usable key");
    let statuses = m.key_statuses();
    assert!(statuses.iter().all(|s| s.state == KeyState::Unpaid && s.quarantined && s.attempts == 1));
    assert!(statuses.iter().all(|s| s.retry_in_ms == Some(60_000)));
}

#[tokio::test(start_paused = true)]
async fn a_model_scoped_limit_cools_only_that_key_and_a_sibling_serves() {
    let limited = |retry: Duration| {
        Reply::Error(ProviderError::ModelLimited {
            status: Some(429),
            message: "shared usage limit".into(),
            retry_after: retry,
        })
    };
    let k1 = KeyClient::new(vec![limited(Duration::from_secs(25)), Reply::Events(ok_events())]);
    let k2 = KeyClient::new(answers(4));
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    served(&route, None).await.unwrap();
    assert_eq!((k1.calls(), k2.calls()), (1, 1), "the limited key failed over to its sibling");
    let statuses = m.key_statuses();
    let s1 = statuses.iter().find(|s| s.id == "k1").unwrap();
    assert_eq!((s1.state, s1.quarantined, s1.attempts), (KeyState::Cooling, true, 0));
    assert!(s1.reason.as_deref().is_some_and(|r| r.contains("shared usage limit")), "{s1:?}");
    assert_eq!(s1.retry_in_ms, Some(25_000));
    let s2 = statuses.iter().find(|s| s.id == "k2").unwrap();
    assert_eq!((s2.state, s2.quarantined), (KeyState::Ready, false), "the sibling is not cooled");

    // The sibling keeps serving immediately: no provider-wide or route-wide cooling.
    let before = tokio::time::Instant::now();
    served(&route, None).await.unwrap();
    assert!(before.elapsed() < Duration::from_millis(500), "did not wait for the cooled key: {:?}", before.elapsed());
    assert_eq!((k1.calls(), k2.calls()), (1, 2));
    for _ in 0..2 {
        served(&route, None).await.unwrap();
    }
    assert_eq!(k1.calls(), 1);

    // Once its cooldown passes the key is eligible again.
    tokio::time::advance(Duration::from_secs(25)).await;
    served(&route, None).await.unwrap();
    assert_eq!(k1.calls(), 2, "the cooled key is ready after its wait");
    assert_eq!(m.key_statuses()[0].state, KeyState::Ready);
}

#[tokio::test(start_paused = true)]
async fn all_keys_model_limited_returns_the_model_limited_error() {
    let k1 = KeyClient::new(vec![Reply::Error(ProviderError::ModelLimited {
        status: Some(429),
        message: "shared usage limit k1".into(),
        retry_after: Duration::from_secs(20),
    })]);
    let k2 = KeyClient::new(vec![Reply::Error(ProviderError::ModelLimited {
        status: Some(429),
        message: "shared usage limit k2".into(),
        retry_after: Duration::from_secs(45),
    })]);
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    let error = route.provider.stream(simple_req(), CancellationToken::new()).await.err().unwrap();
    assert!(error.is_model_limited(), "the caller can still switch model: {error:?}");
    let statuses = m.key_statuses();
    assert_eq!((statuses[0].state, statuses[0].retry_in_ms), (KeyState::Cooling, Some(20_000)));
    assert_eq!((statuses[1].state, statuses[1].retry_in_ms), (KeyState::Cooling, Some(45_000)));
    assert_eq!((k1.calls(), k2.calls()), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_402_inside_a_stream_marks_the_key_unpaid() {
    // Pre-output: a 402 as the stream's first event is seen by the slot's first-output buffering,
    // fails over to the sibling, and marks the key unpaid without a second announcement.
    let (tx, rx) = futures::channel::mpsc::unbounded();
    tx.unbounded_send(Err(ProviderError::Status { status: 402, message: "stream 402".into(), retry_after: None }))
        .unwrap();
    drop(tx);
    let k1 = KeyClient::new(vec![Reply::Held(rx)]);
    let k2 = KeyClient::new(answers(2));
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    served(&route, None).await.unwrap();
    assert_eq!((k1.calls(), k2.calls()), (1, 1));
    let s1 = &m.key_statuses()[0];
    assert_eq!((s1.state, s1.attempts), (KeyState::Unpaid, 1));
    assert!(s1.reason.as_deref().is_some_and(|r| r.contains("stream 402")), "{s1:?}");

    // Mid-stream after output: failover is no longer possible, but the error still marks the key
    // unpaid for the next request.
    let (tx, rx) = futures::channel::mpsc::unbounded();
    tx.unbounded_send(Ok(StreamEvent::TextDelta { text: "partial".into() })).unwrap();
    tx.unbounded_send(Err(ProviderError::Api { status: Some(402), message: "quota gone".into() })).unwrap();
    drop(tx);
    let k1 = KeyClient::new(vec![Reply::Held(rx)]);
    let k2 = KeyClient::new(answers(2));
    let (m, _) = pool_models(POOL_CONFIG, &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
    let events: Vec<_> = stream.collect().await;
    assert!(events.iter().any(Result::is_err), "the post-output error reached the caller");
    assert_eq!(k2.calls(), 0, "a post-output failure is not retried on another key");
    let s1 = &m.key_statuses()[0];
    assert_eq!((s1.state, s1.attempts), (KeyState::Unpaid, 1));
    assert!(s1.reason.as_deref().is_some_and(|r| r.contains("quota gone")), "{s1:?}");
}
