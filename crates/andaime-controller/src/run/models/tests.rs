//! Which provider serves which role, and what becomes of it at the cap.

use super::testkit::{CONFIG, NOON, env};
use super::*;
use crate::run::budget::{Clock, ManualClock};
use std::collections::HashMap;

fn models(env: &Env) -> (ProviderModels, Arc<ManualClock>) {
    let config = Config::parse(CONFIG).unwrap();
    let clock = ManualClock::new(NOON);
    let budget = Arc::new(Budget::new(&config, env, Arc::clone(&clock) as Arc<dyn Clock>));
    (ProviderModels::new(&config, env, &[], budget).unwrap(), clock)
}

fn cap(m: &ProviderModels) {
    m.usage(
        UsageRole::Plan,
        "deepseek",
        "deepseek-flash",
        None,
        &Usage { output_tokens: 2_500_000, ..Usage::default() },
    );
}

pub(super) fn names(r: &ModelRoute) -> (String, String) {
    (r.provider.id().to_owned(), r.model.clone())
}

#[test]
fn roles_route_to_their_providers() {
    let (m, _) = models(&env());
    let overseer = m.routes(ModelRole::Overseer).unwrap();
    assert_eq!(names(&overseer.main), ("deepseek".into(), "deepseek-v4-pro".into()));
    assert_eq!((overseer.main.context_window, overseer.main.max_tokens), (128_000, 16_000));
    assert!(overseer.fallback.is_none() && overseer.rescue.is_none());
    let worker = m.routes(ModelRole::Worker).unwrap();
    assert_eq!(names(&worker.main), ("driftwood".into(), "qwen-3.8-max".into()));
    assert_eq!(names(worker.fallback.as_ref().unwrap()), ("driftwood2".into(), "qwen-4-max".into()));
    assert_eq!(names(worker.rescue.as_ref().unwrap()), ("driftwood".into(), "kimi-k3".into()));
    assert_eq!(worker.main.scheduler.pool(), "driftwood");
    assert!(
        Arc::ptr_eq(&worker.main.scheduler, &worker.fallback.as_ref().unwrap().scheduler),
        "providers of one account share its pool"
    );
    assert!(!Arc::ptr_eq(&worker.main.breaker, &worker.fallback.as_ref().unwrap().breaker), "one breaker per provider");
    assert_eq!(names(&m.routes(ModelRole::Master).unwrap().main), ("deepseek".into(), "deepseek-flash".into()));
}

#[test]
fn planner_and_audit_roles_fall_back_to_the_master_and_can_be_split() {
    let (m, _) = models(&env());
    for role in [ModelRole::Planner, ModelRole::Audit] {
        let r = m.routes(role).unwrap();
        let master = m.routes(ModelRole::Master).unwrap();
        assert_eq!(names(&r.main), names(&master.main), "{role:?} defaults to the master's routes");
        assert_eq!(
            r.fallback.as_ref().map(names),
            master.fallback.as_ref().map(names),
            "{role:?} takes the master's fallback when unset"
        );
    }
    // At the cap the master-like roles move to the worker model, including planner/audit.
    cap(&m);
    for role in [ModelRole::Master, ModelRole::Planner, ModelRole::Audit] {
        assert_eq!(
            names(&m.routes(role).unwrap().main),
            ("driftwood".into(), "qwen-3.8-max".into()),
            "{role:?} moves to the worker model at the cap"
        );
    }
    assert_eq!(m.role_model(ModelRole::Planner).unwrap().provider, "deepseek");
    assert_eq!(m.role_model(ModelRole::Planner).unwrap().state, SpendState::Capped);

    // Explicit planner/audit routes use their own provider and are unaffected by the
    // master's cap when their own provider is unbudgeted.
    let split = CONFIG.replace(
        "[roles.worker]",
        "[roles.planner]\nprovider = \"driftwood\"\nmodel = \"qwen-3.8-max\"\n\
         [roles.audit]\nprovider = \"driftwood2\"\nmodel = \"qwen-4-max\"\n[roles.worker]",
    );
    let config = Config::parse(&split).unwrap();
    let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &env(), &[], budget).unwrap();
    assert_eq!(names(&m.routes(ModelRole::Planner).unwrap().main), ("driftwood".into(), "qwen-3.8-max".into()));
    assert_eq!(names(&m.routes(ModelRole::Audit).unwrap().main), ("driftwood2".into(), "qwen-4-max".into()));
    assert_eq!(names(&m.routes(ModelRole::Master).unwrap().main), ("deepseek".into(), "deepseek-flash".into()));
    cap(&m);
    assert_eq!(
        names(&m.routes(ModelRole::Planner).unwrap().main),
        ("driftwood".into(), "qwen-3.8-max".into()),
        "an explicit unbudgeted planner route is not moved by the master's cap"
    );
    assert_eq!(names(&m.routes(ModelRole::Audit).unwrap().main), ("driftwood2".into(), "qwen-4-max".into()));
}

#[tokio::test]
async fn a_pool_shared_with_control_roles_reserves_a_stream_for_control_turns() {
    let shared = r#"
            [providers.p]
            base_url = "http://127.0.0.1:9/v1"
            model = "m"
            streams = 2
            [roles.master]
            provider = "p"
            model = "m"
            [roles.worker]
            provider = "p"
            model = "m"
        "#;
    let config = Config::parse(shared).unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &Env::default(), &[], budget).unwrap();
    let worker = m.routes(ModelRole::Worker).unwrap().main;
    let audit = m.routes(ModelRole::Audit).unwrap().main;
    assert!(Arc::ptr_eq(&worker.scheduler, &audit.scheduler), "one pool for the account");
    assert_eq!(worker.scheduler.control_reserve(), 1);
    let scheduler = Arc::clone(&worker.scheduler);
    let ticket = |agent: &str, priority: andaime_agent::Priority| andaime_agent::Ticket {
        agent: agent.into(),
        what: "turn".into(),
        priority,
        unblocks: 0,
    };
    let held = scheduler.acquire(ticket("master-plan", andaime_agent::Priority::Path)).await;
    let mut second = Box::pin(scheduler.acquire(ticket("master-plan-2", andaime_agent::Priority::Path)));
    assert!(
        tokio::time::timeout(Duration::from_millis(1), second.as_mut()).await.is_err(),
        "non-control turns cannot take the reserved control stream"
    );
    let control = tokio::time::timeout(
        Duration::from_millis(1),
        scheduler.acquire(ticket("master-audit", andaime_agent::Priority::Control)),
    )
    .await
    .expect("control takes the reserved stream");
    drop(held);
    let second = tokio::time::timeout(Duration::from_millis(1), second.as_mut())
        .await
        .expect("the waiting planner proceeds beside the audit once a stream is free");
    drop(second);
    drop(control);
    assert_eq!(scheduler.snapshot().in_use, 0);
}

#[test]
fn limiter_snapshots_and_telemetry_are_exposed_through_models() {
    let (m, _) = models(&env());
    assert_eq!(m.limiter_snapshots().len(), 2);
    let telemetry = m.limit_telemetry();
    assert_eq!(telemetry.len(), 2);
    assert!(telemetry.iter().all(|t| t.effective_concurrency == t.max_concurrency));
    let limiter = m.limiters().into_iter().find(|l| l.account() == "deepseek").unwrap();
    limiter.on_concurrency_limited_with_limit(Some(1));
    let telemetry = m.limit_telemetry();
    let ds = telemetry.iter().find(|t| t.account == "deepseek").unwrap();
    assert_eq!((ds.effective_concurrency, ds.max_concurrency), (1, 64));
    assert_eq!(ds.concurrency_limited_15m, 1);
    assert!(
        m.limiter_snapshots().iter().all(|s| s.provider == "deepseek" || s.provider == "driftwood"),
        "every account limiter has a snapshot"
    );
}

#[test]
fn each_account_has_one_pool_of_its_streams() {
    let (m, _) = models(&env());
    let pools: Vec<(String, u32)> = m.schedulers().into_iter().map(|s| (s.pool, s.total)).collect();
    assert_eq!(pools, [("deepseek".to_owned(), 4), ("driftwood".to_owned(), 24)]);
    assert_eq!(m.limiters().len(), 2);
    assert_eq!(m.breakers().len(), 3);
    assert!(m.scheduler("driftwood").is_some() && m.scheduler("driftwood2").is_none());
}

#[test]
fn at_the_cap_masters_move_and_the_control_roles_stop() {
    let (m, clock) = models(&env());
    assert!(!m.masters_moved());
    cap(&m);
    assert_eq!(m.spend_state("deepseek"), SpendState::Capped);
    assert!(m.masters_moved());
    let over = Unavailable::OverBudget { provider: "deepseek".into() };
    assert_eq!(m.routes(ModelRole::Overseer).unwrap_err(), over);
    assert_eq!(m.routes(ModelRole::Desk).unwrap_err(), over, "the desk calls no model past the cap");
    assert_eq!(m.routes(ModelRole::Watchdog).unwrap_err(), over);
    let master = m.routes(ModelRole::Master).unwrap();
    assert_eq!(names(&master.main), ("driftwood".into(), "qwen-3.8-max".into()), "masters get the worker model");
    assert_eq!(names(&m.routes(ModelRole::Worker).unwrap().main), ("driftwood".into(), "qwen-3.8-max".into()));
    let spend = m.spend();
    assert_eq!((spend.len(), spend[0].state), (1, SpendState::Capped));
    // The next UTC day the control roles are back.
    clock.advance(Duration::from_secs(86_400));
    assert_eq!(names(&m.routes(ModelRole::Overseer).unwrap().main), ("deepseek".into(), "deepseek-v4-pro".into()));
    assert!(!m.masters_moved());
}

#[test]
fn a_capped_primary_with_an_uncapped_pool_route_keeps_masters_on_the_pool_route() {
    let cfg = CONFIG.replace(
        "fallback = { provider = \"driftwood\", model = \"qwen-4-max\" }\n        [roles.worker]",
        "pool = [{ provider = \"driftwood\", model = \"qwen-3.8-max\" }]\n        \
         fallback = { provider = \"driftwood\", model = \"qwen-4-max\" }\n        [roles.worker]",
    );
    let config = Config::parse(&cfg).unwrap();
    let clock = ManualClock::new(NOON);
    let budget = Arc::new(Budget::new(&config, &env(), Arc::clone(&clock) as Arc<dyn Clock>));
    let m = ProviderModels::new(&config, &env(), &[], budget).unwrap();
    cap(&m);
    assert!(!m.masters_moved(), "an uncapped pool route keeps the masters in place");
    let master = m.routes(ModelRole::Master).unwrap();
    assert_eq!(names(&master.main), ("driftwood".into(), "qwen-3.8-max".into()));
    assert!(master.pool.is_empty());
    let role = m.role_model(ModelRole::Master).unwrap();
    assert_eq!(role.state, SpendState::Capped);
    assert!(role.pool_available, "the pool route keeps the role going while the primary is capped");
}

#[test]
fn worker_capacity_reports_streams_spend_and_refusals() {
    let (m, _) = models(&env());
    let worker = m.capacity(ModelRole::Worker);
    assert_eq!(
        (
            worker.available,
            worker.spend,
            worker.budgeted,
            worker.streams,
            worker.in_use,
            worker.waiting,
            worker.longest_wait_ms
        ),
        (true, SpendState::Normal, false, 24, 0, 0, 0)
    );
    cap(&m);
    // The master's own provider is capped (and routes falls back to the worker route):
    // the spend state is still reported, and a refused role is unavailable with spend Capped.
    let master = m.capacity(ModelRole::Master);
    assert_eq!(
        (master.available, master.spend, master.budgeted, master.streams),
        (true, SpendState::Capped, true, 24),
        "a master capped onto the worker route still reports its own capped budget"
    );
    let overseer = m.capacity(ModelRole::Overseer);
    assert_eq!(
        (overseer.available, overseer.spend, overseer.budgeted, overseer.streams),
        (false, SpendState::Capped, true, 0),
        "a refused role reports its capped spend, not just no model"
    );

    // A role with no client/provider is unavailable and normal.
    let config = Config::parse("[providers.p]\nbase_url = \"http://127.0.0.1:9\"\nmodel = \"m\"").unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &Env::default(), &[], budget).unwrap();
    let none = m.capacity(ModelRole::Worker);
    assert_eq!((none.available, none.spend, none.budgeted, none.streams), (false, SpendState::Normal, false, 0));
}

struct DummyProvider;

#[async_trait]
impl Provider for DummyProvider {
    fn id(&self) -> &str {
        "dummy"
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        Err(ProviderError::Cancelled)
    }
}

struct TwoRoutes {
    main: ModelRoute,
    second: ModelRoute,
}

impl Models for TwoRoutes {
    fn routes(&self, _: ModelRole) -> Result<Routes, Unavailable> {
        Ok(Routes { main: self.main.clone(), fallback: None, rescue: None, pool: vec![self.second.clone()] })
    }

    fn usage(&self, _: UsageRole, _: &str, _: &str, _: Option<&str>, _: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

#[test]
fn capacity_counts_a_shared_scheduler_pool_once() {
    let scheduler = Scheduler::new("shared", 6, Duration::from_secs(60));
    let provider: Arc<dyn Provider> = Arc::new(DummyProvider);
    let route = |model: &str| ModelRoute {
        provider: Arc::clone(&provider),
        model: model.into(),
        scheduler: Arc::clone(&scheduler),
        breaker: Arc::new(andaime_agent::Breaker::new("dummy", BreakerConfig::default())),
        accepts_images: false,
        context_window: 10_000,
        max_tokens: 1_000,
    };
    let double = TwoRoutes { main: route("m1"), second: route("m2") };
    let counted = double.capacity(ModelRole::Worker);
    assert_eq!(
        (counted.available, counted.streams, counted.in_use, counted.waiting),
        (true, 6, 0, 0),
        "two routes sharing one scheduler count its streams once"
    );
}

#[test]
fn a_role_on_an_unbudgeted_provider_is_not_limited_by_another_budget() {
    let cfg = CONFIG.replace(
        r#"overseer = { provider = "deepseek", model = "deepseek-v4-pro" }"#,
        r#"overseer = { provider = "driftwood", model = "qwen-3.8-max" }"#,
    );
    let config = Config::parse(&cfg).unwrap();
    let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &env(), &[], budget).unwrap();
    cap(&m);
    let overseer = m.role_model(ModelRole::Overseer).unwrap();
    assert_eq!(
        overseer,
        RoleModel {
            provider: "driftwood".into(),
            model: "qwen-3.8-max".into(),
            state: SpendState::Normal,
            budgeted: false,
            pool_available: false,
        }
    );
    assert!(m.routes(ModelRole::Overseer).is_ok(), "the capped deepseek budget does not stop it");
    assert!(m.routes(ModelRole::Master).is_ok(), "the master falls back to the worker model");
    assert_eq!(m.role_model(ModelRole::Master).unwrap().state, SpendState::Capped);
    assert!(m.role_model(ModelRole::Desk).is_some(), "the desk takes the overseer's unbudgeted model");
}

#[test]
fn a_provider_without_its_key_or_endpoint_is_left_out() {
    let no_key = Env::new(HashMap::from([("T1_MODELS_DS_URL".to_owned(), "http://127.0.0.1:9".to_owned())]));
    let (m, _) = models(&no_key);
    assert_eq!(m.routes(ModelRole::Overseer).unwrap_err(), Unavailable::NotConfigured(ModelRole::Overseer));
    assert!(m.routes(ModelRole::Worker).is_ok());
    assert!(!format!("{m:?}").contains("sk-t1"));
    let (m, _) = models(&Env::default());
    assert_eq!(m.routes(ModelRole::Watchdog).unwrap_err(), Unavailable::NotConfigured(ModelRole::Watchdog));
}

#[test]
fn a_role_without_models_is_not_configured() {
    let config = Config::parse("[providers.p]\nbase_url = \"http://127.0.0.1:9\"\nmodel = \"m\"").unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &Env::default(), &[], budget).unwrap();
    for role in crate::config::MODEL_ROLES {
        assert_eq!(m.routes(role).unwrap_err(), Unavailable::NotConfigured(role));
    }
}

#[test]
fn given_limiters_are_shared() {
    let config = Config::parse(CONFIG).unwrap();
    let limiter = Limiter::new("driftwood", config.providers["driftwood"].limits.clone()).unwrap();
    let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
    let m = ProviderModels::new(&config, &env(), &[Arc::clone(&limiter)], budget).unwrap();
    assert!(m.limiters().iter().any(|l| Arc::ptr_eq(l, &limiter)));
}
