//! The day's cap over all projects, and an account without money.

use super::*;
use crate::run::models::KeyState;
use andaime_core::{Usage, UsageRole};
use andaime_store::Level;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[tokio::test(start_paused = true)]
async fn the_days_cap_is_one_for_all_projects_and_each_ones_part_is_known() {
    let mut config = config(8, 1000.0, 1000);
    let budget = config.budget.get_mut("acct").unwrap();
    (budget.target_dollars_per_day, budget.cap_dollars_per_day) = (2.0, 5.0);
    let (hub, mut booked) = booked_hub_of(&config, &Account::new(Some(Duration::from_secs(1))));
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    // A dollar per million.
    let spend = |run: &ProviderModels, input_tokens: u64| {
        let usage = Usage { input_tokens, ..Usage::default() };
        run.usage(UsageRole::Worker, "acct", "m", None, &usage);
    };
    spend(&a, 3_000_000);
    assert_eq!((a.spend(), b.spend()[0].dollars), (b.spend(), 3.0), "both see the account's day");
    spend(&b, 1_300_000);
    // A request may cost $0.40, and none starts once what is spent and may still be spent has
    // reached the cap. After $4.30 that is so with two under way, whoever asks.
    let turns =
        [spawn_turn(&a, ModelRole::Worker, Priority::Normal), spawn_turn(&b, ModelRole::Worker, Priority::Normal)];
    settle().await;
    let refused = turn(&b, ModelRole::Worker, Priority::Normal).await;
    assert!(matches!(refused, Err(ProviderError::Unavailable(_))), "{refused:?}");
    for turn in turns {
        turn.await.unwrap().unwrap();
    }
    spend(&b, 700_000);
    for run in [&a, &b] {
        assert!(matches!(run.routes(ModelRole::Worker), Err(Unavailable::OverBudget { .. })), "the cap holds for both");
    }
    assert_eq!(booked.by_project(), [("a".to_owned(), 1, 3_000_000), ("b".to_owned(), 2, 2_000_000)]);
}

/// An account that answers as [`Account`] while it has money, and counts who asks.
struct Prepaid {
    paid: AtomicBool,
    asked: AtomicUsize,
    account: Arc<Account>,
}

impl Prepaid {
    fn empty() -> Arc<Self> {
        let account = Account::new(Some(Duration::from_secs(1)));
        Arc::new(Self { paid: AtomicBool::new(false), asked: AtomicUsize::new(0), account })
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for Prepaid {
    fn id(&self) -> &str {
        "acct"
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.paid.load(Ordering::SeqCst) {
            return self.account.stream(req, cancel).await;
        }
        Err(ProviderError::Status { status: 402, message: "the renewal payment failed".into(), retry_after: None })
    }
}

fn no_money(of: &str) -> (&'static str, String, String) {
    ("owner", "infrastructure".into(), format!("The account of {of} has no money and refuses every request"))
}

fn recovered(of: &str) -> String {
    format!("The account of {of} answers again")
}

const POOL_UNPAID: &str = r#"
        [providers.acct]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        [providers.acct.limits]
        max_rps = 1000
        [[providers.acct.keys]]
        id = "k1"
        api_key_env = "K1"
        [[providers.acct.keys]]
        id = "k2"
        api_key_env = "K2"
        [roles]
        worker = { provider = "acct", model = "m" }
        "#;

fn pool_hub(empty: &Arc<Prepaid>) -> (Arc<ModelHub>, Booked, Config) {
    let config = Config::parse(POOL_UNPAID).unwrap();
    let (budget, booked) = Budget::listened(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>);
    let key = |id: &str, client: Arc<dyn Provider>| (("acct".to_owned(), id.to_owned()), client);
    let good = Account::new(Some(Duration::ZERO));
    let clients = BTreeMap::from([key("k1", Arc::clone(empty) as Arc<dyn Provider>), key("k2", good)]);
    let hub = ModelHub::with_pool_clients(&config, &clients, &[], budget).unwrap();
    (hub, booked, config)
}

#[tokio::test(start_paused = true)]
async fn a_key_without_money_backs_off_probes_recovers_and_the_owner_hears_once_per_episode() {
    let empty = Prepaid::empty();
    let (hub, mut booked, config) = pool_hub(&empty);
    let run = join(&hub, &config, "a", 1.0);
    turn(&run, ModelRole::Worker, Priority::Normal).await.expect("the other key answers");
    assert_eq!(empty.asked(), 1, "the first try hit the unpaid key and failed over");
    let status = &hub.key_statuses()[0];
    assert_eq!((status.state, status.quarantined, status.attempts), (KeyState::Unpaid, true, 1));
    assert!(status.reason.as_deref().is_some_and(|r| r.contains("renewal payment failed")), "{status:?}");
    assert_eq!(status.retry_in_ms, Some(60_000), "the first probe is due in a minute");
    assert!(status.retry_at_ms.is_some());
    let events = booked.events();
    assert_eq!(events.len(), 1);
    let (level, kind, subject, title, detail) = &events[0];
    assert_eq!((*level, *kind, subject.as_str()), (Level::Warn, "owner", "infrastructure"));
    let expected = no_money("key k1 of provider acct");
    assert_eq!((kind, subject, title), (&expected.0, &expected.1, &expected.2));
    assert!(detail.contains("renewal payment failed") && detail.contains("1m"), "{detail}");

    // While unpaid the key is left alone; sibling keys keep serving.
    for _ in 0..5 {
        turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    }
    assert_eq!(empty.asked(), 1);
    assert!(booked.events().is_empty(), "no repeat warning while it is skipped");

    // A new run does not reset key health: the unpaid key stays skipped.
    let other = join(&hub, &config, "b", 1.0);
    turn(&other, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(empty.asked(), 1, "an unrelated run start does not clear unpaid state");

    // After the backoff the due key is probed once ahead of healthy siblings; a 402 advances the
    // backoff without announcing again.
    tokio::time::advance(crate::run::unpaid::UNPAID_BACKOFF[0]).await;
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(empty.asked(), 2, "the probe was preferred once");
    let status = &hub.key_statuses()[0];
    assert_eq!((status.state, status.attempts), (KeyState::Unpaid, 2));
    assert_eq!(status.retry_in_ms, Some(300_000), "the second wait is five minutes");
    assert!(booked.events().is_empty(), "a failed probe is not announced again");
    for _ in 0..3 {
        turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    }
    assert_eq!(empty.asked(), 2, "the key waits for its next probe");

    tokio::time::advance(Duration::from_secs(299)).await;
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(empty.asked(), 2, "still one second before the next probe");
    tokio::time::advance(Duration::from_secs(1)).await;
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(empty.asked(), 3, "the second probe was due");
    assert_eq!(hub.key_statuses()[0].attempts, 3);
    assert_eq!(hub.key_statuses()[0].retry_in_ms, Some(900_000), "the third wait is fifteen minutes");
    assert!(booked.events().is_empty());

    // The owner pays: the probe succeeds, the key is ready and the recovery is announced once.
    empty.paid.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(900)).await;
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(empty.asked(), 4);
    let status = &hub.key_statuses()[0];
    assert_eq!(
        (status.state, status.quarantined, status.reason.clone(), status.retry_in_ms),
        (KeyState::Ready, false, None, None)
    );
    let events = booked.events();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].0, events[0].3.as_str()), (Level::Info, recovered("key k1 of provider acct").as_str()));
    assert_eq!(events[0].1, "owner");
}

#[tokio::test(start_paused = true)]
async fn a_balance_check_re_enables_an_unpaid_key() {
    let empty = Prepaid::empty();
    let (hub, mut booked, config) = pool_hub(&empty);
    let run = join(&hub, &config, "a", 1.0);
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(hub.key_statuses()[0].state, KeyState::Unpaid);
    assert_eq!(booked.events().len(), 1);

    // The balance poll finds the account funded: the unpaid episode ends without waiting.
    assert_eq!(hub.retry_unpaid_for_account("acct"), 1);
    assert_eq!(hub.retry_unpaid_for_account("acct"), 0, "already ready");
    assert_eq!(hub.key_statuses()[0].state, KeyState::Ready);
    let events = booked.events();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].0, events[0].3.as_str()), (Level::Info, recovered("key k1 of provider acct").as_str()));

    empty.paid.store(true, Ordering::SeqCst);
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(empty.asked(), 2, "the re-enabled key served without waiting for the backoff");
}

#[tokio::test(start_paused = true)]
async fn an_only_account_without_money_is_left_alone_with_backoff_probes_too() {
    let config = Config::parse(
        r#"
        [providers.acct]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        [providers.acct.limits]
        max_rps = 1000
        [roles]
        worker = { provider = "acct", model = "m" }
        "#,
    )
    .unwrap();
    let (budget, mut booked) = Budget::listened(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>);
    let empty = Prepaid::empty();
    let clients = BTreeMap::from([("acct".to_owned(), Arc::clone(&empty) as Arc<dyn Provider>)]);
    let hub = ModelHub::with_clients(&config, clients, &[], budget).unwrap();
    let run = join(&hub, &config, "a", 1.0);
    for _ in 0..3 {
        let error = turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap_err();
        assert!(error.is_route_unavailable(), "another model takes over at once: {error}");
        assert!(error.to_string().contains("provider `acct`"), "{error}");
        assert!(error.to_string().contains("earliest retry"), "{error}");
        assert!(error.to_string().contains("1m"), "{error}");
    }
    assert_eq!(empty.asked(), 1);
    let events = booked.events();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].0, events[0].3.as_str()), (Level::Warn, no_money("provider acct").2.as_str()));
    assert!(events[0].4.contains("renewal payment failed") && events[0].4.contains("1m"), "{}", events[0].4);

    // A new run does not reset the legacy account's unpaid state.
    let other = join(&hub, &config, "b", 1.0);
    assert!(turn(&other, ModelRole::Worker, Priority::Normal).await.is_err());
    assert_eq!(empty.asked(), 1, "no reset on run start");
    assert!(booked.events().is_empty());

    // The due probe runs, fails with another 402, and backs off without another warning.
    tokio::time::advance(crate::run::unpaid::UNPAID_BACKOFF[0]).await;
    let error = turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap_err();
    assert!(error.is_route_unavailable(), "{error}");
    assert!(error.to_string().contains("earliest retry in 5m"), "{error}");
    assert_eq!(empty.asked(), 2);
    assert!(booked.events().is_empty());

    // Paid: the next probe succeeds and announces recovery once.
    empty.paid.store(true, Ordering::SeqCst);
    tokio::time::advance(crate::run::unpaid::UNPAID_BACKOFF[1]).await;
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    let events = booked.events();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].0, events[0].3.as_str()), (Level::Info, recovered("provider acct").as_str()));

    // Unpaid again is a new episode: one warning, not silence.
    empty.paid.store(false, Ordering::SeqCst);
    assert!(turn(&run, ModelRole::Worker, Priority::Normal).await.is_err());
    assert_eq!(empty.asked(), 4);
    let events = booked.events();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].0, events[0].3.as_str()), (Level::Warn, no_money("provider acct").2.as_str()));
}

#[tokio::test(start_paused = true)]
async fn a_known_unpaid_legacy_account_takes_no_limiter_token_or_wait() {
    let config = Config::parse(
        r#"
        [providers.acct]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        [providers.acct.limits]
        max_rps = 0.1
        min_rps = 0.02
        burst = 1
        max_concurrency = 64
        [roles]
        worker = { provider = "acct", model = "m" }
        "#,
    )
    .unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>));
    let empty = Prepaid::empty();
    let clients = BTreeMap::from([("acct".to_owned(), Arc::clone(&empty) as Arc<dyn Provider>)]);
    let hub = ModelHub::with_clients(&config, clients, &[], budget).unwrap();
    let run = join(&hub, &config, "a", 1.0);
    assert!(turn(&run, ModelRole::Worker, Priority::Normal).await.is_err());
    assert_eq!(empty.asked(), 1);
    let before = tokio::time::Instant::now();
    let error = turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap_err();
    assert!(error.is_route_unavailable(), "{error}");
    assert_eq!(before.elapsed(), Duration::ZERO, "the unpaid account did not wait for a limiter token");
    assert_eq!(empty.asked(), 1, "and the provider was not called");
}
