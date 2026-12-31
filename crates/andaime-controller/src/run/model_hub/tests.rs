//! Several projects' runs on one [`ModelHub`], on tokio's paused clock with a client that watches
//! what the account sees.

mod ends;
mod keys;
mod money;
mod reasoning;
mod shares;

use super::*;
use crate::config::{Config, Env};
use crate::run::budget::{Booked, Clock, ManualClock};
use crate::run::{Models, Unavailable};
use andaime_agent::{Priority, Ticket};
use andaime_core::{ChatRequest, FinishReason, StreamEvent};
use andaime_provider::{EventStream, SlotGuard, SlotSource, current_share};
use async_trait::async_trait;
use futures::StreamExt;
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
