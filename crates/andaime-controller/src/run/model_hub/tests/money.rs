//! The day's cap over all projects, and an account without money.

use super::*;
use andaime_core::{Usage, UsageRole};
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
        run.usage(UsageRole::Worker, "acct", "m", &usage);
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

#[tokio::test(start_paused = true)]
async fn a_key_without_money_is_left_alone_and_the_owner_hears_of_it_once() {
    let config = Config::parse(
        r#"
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
        "#,
    )
    .unwrap();
    let (budget, mut booked) = Budget::listened(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>);
    let empty = Prepaid::empty();
    let key = |id: &str, client: Arc<dyn Provider>| (("acct".to_owned(), id.to_owned()), client);
    let good = Account::new(Some(Duration::from_secs(1)));
    let clients = BTreeMap::from([key("k1", Arc::clone(&empty) as Arc<dyn Provider>), key("k2", good)]);
    let hub = ModelHub::with_pool_clients(&config, &clients, &[], budget).unwrap();
    let run = join(&hub, &config, "a", 1.0);
    for _ in 0..5 {
        turn(&run, ModelRole::Worker, Priority::Normal).await.expect("the other key answers");
    }
    assert_eq!(empty.asked(), 1, "it is left alone after its first refusal");
    assert!(hub.key_statuses()[0].quarantined, "the panel shows it");
    assert_eq!(booked.announced(), [no_money("key k1 of provider acct")]);

    tokio::time::sleep(crate::run::unpaid::TRY_EVERY).await;
    for _ in 0..5 {
        turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    }
    assert_eq!((empty.asked(), booked.announced().len()), (2, 0), "one try, and nothing new to say");

    // The owner pays, and starts a run: it need not wait for the hour.
    empty.paid.store(true, Ordering::SeqCst);
    let again = join(&hub, &config, "b", 1.0);
    for _ in 0..4 {
        turn(&again, ModelRole::Worker, Priority::Normal).await.unwrap();
    }
    assert!(empty.asked() > 2, "it is used again");
    assert!(!hub.key_statuses()[0].quarantined);
}

#[tokio::test(start_paused = true)]
async fn an_only_account_without_money_is_left_alone_too() {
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
    }
    assert_eq!(empty.asked(), 1);
    assert_eq!(booked.announced(), [no_money("provider acct")]);
    empty.paid.store(true, Ordering::SeqCst);
    tokio::time::sleep(crate::run::unpaid::TRY_EVERY).await;
    turn(&run, ModelRole::Worker, Priority::Normal).await.unwrap();
    empty.paid.store(false, Ordering::SeqCst);
    assert!(turn(&run, ModelRole::Worker, Priority::Normal).await.is_err());
    assert_eq!(booked.announced().len(), 1, "it had money meanwhile: this is news");
}
