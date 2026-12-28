//! The paid account's budget against the model routes and the run configuration, end to end
//! through `ProviderModels` (review M2-A: every test but the last failed before its fix), and
//! the dollars it counts proven against a fake DeepSeek over HTTP: a recorded answer books
//! exactly what the prices make of its usage, and every attempt is booked once, never twice,
//! never dropped, never low.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{
    Activity, Bad, Ended, HostCall, HostResult, Journal, JournalError, LadderConfig, PathRules, Priority, Resolution,
    Role, Saved, Session, Spec, Ticket, ToolHost,
};
use andaime_controller::config::{Config, Env, Prices};
use andaime_controller::run::budget::{Budget, Clock, ManualClock, dollars};
use andaime_controller::run::models::ProviderModels;
use andaime_controller::run::{ModelRole, Models, SpendState, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, ToolSpec, Usage, UsageRole};
use andaime_provider::{Arrived, Ceiling, EventStream, OpenAiClient, OpenAiConfig, Provider, ProviderError, booked_to};
use andaime_store::Store;
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// 2026-12-18T12:00:00Z.
const NOON: i64 = 1_797_552_000_000 + 43_200_000;

/// DeepSeek for the control roles at $1 per million uncached input and $2 per million output,
/// a $5 daily cap; driftwood for the workers. Limits are wide so the tests do not wait.
const CONFIG: &str = r#"
    [providers.deepseek]
    base_url = "http://127.0.0.1:9"
    model = "deepseek-flash"
    lane = "control"
    streams = 4
    context_window = 128000
    max_tokens = 8000
    [providers.deepseek.limits]
    max_rps = 1000
    burst = 100
    [providers.deepseek.prices]
    input_cache_hit = 0.1
    input_cache_miss = 1.0
    output = 2.0

    [providers.driftwood]
    base_url = "http://127.0.0.1:9"
    model = "qwen"
    streams = 24
    context_window = 50000
    max_tokens = 8000
    [providers.driftwood.limits]
    max_rps = 1000
    burst = 100

    [budget.deepseek]
    target_dollars_per_day = 2.0
    cap_dollars_per_day = 5.0

    [roles]
    overseer = { provider = "deepseek", model = "deepseek-flash" }
    master = { provider = "deepseek", model = "deepseek-flash" }
    watchdog = { provider = "deepseek", model = "deepseek-flash" }
    worker = { provider = "driftwood", model = "qwen" }
"#;

type Events = Vec<Result<StreamEvent, ProviderError>>;

/// A provider that answers from a script, then repeats its last answer forever.
struct Script {
    id: String,
    answers: Mutex<VecDeque<Events>>,
    last: Mutex<Option<Events>>,
    requests: AtomicUsize,
}

impl Script {
    fn new(id: &str, answers: Vec<Events>) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            answers: Mutex::new(answers.into()),
            last: Mutex::new(None),
            requests: AtomicUsize::new(0),
        })
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// A copy of `events`, for the repeat.
fn copy(events: &Events) -> Events {
    events.clone()
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let next = self.answers.lock().unwrap().pop_front();
        let events = match next {
            Some(events) => {
                *self.last.lock().unwrap() = Some(copy(&events));
                events
            }
            None => copy(self.last.lock().unwrap().as_ref().expect("the script is empty")),
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// An answer that calls `note`, reporting `usage`.
fn note_call(usage: Usage) -> Events {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "note".into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"text": "x"}).to_string() }),
        Ok(StreamEvent::Usage { usage }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

/// The models of `CONFIG` on scripted clients, with a budget on a manual clock.
fn models(config: &Config, clients: &[&Arc<Script>]) -> (Arc<ProviderModels>, Arc<ManualClock>) {
    let clock = ManualClock::new(NOON);
    let budget = Arc::new(Budget::new(config, &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>));
    let clients: BTreeMap<String, Arc<dyn Provider>> =
        clients.iter().map(|c| (c.id.clone(), Arc::clone(*c) as Arc<dyn Provider>)).collect();
    (Arc::new(ProviderModels::with_clients(config, clients, &[], budget).unwrap()), clock)
}

/// A journal that books usage the way the controller's journals do (`StoreJournal::usage`).
struct BookingJournal {
    models: Arc<dyn Models>,
}

#[async_trait]
impl Journal for BookingJournal {
    async fn message(&self, _seq: u64, _message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        Ok(())
    }
    async fn checkpoint(&self, _first_kept: u64, _text: &str) -> Result<(), JournalError> {
        Ok(())
    }
    async fn bad_turns(&self, _bad: &[Bad], _resolution: Resolution) {}
    async fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        self.models.usage(role, provider, model, usage);
    }
    async fn activity(&self, _activity: Activity<'_>) {}
}

struct NoteHost;

#[async_trait]
impl ToolHost for NoteHost {
    async fn call(&self, _call: HostCall<'_>) -> HostResult {
        HostResult::ok("noted")
    }
}

/// A plan-master-like session: `max_turns` turns of `note` calls, never `finish`.
async fn run_master(models: &Arc<ProviderModels>, max_turns: u32) -> Ended {
    run_master_with(models, max_turns, &andaime_agent::Ctl::default()).await
}

/// [`run_master`], stopped or aborted through `ctl`.
async fn run_master_with(models: &Arc<ProviderModels>, max_turns: u32, ctl: &andaime_agent::Ctl) -> Ended {
    let routes = models.routes(ModelRole::Master).unwrap();
    let spec = Spec {
        agent: "master-plan".into(),
        session: 1,
        role: Role::Planner,
        system: "Plan.".into(),
        tools: vec![ToolSpec {
            name: "note".into(),
            description: "Write a note.".into(),
            parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        }],
        parallel: std::collections::HashSet::new(),
        rules: PathRules::default(),
        ladder: LadderConfig::default(),
        compact_at_pct: 60,
        max_turns,
        ticket: Ticket { agent: "master-plan".into(), what: "plan".into(), priority: Priority::Control, unblocks: 0 },
    };
    let models_dyn: Arc<dyn Models> = models.clone();
    let journal = Arc::new(BookingJournal { models: models_dyn });
    let session = Session::new(spec, routes, Arc::new(NoteHost), journal, Saved::new("Plan the project."));
    let (_tx, mut rx) = mpsc::channel(1);
    tokio::time::timeout(Duration::from_secs(60), session.run(&mut rx, ctl)).await.expect("the session hung")
}

fn deepseek_dollars(models: &ProviderModels) -> f64 {
    models.spend().iter().find(|s| s.provider == "deepseek").unwrap().dollars
}

// ---- The cap holds for every request, not only when a session starts ------------------------------

/// A master session that starts under the cap must not keep its DeepSeek route for every later
/// turn (it spent $20 against the $5 cap here before the fix): at the cap its requests are
/// refused and it goes on on the worker model.
#[tokio::test]
async fn a_session_started_under_the_cap_stops_spending_at_the_cap() {
    let config = Config::parse(CONFIG).unwrap();
    // $2 a turn: 1M output tokens at $2 per million.
    let deepseek = Script::new("deepseek", vec![note_call(Usage { output_tokens: 1_000_000, ..Usage::default() })]);
    let driftwood = Script::new("driftwood", vec![note_call(Usage::default())]);
    let (models, _clock) = models(&config, &[&deepseek, &driftwood]);
    assert_eq!(models.spend_state("deepseek"), SpendState::Normal);

    let ended = run_master(&models, 10).await;
    assert_eq!(ended, Ended::OutOfTurns);
    assert_eq!(models.spend_state("deepseek"), SpendState::Capped);
    let spent = deepseek_dollars(&models);
    // $2, $4, $6: the third turn crosses the $5 cap; nothing after it may go to DeepSeek.
    assert!(
        deepseek.requests() <= 3,
        "{} DeepSeek requests and ${spent:.2} spent against a $5.00 cap; driftwood got {}",
        deepseek.requests(),
        driftwood.requests()
    );
}

// ---- Usage the limiter retries itself is priced --------------------------------------------------

/// `LimitedProvider` retries an empty reply itself (twice). Such a reply carries its usage (the
/// whole prompt was read and is billed), which used to stay inside the limiter: the budget never
/// saw it.
#[tokio::test]
async fn usage_of_empty_replies_retried_by_the_limiter_is_counted() {
    let config = Config::parse(CONFIG).unwrap();
    let empty = || -> Events {
        vec![
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 1_000_000, ..Usage::default() } }),
            Err(ProviderError::EmptyReply),
        ]
    };
    let deepseek =
        Script::new("deepseek", vec![empty(), empty(), note_call(Usage { input_tokens: 10, ..Usage::default() })]);
    let (models, _clock) = models(&config, &[&deepseek]);

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    assert_eq!(deepseek.requests(), 3, "two empty replies, retried inside the limiter, then the answer");
    let spent = deepseek_dollars(&models);
    // Two billed prompts of 1M uncached tokens at $1 per million.
    assert!(spent >= 2.0, "DeepSeek billed 2,000,010 prompt tokens (about $2.00); the budget counted ${spent:.6}");
}

// ---- Usage per role -----------------------------------------------------------------------------

/// Every request is stored under the role that sent it as well, the attempts the limiter retried
/// inside a session included, and a day's rows per role add up to its rows per provider and model.
#[tokio::test]
async fn usage_per_role_adds_up_to_usage_per_provider() {
    let config = Config::parse(CONFIG).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let clock = ManualClock::new(NOON);
    let budget = Budget::load(&config, &Env::default(), store.clone(), clock as Arc<dyn Clock>).await.unwrap();
    let empty = vec![
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 1_000, ..Usage::default() } }),
        Err(ProviderError::EmptyReply),
    ];
    let answer = Usage { input_tokens: 1_200, output_tokens: 30, cache_read_tokens: 1_000, ..Usage::default() };
    let deepseek = Script::new("deepseek", vec![empty, note_call(answer)]);
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&deepseek) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    assert_eq!(deepseek.requests(), 2, "an empty reply, retried inside the limiter, then the answer");
    let turn = Usage { input_tokens: 9_000, output_tokens: 700, cache_read_tokens: 8_000, ..Usage::default() };
    models.usage(UsageRole::Worker, "driftwood", "qwen", &turn);
    models.usage(UsageRole::Worker, "driftwood", "qwen", &turn);
    models.usage(UsageRole::Summary, "driftwood", "qwen", &Usage { input_tokens: 4_000, ..Usage::default() });
    budget.flush().await;

    let by_role = store.usage_by_role_on("2026-12-18").await.unwrap();
    let rows: Vec<(&str, &str, u64, u64)> =
        by_role.iter().map(|r| (r.provider.as_str(), r.role.as_str(), r.requests, r.input)).collect();
    assert_eq!(
        rows,
        [("deepseek", "plan", 2, 2_200), ("driftwood", "summary", 1, 4_000), ("driftwood", "worker", 2, 18_000)],
        "the retried attempt counts for the plan master, whose session started it"
    );
    let totals = store.usage_on("2026-12-18").await.unwrap();
    assert_eq!(totals.len(), 2);
    for total in totals {
        let mine = by_role.iter().filter(|r| r.provider == total.provider && r.model == total.model);
        let sum = mine.fold((0, 0, 0, 0), |(n, i, o, c), r| (n + r.requests, i + r.input, o + r.output, c + r.cached));
        assert_eq!(sum, (total.requests, total.input, total.output, total.cached), "{}", total.provider);
    }
}

// ---- The budget is per account, like the money ------------------------------------------------------

/// Two provider entries on one paid account (the config supports `account` precisely so they
/// share one limiter) used to get separate budgets, or none: spend through the unbudgeted one
/// never reached the cap, and the roles on the budgeted one kept running.
#[tokio::test]
async fn spend_on_a_second_provider_of_the_paid_account_counts_against_its_cap() {
    let text = CONFIG
        .replace(
            "[budget.deepseek]",
            r#"[providers.deepseek-fast]
    base_url = "http://127.0.0.1:9"
    model = "deepseek-flash"
    account = "deepseek"
    lane = "control"
    streams = 4
    context_window = 128000
    max_tokens = 8000
    [providers.deepseek-fast.limits]
    max_rps = 1000
    burst = 100
    [providers.deepseek-fast.prices]
    input_cache_hit = 0.1
    input_cache_miss = 1.0
    output = 2.0

    [budget.deepseek]"#,
        )
        .replace(
            r#"watchdog = { provider = "deepseek", model = "deepseek-flash" }"#,
            r#"watchdog = { provider = "deepseek-fast", model = "deepseek-flash" }"#,
        );
    let config = Config::parse(&text).expect("the config is accepted");
    let ds = Script::new("deepseek", vec![note_call(Usage::default())]);
    let fast = Script::new("deepseek-fast", vec![note_call(Usage::default())]);
    let (models, _clock) = models(&config, &[&ds, &fast]);
    // $6 of watchdog votes on the DeepSeek account.
    models.usage(
        UsageRole::Watchdog,
        "deepseek-fast",
        "deepseek-flash",
        &Usage { output_tokens: 3_000_000, ..Usage::default() },
    );
    let watchdog = models.routes(ModelRole::Watchdog);
    let overseer = models.routes(ModelRole::Overseer);
    assert!(
        watchdog.is_err() && overseer.is_err(),
        "$6.00 spent on account `deepseek` (cap $5.00), yet the watchdog route is {:?} and the overseer route is {:?}; \
         budget shows ${:.2}",
        watchdog.map(|r| r.main),
        overseer.map(|r| r.main),
        deepseek_dollars(&models)
    );
}

// ---- No worker route on the paid provider ---------------------------------------------------------

/// Validation kept the rescue model and the worker's main model off a budgeted provider, but not
/// the worker's fallback: every worker over its model limit would then spend DeepSeek dollars, on
/// the control provider's 4 streams.
#[test]
fn a_worker_fallback_on_the_paid_provider_is_refused() {
    let text = CONFIG.replace(
        r#"worker = { provider = "driftwood", model = "qwen" }"#,
        r#"worker = { provider = "driftwood", model = "qwen", fallback = { provider = "deepseek", model = "deepseek-flash" } }"#,
    );
    let parsed = Config::parse(&text);
    if let Ok(config) = &parsed {
        let deepseek = Script::new("deepseek", vec![note_call(Usage::default())]);
        let driftwood = Script::new("driftwood", vec![note_call(Usage::default())]);
        let (models, _clock) = models(config, &[&deepseek, &driftwood]);
        let worker = models.routes(ModelRole::Worker).unwrap();
        panic!(
            "accepted: the worker's fallback route is {:?} (pool {})",
            worker.fallback.as_ref().map(|r| (r.provider.id().to_owned(), r.model.clone())),
            worker.fallback.as_ref().map(|r| r.scheduler.pool().to_owned()).unwrap_or_default()
        );
    }
}

// ---- The day only ever rolls forward ---------------------------------------------------------------

/// The day used to roll to any different day, earlier ones included, with the clock read before
/// the lock: a request booked by a thread that read the clock just before midnight, and locked
/// just after another thread rolled to the new day, rolled the account back and wiped the new
/// day's spend (a backwards clock step did the same).
#[test]
fn a_late_booking_from_yesterday_does_not_wipe_today() {
    let config = Config::parse(CONFIG).unwrap();
    let clock = ManualClock::new(NOON + 12 * 3_600_000 + 1_000); // the next day, 00:00:01Z
    let budget = Budget::new(&config, &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>);
    budget.record(
        UsageRole::Plan,
        "deepseek",
        "deepseek-flash",
        &Usage { output_tokens: 2_000_000, ..Usage::default() },
    ); // $4
    clock.set(NOON + 12 * 3_600_000 - 1); // 23:59:59.999Z the day before: the late booking
    budget.record(UsageRole::Plan, "deepseek", "deepseek-flash", &Usage { output_tokens: 5, ..Usage::default() });
    clock.set(NOON + 12 * 3_600_000 + 2_000);
    let spend = budget.spend();
    let today = spend.iter().find(|s| s.provider == "deepseek").unwrap();
    assert!(today.dollars >= 4.0, "{} counted ${:.6}, but $4.00 was spent that day", today.day, today.dollars);
}

// ---- What holds ------------------------------------------------------------------------------------

/// For contrast: a new session after the cap is refused or moved, as designed.
#[test]
fn after_the_cap_new_sessions_are_moved_or_refused() {
    let config = Config::parse(CONFIG).unwrap();
    let deepseek = Script::new("deepseek", vec![note_call(Usage::default())]);
    let driftwood = Script::new("driftwood", vec![note_call(Usage::default())]);
    let (models, clock) = models(&config, &[&deepseek, &driftwood]);
    models.usage(
        UsageRole::Overseer,
        "deepseek",
        "deepseek-flash",
        &Usage { output_tokens: 2_500_000, ..Usage::default() },
    );
    let over = Unavailable::OverBudget { provider: "deepseek".into() };
    assert_eq!(models.routes(ModelRole::Overseer).unwrap_err(), over);
    assert_eq!(models.routes(ModelRole::Watchdog).unwrap_err(), over);
    assert_eq!(models.routes(ModelRole::Master).unwrap().main.provider.id(), "driftwood");
    clock.advance(Duration::from_secs(12 * 3600));
    assert_eq!(models.routes(ModelRole::Overseer).unwrap().main.provider.id(), "deepseek");
}

// ---- Dollars, proven against a fake DeepSeek ----------------------------------------------------

/// A DeepSeek answer as it streams: a `note` call in pieces, a keep-alive, the finish, and the
/// usage-only chunk `stream_options.include_usage` asks for: 4,000 prompt tokens, 1,000 of them
/// cache hits and 3,000 misses, and 500 output tokens.
const RECORDED: &str = include_str!("fixtures/deepseek_note_call.sse");

/// What [`RECORDED`] reports.
const RECORDED_USAGE: Usage =
    Usage { input_tokens: 4000, output_tokens: 500, reasoning_tokens: 0, cache_read_tokens: 1000 };

/// The fake's answer to one request.
enum Answer {
    /// An error status, with its `Retry-After`.
    Status(u16, &'static str),
    /// A 200 with this content type and body, which then ends.
    Body(&'static str, String),
    /// A 200 whose body sends this, then nothing more without ending.
    Stall(String),
}

fn sse(body: &str) -> Answer {
    Answer::Body("text/event-stream", body.to_owned())
}

/// The start of an answer: its first chunk, and `text`, with no finish reason.
fn partial(text: &str) -> String {
    let chunk = json!({
        "id": "5e1b8f0e-3c2a-4b7d-9f41-2a6c0d8e7b13",
        "object": "chat.completion.chunk",
        "model": "deepseek-chat",
        "choices": [{"index": 0, "delta": {"content": text}, "logprobs": null, "finish_reason": null}],
        "usage": null
    });
    format!("{}\ndata: {chunk}\n\n", RECORDED.lines().next().unwrap())
}

/// A fake DeepSeek: answers `POST /v1/chat/completions` from a script.
struct Fake {
    base_url: String,
    /// Requests received so far.
    seen: watch::Receiver<usize>,
}

impl Fake {
    async fn start(answers: Vec<Answer>) -> Self {
        let script = Arc::new(Mutex::new(VecDeque::from(answers)));
        let (count, seen) = watch::channel(0usize);
        let count = Arc::new(count);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let (script, count) = (Arc::clone(&script), Arc::clone(&count));
                async move {
                    count.send_modify(|n| *n += 1);
                    let answer = script.lock().unwrap().pop_front().expect("the fake's script ran out");
                    let response = axum::response::Response::builder();
                    match answer {
                        Answer::Status(status, retry_after) => response
                            .status(status)
                            .header("retry-after", retry_after)
                            .body(axum::body::Body::from(r#"{"error":{"message":"Rate limit reached"}}"#)),
                        Answer::Body(content_type, body) => {
                            response.header("content-type", content_type).body(axum::body::Body::from(body))
                        }
                        Answer::Stall(first) => {
                            let body = futures::stream::once(async move { Ok::<_, std::io::Error>(first) })
                                .chain(futures::stream::pending());
                            response
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from_stream(body))
                        }
                    }
                    .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base_url: format!("http://{addr}/v1"), seen }
    }

    /// `CONFIG` with DeepSeek at this fake.
    fn config(&self) -> Config {
        Config::parse(&CONFIG.replacen("http://127.0.0.1:9", &self.base_url, 1)).unwrap()
    }

    /// The real client of DeepSeek at this fake, recording every request it sends.
    fn client(&self) -> Arc<Recorder> {
        let client = OpenAiClient::new(OpenAiConfig::new("deepseek", self.base_url.clone())).unwrap();
        Arc::new(Recorder { client, sent: Mutex::new(Vec::new()) })
    }

    async fn wait_for(&mut self, requests: usize) {
        tokio::time::timeout(Duration::from_secs(30), self.seen.wait_for(|n| *n >= requests))
            .await
            .expect("the fake never got the request")
            .unwrap();
    }
}

/// The real client, keeping each request it sends: the ceilings come from them.
struct Recorder {
    client: OpenAiClient,
    sent: Mutex<Vec<ChatRequest>>,
}

impl Recorder {
    fn ceiling(&self, attempt: usize) -> Ceiling {
        Ceiling::of(&self.sent.lock().unwrap()[attempt])
    }

    fn attempts(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

#[async_trait]
impl Provider for Recorder {
    fn id(&self) -> &str {
        self.client.id()
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.sent.lock().unwrap().push(req.clone());
        self.client.stream(req, cancel).await
    }
}

/// The budget of `config` over a fresh store, at noon on 2026-12-18.
async fn loaded(config: &Config) -> (tempfile::TempDir, Store, Arc<Budget>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let clock = ManualClock::new(NOON) as Arc<dyn Clock>;
    let budget = Budget::load(config, &Env::default(), store.clone(), clock).await.unwrap();
    (dir, store, budget)
}

fn prices(config: &Config) -> Prices {
    config.providers["deepseek"].prices.unwrap()
}

/// Today's (provider, role, requests, input, cached, output) rows, as stored.
async fn rows(store: &Store) -> Vec<(String, String, u64, u64, u64, u64)> {
    let by_role = store.usage_by_role_on("2026-12-18").await.unwrap();
    let totals = store.usage_on("2026-12-18").await.unwrap();
    for t in &totals {
        let mine = by_role.iter().filter(|r| r.provider == t.provider && r.model == t.model);
        let sum = mine.fold((0, 0, 0, 0), |(n, i, o, c), r| (n + r.requests, i + r.input, o + r.output, c + r.cached));
        assert_eq!(sum, (t.requests, t.input, t.output, t.cached), "the rows per role add up to {}", t.provider);
    }
    by_role.into_iter().map(|r| (r.provider, r.role, r.requests, r.input, r.cached, r.output)).collect()
}

/// One recorded DeepSeek answer books exactly the dollars its usage costs at the configured
/// prices, through the real path: the client's wire parsing, the session's booking, the budget's
/// `spent`, and the store's `usage_daily` and `usage_by_role`, which a restart reads back.
#[tokio::test]
async fn a_recorded_deepseek_answer_books_exactly_what_its_usage_costs() {
    let fake = Fake::start(vec![sse(RECORDED)]).await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    // The real construction: the OpenAI client from the config, behind its limiter and budget.
    let models = Arc::new(ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap());

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    budget.flush().await;
    // $0.10, $1.00 and $2.00 per million: 1,000 hits, 3,000 misses and 500 out.
    let expected: f64 = (1000.0 * 0.1 + 3000.0 * 1.0 + 500.0 * 2.0) / 1_000_000.0;
    assert!((expected - 0.0041).abs() < 1e-15);
    assert_eq!(dollars(&prices(&config), &RECORDED_USAGE), expected);
    assert_eq!(deepseek_dollars(&models), expected, "booked once, at its reported usage");
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 1, 4000, 1000, 500)]);
    // A restart prices the stored day the same.
    let again = Budget::load(&config, &Env::default(), store, ManualClock::new(NOON) as Arc<dyn Clock>).await.unwrap();
    assert_eq!(again.spend()[0].dollars, expected);
}

/// Every attempt of one turn, booked once each: a 429 (refused, not billed), a stream that ended
/// before any output (the limiter books its ceiling and retries), one that broke after output
/// (the session books its ceiling: the server may have written up to `max_tokens`), and the
/// answer (booked as reported).
#[tokio::test]
async fn every_attempt_of_a_turn_is_booked_once_and_never_low() {
    let fake = Fake::start(vec![
        Answer::Status(429, "0"),
        sse(": keep-alive\n\n"),
        sse(&partial("Let me plan")),
        sse(RECORDED),
    ])
    .await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    let client = fake.client();
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&client) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    budget.flush().await;
    assert_eq!(client.attempts(), 4);
    let cut_early = client.ceiling(1).most();
    let cut_late = client.ceiling(2).unreported(Arrived { bytes: 11, calls: 0, finished: false });
    assert_eq!(cut_late, client.ceiling(2).most(), "cut short: the whole answer it may have written");
    assert_eq!((cut_early.output_tokens, cut_early.cache_read_tokens), (8000, 0), "max_tokens, all uncached");
    let p = prices(&config);
    let expected = dollars(&p, &cut_early) + dollars(&p, &cut_late) + dollars(&p, &RECORDED_USAGE);
    assert!((deepseek_dollars(&models) - expected).abs() < 1e-12, "{} != {expected}", deepseek_dollars(&models));
    let input = cut_early.input_tokens + cut_late.input_tokens + 4000;
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 3, input, 1000, 8000 + 8000 + 500)]);
}

/// A session aborted while its answer streams books it once, at the most it can cost.
#[tokio::test]
async fn an_answer_aborted_mid_stream_is_booked_once_at_its_ceiling() {
    let mut fake = Fake::start(vec![Answer::Stall(partial("Let me plan"))]).await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    let client = fake.client();
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&client) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());

    let ctl = andaime_agent::Ctl::default();
    let abort = ctl.abort.clone();
    let session = tokio::spawn({
        let models = Arc::clone(&models);
        async move { run_master_with(&models, 5, &ctl).await }
    });
    fake.wait_for(1).await;
    abort.cancel();
    assert_eq!(session.await.unwrap(), Ended::Stopped);
    budget.flush().await;
    let most = client.ceiling(0).most();
    assert_eq!(deepseek_dollars(&models), dollars(&prices(&config), &most));
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 1, most.input_tokens, 0, 8000)]);
}

/// The client always streams. A server that answers with one JSON completion instead (a proxy
/// that drops `stream`) gives the client no events: each attempt is booked at its ceiling, none
/// is dropped.
#[tokio::test]
async fn an_answer_that_does_not_stream_is_booked_at_its_ceiling_each_attempt() {
    let json = r#"{"id":"x","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11}}"#;
    let answers = (0..4).map(|_| Answer::Body("application/json", json.to_owned())).collect();
    let fake = Fake::start(answers).await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    let client = fake.client();
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&client) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());
    let route = models.routes(ModelRole::Master).unwrap().main;
    let req = ChatRequest {
        model: "deepseek-flash".into(),
        system: "Plan.".into(),
        messages: vec![ChatMessage::user_text("Plan the project.")],
        tools: Vec::new(),
        max_tokens: Some(1000),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    };
    let ended = booked_to(UsageRole::Plan, route.provider.stream(req, CancellationToken::new())).await;
    assert!(ended.is_err(), "no stream: every attempt failed");
    budget.flush().await;
    assert_eq!(client.attempts(), 4, "MAX_ATTEMPTS");
    let most = client.ceiling(0).most();
    assert!((deepseek_dollars(&models) - 4.0 * dollars(&prices(&config), &most)).abs() < 1e-12);
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 4, 4 * most.input_tokens, 0, 4 * 1000)]);
}
