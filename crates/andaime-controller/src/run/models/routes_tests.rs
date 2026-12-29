//! Roles that a pool of keys serves: their routes, and how much they can do at once.

use super::testkit::{KeyClient, NOON, POOL_CONFIG, Reply, ok_events, pool_models, simple_req};
use super::tests::names;
use super::*;
use crate::run::budget::ManualClock;
use andaime_core::StreamEvent;
use std::sync::atomic::Ordering;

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
    m.usage(UsageRole::Worker, "yuca", "deepseek-v4.1-flash", &Usage { output_tokens: 10_000_000, ..Usage::default() });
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
        .replace("provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]", "provider = \"bulk\", model = \"qwen\" }]");
    let config = Config::parse(&flipped).unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap();
    m.usage(UsageRole::Worker, "yuca", "deepseek-v4.1-flash", &Usage { output_tokens: 10_000_000, ..Usage::default() });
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
