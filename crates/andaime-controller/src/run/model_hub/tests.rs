//! Several projects' runs on one [`ModelHub`], on tokio's paused clock with a client that watches
//! what the account sees.

use super::*;
use crate::run::budget::{Booked, Clock, ManualClock};
use crate::run::{Models, Unavailable};
use andaime_agent::{Priority, Ticket};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, SlotGuard, SlotSource, current_share};
use async_trait::async_trait;
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const NOON: i64 = 1_766_491_200_000;

/// What an account saw.
#[derive(Default)]
struct Seen {
    /// Open answers now, by project.
    open: BTreeMap<String, u32>,
    most_open: u32,
    /// When each answer began, and for which project.
    starts: Vec<(Instant, String)>,
    /// Seconds of open answers, by project.
    held: BTreeMap<String, f64>,
}

/// A client whose answers take `lasts` each; without it they say nothing and never end.
struct Account {
    seen: Arc<Mutex<Seen>>,
    lasts: Option<Duration>,
}

/// One open answer.
struct Open {
    seen: Arc<Mutex<Seen>>,
    project: String,
    since: Instant,
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut seen = self.seen.lock().unwrap();
        *seen.open.get_mut(&self.project).unwrap() -= 1;
        *seen.held.entry(self.project.clone()).or_default() += self.since.elapsed().as_secs_f64();
    }
}

impl Account {
    fn new(lasts: Option<Duration>) -> Arc<Self> {
        Arc::new(Self { seen: Arc::default(), lasts })
    }

    /// The starts of `project`.
    fn starts(&self, project: &str) -> usize {
        self.seen.lock().unwrap().starts.iter().filter(|(_, p)| p == project).count()
    }

    fn held(&self, project: &str) -> f64 {
        self.seen.lock().unwrap().held.get(project).copied().unwrap_or(0.0)
    }

    fn most_open(&self) -> u32 {
        self.seen.lock().unwrap().most_open
    }
}

#[async_trait]
impl Provider for Account {
    fn id(&self) -> &str {
        "acct"
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        let project = current_share().name().to_string();
        let open = {
            let mut seen = self.seen.lock().unwrap();
            *seen.open.entry(project.clone()).or_default() += 1;
            seen.most_open = seen.most_open.max(seen.open.values().sum());
            seen.starts.push((Instant::now(), project.clone()));
            Open { seen: Arc::clone(&self.seen), project, since: Instant::now() }
        };
        let Some(lasts) = self.lasts else {
            return Ok(futures::stream::pending().map(move |event| (&open, event).1).boxed());
        };
        let said = futures::stream::iter([Ok(StreamEvent::TextDelta { text: "hi".into() })]);
        let done = futures::stream::once(async move {
            tokio::time::sleep(lasts).await;
            drop(open);
            Ok(StreamEvent::Finish { reason: FinishReason::Stop })
        });
        Ok(said.chain(done).boxed())
    }
}

/// The slots of one turn, as a session takes them.
struct Turn {
    scheduler: Arc<Scheduler>,
    ticket: Ticket,
}

#[async_trait]
impl SlotSource for Turn {
    async fn acquire(&self, cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            stream = self.scheduler.acquire(self.ticket.clone()) => Some(Box::new(stream)),
        }
    }
}

fn request() -> ChatRequest {
    ChatRequest {
        model: "m".into(),
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: Some(200_000),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    }
}

/// One turn of an agent, to its end.
async fn turn(models: &ProviderModels, role: ModelRole, priority: Priority) -> Result<(), ProviderError> {
    let route = models.routes(role).expect("the role has a model").main;
    let ticket = Ticket { agent: "builder-01".into(), what: "a task".into(), priority, unblocks: 0 };
    let slots: Arc<dyn SlotSource> = Arc::new(Turn { scheduler: Arc::clone(&route.scheduler), ticket });
    let mut events = route.provider.stream_with_slot(request(), CancellationToken::new(), Some(slots)).await?;
    while let Some(event) = events.next().await {
        event?;
    }
    Ok(())
}

fn spawn_turn(
    models: &Arc<ProviderModels>,
    role: ModelRole,
    priority: Priority,
) -> JoinHandle<Result<(), ProviderError>> {
    let models = Arc::clone(models);
    tokio::spawn(async move { turn(&models, role, priority).await })
}

/// `n` workers of a project that take turn after turn until the set is dropped.
fn workers(set: &mut JoinSet<()>, models: &Arc<ProviderModels>, n: usize) {
    for _ in 0..n {
        let models = Arc::clone(models);
        set.spawn(async move { while turn(&models, ModelRole::Worker, Priority::Normal).await.is_ok() {} });
    }
}

/// Lets every task run until all of them wait.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

fn config(streams: u32, max_rps: f64, burst: u32) -> Config {
    Config::parse(&format!(
        r#"
        [providers.acct]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        streams = {streams}
        [providers.acct.limits]
        max_concurrency = {streams}
        max_rps = {max_rps}
        burst = {burst}
        [providers.acct.prices]
        input_cache_hit = 0.1
        input_cache_miss = 1.0
        output = 2.0
        [budget.acct]
        target_dollars_per_day = 1000.0
        cap_dollars_per_day = 5000.0
        [roles]
        worker = {{ provider = "acct", model = "m", allow_budgeted = true }}
        "#
    ))
    .unwrap()
}

fn hub_of(config: &Config, client: &Arc<Account>) -> Arc<ModelHub> {
    hub_with(config, client, Arc::new(Budget::new(config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>)))
}

/// The hub, and what its budget books.
fn booked_hub_of(config: &Config, client: &Arc<Account>) -> (Arc<ModelHub>, Booked) {
    let (budget, booked) = Budget::listened(config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>);
    (hub_with(config, client, budget), booked)
}

fn hub_with(config: &Config, client: &Arc<Account>, budget: Arc<Budget>) -> Arc<ModelHub> {
    let clients = BTreeMap::from([("acct".to_owned(), Arc::clone(client) as Arc<dyn Provider>)]);
    ModelHub::with_clients(config, clients, &[], budget).unwrap()
}

fn join(hub: &Arc<ModelHub>, config: &Config, project: &str, weight: f64) -> Arc<ProviderModels> {
    Arc::new(hub.join(&config.roles, Share::new(project, weight), &Tie::default()).unwrap())
}

/// The account's streams and starts are all back, and nobody is in a line.
fn assert_unused(hub: &ModelHub) {
    assert_eq!(hub.shares(), [], "no project holds or wants a stream");
    for pool in hub.schedulers() {
        assert_eq!((pool.in_use, pool.waiting.len()), (0, 0), "{}", pool.pool);
    }
    for limiter in hub.limiters() {
        let now = limiter.snapshot();
        assert_eq!((now.in_use, now.queued_bulk, now.queued_control), (0, 0, 0), "{}", now.provider);
    }
}

#[tokio::test(start_paused = true)]
async fn projects_together_never_pass_what_the_account_allows() {
    let (streams, rate, burst) = (6, 2.0, 3);
    for projects in [2, 3] {
        let config = config(streams, rate, burst);
        let client = Account::new(Some(Duration::from_millis(4_100)));
        let hub = hub_of(&config, &client);
        let runs: Vec<_> = (0..projects).map(|i| join(&hub, &config, &format!("p{i}"), 1.0)).collect();
        let mut set = JoinSet::new();
        for run in &runs {
            workers(&mut set, run, 20);
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
        set.shutdown().await;

        assert_eq!(client.most_open(), streams, "{projects} projects: all of the streams, and none more");
        let starts: Vec<Instant> = client.seen.lock().unwrap().starts.iter().map(|(at, _)| *at).collect();
        assert!(starts.len() > 150, "{}", starts.len());
        for (i, from) in starts.iter().enumerate() {
            for (n, to) in starts[i..].iter().enumerate() {
                let allowed = f64::from(burst) + rate * (*to - *from).as_secs_f64() + 0.01;
                assert!((n + 1) as f64 <= allowed, "{} starts in {:?}", n + 1, *to - *from);
            }
        }
        settle().await;
        assert_unused(&hub);
    }
}

#[tokio::test(start_paused = true)]
async fn a_project_with_few_agents_gets_its_part_and_the_other_the_rest() {
    let config = config(8, 1000.0, 1000);
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&config, &client);
    let (many, few) = (join(&hub, &config, "many", 1.0), join(&hub, &config, "few", 1.0));
    let mut set = JoinSet::new();
    // Alone, a project has the whole account.
    workers(&mut set, &many, 60);
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    let alone = client.held("many");
    assert!(alone > 79.0, "all 8 streams while nobody else wants one: {alone}");
    // Two agents want less than half of it: they get all they ask for, the other keeps the rest.
    workers(&mut set, &few, 2);
    tokio::time::sleep(Duration::from_secs(40)).await;
    let (many_held, few_held) = (client.held("many") - alone, client.held("few"));
    // An agent's stream goes to whoever waits when its turn ends, so its next turn may wait for
    // another to come back. By numbers alone, 2 of 62 agents would get 10 of these 320 seconds.
    assert!(few_held > 0.8 * 2.0 * 40.0, "2 streams for 40 s, nearly: {few_held}");
    assert!(many_held + few_held > 8.0 * 39.0, "no stream stays empty: {many_held} + {few_held}");
    set.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn weights_divide_the_streams_and_the_starts() {
    // Streams are what is short.
    let short_of_streams = config(8, 1000.0, 1000);
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&short_of_streams, &client);
    let (heavy, light) = (join(&hub, &short_of_streams, "heavy", 3.0), join(&hub, &short_of_streams, "light", 1.0));
    let mut set = JoinSet::new();
    workers(&mut set, &light, 30);
    workers(&mut set, &heavy, 30);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let ratio = client.held("heavy") / client.held("light");
    assert!((2.7..3.3).contains(&ratio), "6 streams to 2: {ratio}");
    set.shutdown().await;

    // Starts are: every agent has a stream, and they wait for the rate.
    let short_of_starts = config(60, 2.0, 1);
    let client = Account::new(Some(Duration::from_millis(50)));
    let hub = hub_of(&short_of_starts, &client);
    let (heavy, light) = (join(&hub, &short_of_starts, "heavy", 3.0), join(&hub, &short_of_starts, "light", 1.0));
    let mut set = JoinSet::new();
    workers(&mut set, &light, 30);
    workers(&mut set, &heavy, 30);
    tokio::time::sleep(Duration::from_secs(120)).await;
    let (heavy, light) = (client.starts("heavy"), client.starts("light"));
    assert!((170..=190).contains(&heavy) && (55..=70).contains(&light), "{heavy} to {light} of 240 starts");
    set.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_control_turn_goes_before_the_workers_of_every_project() {
    let mut config = config(1, 1000.0, 1000);
    config.roles.overseer = config.roles.worker.clone();
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&config, &client);
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    let first = spawn_turn(&a, ModelRole::Worker, Priority::Normal);
    settle().await;
    let waiting: Vec<_> = [&a, &b, &a, &b].map(|run| spawn_turn(run, ModelRole::Worker, Priority::Normal)).into();
    settle().await;
    let control = spawn_turn(&a, ModelRole::Overseer, Priority::Control);
    settle().await;
    let begun = Instant::now();
    first.await.unwrap().unwrap();
    control.await.unwrap().unwrap();
    assert_eq!(begun.elapsed(), Duration::from_secs(2), "right after the turn that was under way");
    for turn in waiting {
        turn.await.unwrap().unwrap();
    }
    let order: Vec<String> = client.seen.lock().unwrap().starts.iter().skip(2).map(|(_, p)| p.clone()).collect();
    assert_eq!(order, ["b", "a", "b", "a"], "the workers take turns, the project that had none first");
}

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

#[tokio::test(start_paused = true)]
async fn a_run_that_ends_while_it_waits_and_streams_leaves_nothing_behind() {
    let mut config = config(1, 1000.0, 1000);
    // A request may cost $0.40: a reservation left behind would refuse the next.
    config.budget.get_mut("acct").unwrap().cap_dollars_per_day = 0.3;
    let client = Account::new(Some(Duration::from_secs(3600)));
    let hub = hub_of(&config, &client);
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    let of_a: Vec<_> = (0..3).map(|_| spawn_turn(&a, ModelRole::Worker, Priority::Normal)).collect();
    settle().await;
    let of_b = spawn_turn(&b, ModelRole::Worker, Priority::Normal);
    settle().await;
    let pool = hub.schedulers().remove(0);
    assert_eq!((pool.in_use, pool.waiting.len()), (1, 3), "one streams, two of its own and one of b wait");

    a.close();
    for turn in of_a {
        assert!(matches!(turn.await.unwrap(), Err(ProviderError::Cancelled)));
    }
    settle().await;
    let used: Vec<_> = hub.shares().into_iter().map(|(_, s)| (s.project, s.in_use, s.waiting)).collect();
    assert_eq!(used, [("b".to_owned(), 1, 0)], "its stream went to the one that waited");
    assert_eq!(client.starts("b"), 1, "and its reservation went back, so the request was admitted");
    let late = turn(&a, ModelRole::Worker, Priority::Normal).await;
    assert!(matches!(late, Err(ProviderError::Cancelled)), "a run that ended asks for nothing more");

    // Dropped, as a run that failed to start is: the same.
    drop(b);
    of_b.abort();
    let _ = of_b.await;
    settle().await;
    assert_unused(&hub);
}

#[tokio::test(start_paused = true)]
async fn a_run_that_ends_while_it_waits_for_a_start_leaves_the_line() {
    let config = config(4, 0.25, 1);
    let hub = hub_of(&config, &Account::new(Some(Duration::from_millis(10))));
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    turn(&a, ModelRole::Worker, Priority::Normal).await.unwrap();
    let of_a: Vec<_> = (0..3).map(|_| spawn_turn(&a, ModelRole::Worker, Priority::Normal)).collect();
    settle().await;
    let of_b = spawn_turn(&b, ModelRole::Worker, Priority::Normal);
    settle().await;
    assert_eq!(hub.limiters()[0].snapshot().queued_bulk, 4);
    a.close();
    for turn in of_a {
        assert!(matches!(turn.await.unwrap(), Err(ProviderError::Cancelled)));
    }
    settle().await;
    assert_eq!(hub.limiters()[0].snapshot().queued_bulk, 1);
    of_b.await.unwrap().unwrap();
    settle().await;
    assert_unused(&hub);
}

/// Its session never sees such an attempt, so the provider layer books it: on the project's share.
#[tokio::test(start_paused = true)]
async fn an_attempt_dropped_while_it_is_out_counts_for_its_project() {
    let config = config(4, 1000.0, 1000);
    let (hub, mut booked) = booked_hub_of(&config, &Account::new(None));
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    let of_a = spawn_turn(&a, ModelRole::Worker, Priority::Normal);
    let of_b = spawn_turn(&b, ModelRole::Worker, Priority::Normal);
    settle().await;
    of_a.abort();
    let _ = of_a.await;
    b.close();
    assert!(matches!(of_b.await.unwrap(), Err(ProviderError::Cancelled)));
    let used: Vec<_> = booked.by_project().into_iter().map(|(project, requests, _)| (project, requests)).collect();
    assert_eq!(used, [("a".to_owned(), 1), ("b".to_owned(), 1)]);
    settle().await;
    assert_unused(&hub);
}

#[test]
fn the_control_reserve_lasts_as_long_as_a_run_with_a_control_role() {
    let workers = config(4, 1000.0, 1000);
    let mut control = workers.clone();
    control.roles.overseer = control.roles.worker.clone();
    let hub = hub_of(&workers, &Account::new(None));
    let reserve = || hub.pools().next().unwrap().control_reserve();
    let alone = join(&hub, &workers, "w", 1.0);
    let _looked_at = hub.view(&control.roles);
    assert_eq!(reserve(), 0, "neither a run without a control role nor a look keeps one");
    let (a, b) = (join(&hub, &control, "a", 1.0), join(&hub, &control, "b", 1.0));
    assert_eq!(reserve(), 1);
    a.close();
    a.close();
    drop(a);
    assert_eq!(reserve(), 1, "b still runs, and a gave its part back once");
    b.give_up_reserve();
    assert_eq!(reserve(), 0, "a done run starts no control turn");
    let again = join(&hub, &control, "a", 1.0);
    assert_eq!(reserve(), 1);
    drop((again, b, alone));
    assert_eq!(reserve(), 0);
}

#[test]
fn what_an_account_showed_stays_when_a_run_ends() {
    let config = config(4, 1000.0, 1000);
    let hub = hub_of(&config, &Account::new(None));
    let breaker = |run: &ProviderModels| run.routes(ModelRole::Worker).unwrap().main.breaker;
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    assert!(breaker(&a).reach().saw(118_000, 8_000));
    let learned = breaker(&a).reach().limit();
    assert!(learned.is_some());
    assert_eq!(breaker(&b).reach().limit(), learned, "the other project knows it too");
    drop((a, b));
    assert_eq!(breaker(&join(&hub, &config, "a", 1.0)).reach().limit(), learned, "and so does the next run");
}

#[test]
fn a_provider_that_cannot_be_built_stops_only_the_projects_that_name_it() {
    let providers = r#"
        [providers.good]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        [providers.bad]
        base_url = "http://127.0.0.1:9/v1"
        api_key_env = "MODEL_HUB_BAD_KEY"
        model = "m"
        "#;
    // No header can carry it.
    let env = Env::new(HashMap::from([("MODEL_HUB_BAD_KEY".to_owned(), "two\nlines".to_owned())]));
    let hub = ModelHub::in_memory(&Config::parse(providers).unwrap(), &env).unwrap();
    let roles = |text: &str| Config::parse(&format!("{providers}\n{text}")).unwrap().roles;
    let good = roles("[roles]\nworker = { provider = \"good\", model = \"m\" }");
    let run = hub.join(&good, Share::new("fine", 1.0), &Tie::default()).unwrap();
    assert!(run.routes(ModelRole::Worker).is_ok());
    for text in [
        "[roles]\nworker = { provider = \"bad\", model = \"m\" }",
        "[roles.master]\nprovider = \"good\"\nmodel = \"m\"\nrescue = { provider = \"bad\", model = \"m\" }",
        "[roles.audit]\nprovider = \"good\"\nmodel = \"m\"\npool = [{ provider = \"bad\", model = \"m\" }]",
    ] {
        let e = hub.join(&roles(text), Share::new("broken", 1.0), &Tie::default()).unwrap_err();
        assert!(matches!(&e, ModelsError::Provider { provider, .. } if provider == "bad"), "{e}");
    }
    assert!(hub.join(&good, Share::new("later", 1.0), &Tie::default()).is_ok());
    // A role that names a provider the controller does not have is that project's alone as well.
    let mut unknown = good.clone();
    unknown.worker.as_mut().unwrap().provider = "none".into();
    let odd = hub.join(&unknown, Share::new("odd", 1.0), &Tie::default()).unwrap();
    assert!(matches!(odd.routes(ModelRole::Worker), Err(Unavailable::NotConfigured(_))));
    assert!(run.routes(ModelRole::Worker).is_ok());
}

/// Whatever a role says by mistake, nothing leaves for a server the project is not tied to.
#[tokio::test(start_paused = true)]
async fn a_tied_projects_texts_go_nowhere_else() {
    let config = config(4, 2.0, 2);
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&config, &client);
    let tied = |names: &[&str]| {
        let tie = Tie::to(&names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        hub.join(&config.roles, Share::new("tied", 1.0), &tie).unwrap()
    };
    let e = turn(&tied(&["another"]), ModelRole::Worker, Priority::Normal).await.unwrap_err();
    assert!(e.to_string().contains("another only, not to m at acct"), "{e}");
    assert_eq!(client.starts("tied"), 0, "the server saw nothing of it");
    assert_unused(&hub);
    for name in ["acct", "m"] {
        turn(&tied(&[name]), ModelRole::Worker, Priority::Normal).await.unwrap();
    }
    assert_eq!(client.starts("tied"), 2);
}

/// A client whose key the provider refuses.
struct Refused;

#[async_trait]
impl Provider for Refused {
    fn id(&self) -> &str {
        "acct"
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        Err(ProviderError::Status { status: 401, message: "no such key".into(), retry_after: None })
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_key_is_skipped_by_every_project_until_a_run_starts() {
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
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>));
    let good = Account::new(Some(Duration::from_secs(1)));
    let key = |id: &str, client: Arc<dyn Provider>| (("acct".to_owned(), id.to_owned()), client);
    let clients = BTreeMap::from([key("k1", Arc::new(Refused)), key("k2", good)]);
    let hub = ModelHub::with_pool_clients(&config, &clients, &[], budget).unwrap();
    let refused = || hub.key_statuses().iter().map(|k| k.quarantined).collect::<Vec<_>>();
    let a = join(&hub, &config, "a", 1.0);
    turn(&a, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(refused(), [true, false], "seen once, and so for every project");
    let _b = join(&hub, &config, "b", 1.0);
    assert_eq!(refused(), [false, false], "a run that starts tries it again");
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
