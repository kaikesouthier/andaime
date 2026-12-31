//! Roles that a pool of keys serves: their routes, and how much they can do at once.

use super::testkit::{KeyClient, NOON, POOL_CONFIG, Reply, answers, ok_events, pool_models, simple_req};
use super::tests::names;
use super::*;
use crate::run::budget::ManualClock;
use andaime_core::StreamEvent;
use std::sync::atomic::Ordering;
use tokio::task::JoinSet;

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
        None,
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
        .replace("provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]", "provider = \"bulk\", model = \"qwen\" }]");
    let config = Config::parse(&flipped).unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap();
    m.usage(
        UsageRole::Worker,
        "yuca",
        "deepseek-v4.1-flash",
        None,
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
    m.usage(UsageRole::Plan, "yuca", "paid-model", None, &Usage { output_tokens: 10_000_000, ..Usage::default() });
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
fn streams_above_concurrency_are_rejected_and_valid_pools_keep_their_capacity() {
    let config_text = |k1: u32, k2: u32| {
        format!(
            r#"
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
            streams = {k1}
            limits = {{ max_concurrency = 2 }}
            [[providers.driftwood.keys]]
            id = "k2"
            api_key_env = "K2"
            streams = {k2}
            limits = {{ max_concurrency = 2 }}
            [roles]
            worker = {{ provider = "driftwood", model = "qwen" }}
        "#
        )
    };
    // A key may not offer more streams than its limiter allows: refused at parse time.
    let error = Config::parse(&config_text(10, 6)).unwrap_err().to_string();
    assert!(error.starts_with("providers.driftwood.keys[0].streams"), "{error}");
    assert!(error.contains("10") && error.contains("2"), "{error}");
    // Within that limit, two keys each capped at 2 concurrency grant 4 streams, not 4 per key.
    let config = Config::parse(&config_text(2, 2)).unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let k1 = KeyClient::new(vec![Reply::Events(ok_events())]);
    let k2 = KeyClient::new(vec![Reply::Events(ok_events())]);
    let clients: BTreeMap<(String, String), Arc<dyn Provider>> = BTreeMap::from([
        (("driftwood".to_owned(), "k1".to_owned()), Arc::clone(&k1) as Arc<dyn Provider>),
        (("driftwood".to_owned(), "k2".to_owned()), Arc::clone(&k2) as Arc<dyn Provider>),
    ]);
    let m = ProviderModels::with_pool_clients(&config, &clients, &[], budget).unwrap();
    let pools: Vec<u32> = m.schedulers().into_iter().map(|s| s.total).collect();
    assert_eq!(pools, [4], "two keys capped at 2 concurrency each grant 4 streams");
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
    let config = POOL_CONFIG
        .replace(
            "        streams = 10\n        [providers.driftwood.limits]",
            "        streams = 10\n        rate_scope = \"account\"\n        [providers.driftwood.limits]",
        )
        .replace("        streams = 6", "        streams = 10");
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
            streams = 1
            [providers.driftwood.limits]
            max_rps = 1
            burst = 1
            max_concurrency = 1
            [[providers.driftwood.keys]]
            id = "k1"
            api_key_env = "K1"
            streams = 1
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

/// Two keys of 64 streams each, capped at 64 concurrent streams per key.
fn wide_pool_config(slow: bool) -> String {
    let pacing = if slow { "max_rps = 0.1\n        min_rps = 0.02\n        burst = 1" } else { "max_rps = 1000" };
    format!(
        r#"
        [providers.driftwood]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen"
        streams = 64
        [providers.driftwood.limits]
        {pacing}
        max_concurrency = 64
        [[providers.driftwood.keys]]
        id = "k1"
        api_key_env = "K1"
        streams = 64
        [[providers.driftwood.keys]]
        id = "k2"
        api_key_env = "K2"
        streams = 64
        [roles]
        worker = {{ provider = "driftwood", model = "qwen" }}
        "#
    )
}

#[tokio::test(start_paused = true)]
async fn a_two_key_pool_reports_128_streams_healthy_and_64_when_one_key_is_unhealthy() {
    let healthy = || (KeyClient::new(answers(1)), KeyClient::new(answers(1)));
    let (k1, k2) = healthy();
    let (m, _) = pool_models(&wide_pool_config(false), &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    assert_eq!(m.schedulers()[0].total, 128, "64 + 64 streams");
    assert_eq!(route.provider.load().capacity, 128, "PooledProvider::load counts both healthy limiters");
    let cap = m.capacity(ModelRole::Worker);
    assert_eq!((cap.available, cap.streams, cap.agent_ceiling()), (true, 128, 256));

    let errors = [
        ("402", ProviderError::Status { status: 402, message: "no money".into(), retry_after: None }),
        ("401", ProviderError::Status { status: 401, message: "bad key".into(), retry_after: None }),
        ("403", ProviderError::Status { status: 403, message: "forbidden".into(), retry_after: None }),
        (
            "model limited",
            ProviderError::ModelLimited {
                status: Some(429),
                message: "shared usage limit".into(),
                retry_after: Duration::from_secs(30),
            },
        ),
    ];
    for (label, error) in errors {
        let k1 = KeyClient::new(vec![Reply::Error(error)]);
        let k2 = KeyClient::new(answers(1));
        let (m, _) = pool_models(&wide_pool_config(false), &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
        let route = m.routes(ModelRole::Worker).unwrap().main;
        let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
        let _: Vec<_> = stream.collect().await;
        let route = m.routes(ModelRole::Worker).unwrap().main;
        assert_eq!(route.provider.load().capacity, 64, "{label}: only the healthy key's limiter counts");
        let cap = m.capacity(ModelRole::Worker);
        assert_eq!((cap.streams, cap.agent_ceiling()), (64, 128), "{label}: role capacity falls to one key");
        assert!(!cap.congested(Duration::from_secs(60)), "{label}: no queue, not congested yet");
    }

    // Every key unhealthy: no capacity at all and autoscaling sees it as congested.
    let k1 = KeyClient::new(vec![Reply::Error(ProviderError::Status {
        status: 402,
        message: "no money".into(),
        retry_after: None,
    })]);
    let k2 = KeyClient::new(vec![Reply::Error(ProviderError::Status {
        status: 402,
        message: "no money either".into(),
        retry_after: None,
    })]);
    let (m, _) = pool_models(&wide_pool_config(false), &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    let error = route.provider.stream(simple_req(), CancellationToken::new()).await.err().unwrap();
    assert!(error.to_string().contains("earliest retry"), "{error}");
    let route = m.routes(ModelRole::Worker).unwrap().main;
    assert_eq!(route.provider.load().capacity, 0);
    let cap = m.capacity(ModelRole::Worker);
    assert_eq!(cap.streams, 0);
    assert!(cap.congested(Duration::from_secs(60)), "{cap:?}");
}

#[tokio::test(start_paused = true)]
async fn limiter_queue_with_one_unhealthy_key_counts_toward_capacity_congestion() {
    let k1 = KeyClient::new(vec![Reply::Error(ProviderError::Status {
        status: 402,
        message: "no money".into(),
        retry_after: None,
    })]);
    let k2 = KeyClient::new(answers(1));
    let (m, _) = pool_models(&wide_pool_config(true), &[("k1", Arc::clone(&k1)), ("k2", Arc::clone(&k2))]);
    let route = m.routes(ModelRole::Worker).unwrap().main;
    // Burn the healthy key's single start token and leave the unpaid key out.
    let stream = route.provider.stream(simple_req(), CancellationToken::new()).await.unwrap();
    drop(stream);
    assert_eq!(route.provider.load().capacity, 64);

    // More requests than the healthy key's capacity wait at its limiter.
    let mut tasks = JoinSet::new();
    for _ in 0..80 {
        let route = route.clone();
        tasks.spawn(async move {
            let _ = route.provider.stream(simple_req(), CancellationToken::new()).await;
        });
    }
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    let load = route.provider.load();
    assert_eq!(load.capacity, 64);
    assert!(load.queued >= 64, "limiters hold the waiting starts: {}", load.queued);
    let cap = m.capacity(ModelRole::Worker);
    assert_eq!(cap.streams, 64, "one healthy key of 64 streams");
    assert!(cap.waiting >= 64, "limiter-queued requests count as role waiting: {cap:?}");
    assert!(cap.congested(Duration::from_secs(60)), "autoscale holds when the queue reaches capacity: {cap:?}");
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}
