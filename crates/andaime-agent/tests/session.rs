//! The session loop end to end, against a scripted provider: every kind of bad turn, resuming
//! after a restart, the path rules, compaction and the inbox.

// Helpers outside `#[test]` functions may fail loudly too.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value
)]

use andaime_agent::{
    Activity, Bad, BadKind, Breaker, BreakerConfig, BreakerOutcome, Ctl, Ended, Gate, HostCall, HostResult, Journal,
    JournalError, LadderConfig, ModelRoute, PathRules, Priority, Resolution, Role, Routes, Saved, Scheduler, Session,
    Spec, Stream, Streaming, Ticket, ToolHost,
};
use andaime_core::{
    ChatMessage, ChatRequest, ContentPart, FinishReason, Picture, StreamEvent, ToolCall, ToolChoice, ToolSpec, Usage,
    UsageRole,
};
use andaime_provider::{
    Arrived, Ceiling, EventStream, Lane, LimitedProvider, Limiter, Limits, Provider, ProviderError, ProviderLoad,
    UsageSink, estimate_prompt_tokens,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ---- a scripted provider ------------------------------------------------------------------------

enum Answer {
    /// Fails before the stream starts.
    Refuse(ProviderError),
    /// Streams these events.
    Stream(Vec<Result<StreamEvent, ProviderError>>),
    /// Starts a stream that never sends anything.
    Hang,
    /// Streams these events, then nothing more, without ending.
    Partial(Vec<Result<StreamEvent, ProviderError>>),
    /// Never answers: the request stays out on the wire.
    Stall,
}

struct Script {
    id: String,
    answers: Mutex<VecDeque<Answer>>,
    seen: Mutex<Vec<ChatRequest>>,
}

impl Script {
    fn new(id: &str, answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self { id: id.into(), answers: Mutex::new(answers.into()), seen: Mutex::new(Vec::new()) })
    }

    fn seen(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.seen.lock().unwrap().push(req);
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(Answer::Refuse(e)) => Err(e),
            Some(Answer::Stream(events)) => Ok(Box::pin(futures::stream::iter(events))),
            Some(Answer::Hang) => Ok(Box::pin(futures::stream::pending())),
            Some(Answer::Partial(events)) => {
                Ok(Box::pin(futures::StreamExt::chain(futures::stream::iter(events), futures::stream::pending())))
            }
            Some(Answer::Stall) => futures::future::pending().await,
            None => panic!("the script of {} ran out", self.id),
        }
    }
}

fn call(id: &str, name: &str, args: Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

fn calls(list: &[(&str, &str, Value)]) -> Answer {
    let mut events = Vec::new();
    for (i, (id, name, args)) in list.iter().enumerate() {
        let index = u32::try_from(i).unwrap();
        events.push(Ok(StreamEvent::ToolCallStart { index, id: (*id).into(), name: (*name).into() }));
        events.push(Ok(StreamEvent::ToolCallArgsDelta { index, delta: args.to_string() }));
    }
    events.push(Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }));
    Answer::Stream(events)
}

fn one(id: &str, name: &str, args: Value) -> Answer {
    Answer::Stream(call(id, name, args))
}

fn finish(id: &str) -> Answer {
    one(id, "finish", json!({"summary": "done"}))
}

fn lazy() -> Answer {
    Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "I'm ready. Shall I start?".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ])
}

fn dropped_mid_call() -> Answer {
    Answer::Stream(vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: "half".into(), name: "write".into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"path":"a.py","content":"pri"#.into() }),
        Err(ProviderError::Transport("connection reset".into())),
    ])
}

// ---- a tool host and a journal that remember everything -----------------------------------------

#[derive(Default)]
struct Host {
    calls: Mutex<Vec<(String, String, Value)>>,
    /// While set, calls wait for this token before answering.
    hold: Mutex<Option<CancellationToken>>,
    running: Mutex<u32>,
    max_running: Mutex<u32>,
}

impl Host {
    fn names(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|(_, n, _)| n.clone()).collect()
    }

    fn ids(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|(id, _, _)| id.clone()).collect()
    }
}

#[async_trait]
impl ToolHost for Host {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        self.calls.lock().unwrap().push((call.exec_id.clone(), call.name.to_owned(), call.args.clone()));
        {
            let mut r = self.running.lock().unwrap();
            *r += 1;
            let mut m = self.max_running.lock().unwrap();
            *m = (*m).max(*r);
        }
        let hold = self.hold.lock().unwrap().clone();
        if let Some(h) = hold {
            tokio::select! {
                () = h.cancelled() => {}
                () = call.cancel.cancelled() => {}
            }
        }
        *self.running.lock().unwrap() -= 1;
        if call.name == "finish" {
            return HostResult { end: true, ..HostResult::ok("Finished.") };
        }
        if call.name == "look" {
            let page = call.args["page"].as_str().unwrap_or("/");
            let images = [375, 1440].map(|w| Picture {
                file: Some(format!("{w}.jpg")),
                ..Picture::new(format!("{page} at {w} px"), "image/jpeg", "")
            });
            return HostResult { images: images.to_vec(), ..HostResult::ok(format!("looked at {page}")) };
        }
        HostResult::ok(format!("ran {}", call.name))
    }
}

#[derive(Default)]
struct Book {
    messages: Mutex<Vec<(u64, ChatMessage)>>,
    checkpoints: Mutex<Vec<(u64, String)>>,
    bad: Mutex<Vec<(Vec<andaime_agent::BadKind>, Resolution)>>,
    usage: Mutex<Vec<(String, String, Usage)>>,
    /// The role of each entry of `usage`.
    roles: Mutex<Vec<UsageRole>>,
    /// What streamed in, and when an answer was stored: `start`, `text`, `call read`, `dropped`, `stored`.
    streamed: Mutex<Vec<String>>,
}

impl Book {
    fn saved(&self) -> Saved {
        let cp = self.checkpoints.lock().unwrap().last().cloned();
        let first = cp.as_ref().map_or(0, |(s, _)| *s);
        let messages = self.messages.lock().unwrap().iter().filter(|(s, _)| *s == 0 || *s >= first).cloned().collect();
        Saved { messages, checkpoint: cp, compactions: u32::try_from(self.checkpoints.lock().unwrap().len()).unwrap() }
    }

    fn tool_results(&self) -> Vec<String> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, m)| match m {
                ChatMessage::Tool { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }
}

#[async_trait]
impl Journal for Book {
    async fn message(&self, seq: u64, message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        let mut m = self.messages.lock().unwrap();
        if m.is_empty() {
            m.push((0, ChatMessage::user_text("packet")));
        }
        m.push((seq, message.clone()));
        if matches!(message, ChatMessage::Assistant { .. }) {
            self.streamed.lock().unwrap().push("stored".into());
        }
        Ok(())
    }

    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError> {
        self.checkpoints.lock().unwrap().push((first_kept, text.to_owned()));
        Ok(())
    }

    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution) {
        self.bad.lock().unwrap().push((bad.iter().map(|b| b.kind).collect(), resolution));
    }

    async fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        self.usage.lock().unwrap().push((provider.into(), model.into(), *usage));
        self.roles.lock().unwrap().push(role);
    }

    async fn activity(&self, _activity: Activity<'_>) {}

    fn streaming(&self, streaming: Streaming<'_>) {
        let line = match streaming {
            Streaming::Started => "start".to_owned(),
            Streaming::Dropped => "dropped".to_owned(),
            Streaming::Event(StreamEvent::TextDelta { .. }) => "text".to_owned(),
            Streaming::Event(StreamEvent::ReasoningDelta { .. }) => "reasoning".to_owned(),
            Streaming::Event(StreamEvent::ToolCallStart { name, .. }) => format!("call {name}"),
            Streaming::Event(StreamEvent::ToolCallArgsDelta { .. }) => "args".to_owned(),
            Streaming::Event(StreamEvent::Usage { .. } | StreamEvent::Finish { .. }) => return,
        };
        self.streamed.lock().unwrap().push(line);
    }
}

// ---- the setup ----------------------------------------------------------------------------------

const WS: &str = "/work/linkshort/builder-01";

fn tool(name: &str) -> ToolSpec {
    ToolSpec { name: name.into(), description: name.into(), parameters: json!({"type": "object"}) }
}

fn route(p: &Arc<Script>, model: &str, window: u32) -> ModelRoute {
    ModelRoute {
        provider: Arc::clone(p) as Arc<dyn Provider>,
        model: model.into(),
        scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
        breaker: Arc::new(Breaker::new(p.id().to_owned(), BreakerConfig::default())),
        accepts_images: true,
        context_window: window,
        max_tokens: 1000,
    }
}

fn route_on(provider: Arc<dyn Provider>, model: &str, window: u32, streams: u32) -> ModelRoute {
    let id = provider.id().to_owned();
    ModelRoute {
        provider,
        model: model.into(),
        scheduler: Scheduler::new("pool", streams.max(1), Duration::from_secs(60)),
        breaker: Arc::new(Breaker::new(id, BreakerConfig::default())),
        accepts_images: true,
        context_window: window,
        max_tokens: 1000,
    }
}

/// A provider wrapper whose reported load can be set by the test.
struct LoadProv {
    inner: Arc<Script>,
    in_use: AtomicU32,
    paused_ms: AtomicU64,
    capacity: AtomicU32,
    /// The measured pace, in ms; zero for none.
    pace_ms: AtomicU64,
}

impl LoadProv {
    fn new(inner: Arc<Script>, capacity: u32) -> Arc<Self> {
        Arc::new(Self {
            inner,
            in_use: AtomicU32::new(0),
            paused_ms: AtomicU64::new(0),
            capacity: AtomicU32::new(capacity),
            pace_ms: AtomicU64::new(0),
        })
    }
}

#[async_trait]
impl Provider for LoadProv {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        ProviderLoad {
            in_use: self.in_use.load(Ordering::Relaxed),
            queued: 0,
            paused_ms: self.paused_ms.load(Ordering::Relaxed),
            start_wait_ms: self.paused_ms.load(Ordering::Relaxed),
            requests: 0,
            capacity: self.capacity.load(Ordering::Relaxed),
        }
    }

    fn pace(&self, _model: &str) -> Option<Duration> {
        let ms = self.pace_ms.load(Ordering::Relaxed);
        (ms > 0).then(|| Duration::from_millis(ms))
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.inner.stream(req, cancel).await
    }
}

fn spec(lease: &[&str]) -> Spec {
    Spec {
        agent: "builder-01".into(),
        session: 3,
        role: Role::Builder,
        system: "system".into(),
        tools: ["read", "list", "write", "shell", "finish"].map(tool).to_vec(),
        parallel: ["read", "list"].map(String::from).into_iter().collect(),
        rules: PathRules::new(Some(WS.into()), &lease.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap(),
        ladder: LadderConfig::default(),
        compact_at_pct: 60,
        max_turns: 50,
        ticket: Ticket { agent: "builder-01".into(), what: "T-001".into(), priority: Priority::Normal, unblocks: 0 },
    }
}

struct Run {
    host: Arc<Host>,
    book: Arc<Book>,
    ended: Ended,
}

async fn run_with(routes: Routes, spec: Spec, saved: Saved, book: Arc<Book>, host: Arc<Host>) -> Run {
    let session = Session::new(
        spec,
        routes,
        Arc::clone(&host) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        saved,
    );
    let (_tx, mut rx) = mpsc::channel(4);
    let ended = session.run(&mut rx, &Ctl::default()).await;
    Run { host, book, ended }
}

async fn run(main: &Arc<Script>) -> Run {
    let routes = Routes { main: route(main, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    run_with(routes, spec(&[]), Saved::new("Make the tests pass."), Arc::default(), Arc::default()).await
}

fn assistant_texts(book: &Book) -> Vec<String> {
    book.messages
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(_, m)| match m {
            ChatMessage::Assistant { text: Some(t), .. } => Some(t.clone()),
            _ => None,
        })
        .collect()
}

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_task_runs_to_finish_and_every_message_is_stored_in_order() {
    let p = Script::new("driftwood", vec![one("c1", "read", json!({"path": "README.md"})), finish("c2")]);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["read", "finish"]);
    assert_eq!(r.host.ids(), ["builder-01.3.1.0", "builder-01.3.3.0"], "exec ids are agent.session.seq.n");
    let seqs: Vec<u64> = r.book.messages.lock().unwrap().iter().map(|(s, _)| *s).skip(1).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    assert_eq!(r.book.usage.lock().unwrap().len(), 2, "usage of every request is recorded");
}

#[tokio::test(start_paused = true)]
async fn a_lazy_turn_is_redone_with_a_tool_call_required_and_never_kept() {
    let p = Script::new("driftwood", vec![lazy(), lazy(), finish("c1")]);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    let seen = p.seen();
    assert_eq!(seen[0].tool_choice, ToolChoice::Auto);
    assert_eq!(seen[1].tool_choice, ToolChoice::Required);
    assert_eq!(seen[1].messages.len(), seen[0].messages.len(), "the first retry adds no reminder");
    assert_eq!(seen[2].tool_choice, ToolChoice::Required);
    let ChatMessage::User { content } = seen[2].messages.last().unwrap() else { panic!() };
    let ContentPart::Text { text } = &content[0] else { panic!() };
    assert!(text.starts_with("[andaime] Continue"), "the second retry adds the reminder");
    assert!(assistant_texts(&r.book).iter().all(|t| !t.contains("Shall I start")), "the lazy text is not kept");
    let bad = r.book.bad.lock().unwrap();
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].0, [andaime_agent::BadKind::Lazy, andaime_agent::BadKind::Lazy]);
    assert_eq!(bad[0].1, Resolution::Retry);
}

#[tokio::test(start_paused = true)]
async fn the_answer_streams_to_the_journal_and_a_thrown_away_one_is_dropped() {
    let refused = ProviderError::Status { status: 502, message: "Bad gateway".into(), retry_after: None };
    let p = Script::new("driftwood", vec![lazy(), Answer::Refuse(refused), finish("c1")]);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(
        *r.book.streamed.lock().unwrap(),
        ["start", "text", "dropped", "start", "dropped", "start", "call finish", "args", "stored"],
        "each attempt starts afresh; a bad one is dropped, a good one ends stored"
    );
}

#[tokio::test(start_paused = true)]
async fn a_half_received_tool_call_never_runs() {
    let p = Script::new(
        "driftwood",
        vec![dropped_mid_call(), one("c1", "write", json!({"path": "a.py", "content": "print(1)"})), finish("c2")],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["write", "finish"], "only the complete write ran");
    assert_eq!(r.host.calls.lock().unwrap()[0].2["content"], "print(1)");
}

#[tokio::test(start_paused = true)]
async fn errors_and_empty_replies_are_retried_until_one_works() {
    let p = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::Status { status: 502, message: "Bad gateway".into(), retry_after: None }),
            Answer::Stream(vec![Err(ProviderError::EmptyReply)]),
            Answer::Stream(vec![Ok(StreamEvent::Finish { reason: FinishReason::ContentFilter })]),
            finish("c1"),
        ],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.book.bad.lock().unwrap()[0].0.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_model_over_its_limit_hands_the_turn_to_the_fallback_model() {
    let main = Script::new(
        "driftwood",
        vec![Answer::Refuse(ProviderError::ModelLimited {
            status: Some(429),
            message: "provider_usage_limit_exceeded".into(),
            retry_after: Duration::from_secs(20),
        })],
    );
    let fallback = Script::new("driftwood", vec![finish("c1")]);
    let routes = Routes {
        main: route(&main, "qwen-3.8", 50_000),
        fallback: Some(route(&fallback, "qwen-4", 50_000)),
        rescue: None,
        pool: Vec::new(),
    };
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(fallback.seen()[0].model, "qwen-4");
    assert!(started.elapsed() < Duration::from_secs(1), "no 20 s wait when a fallback exists");
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Fallback);
}

/// A model limit that names a 5 s wait is waited out on the main model first; the fallback, which
/// may be many times slower, gets the turn only when the main model is limited again, and then
/// every session keeps off the main model for the usual wait.
#[tokio::test(start_paused = true)]
async fn a_short_model_limit_is_waited_out_before_the_fallback_gets_the_turn() {
    let limited = || {
        Answer::Refuse(ProviderError::ModelLimited {
            status: Some(429),
            message: "provider_usage_limit_exceeded".into(),
            retry_after: Duration::from_secs(5),
        })
    };
    let routes = |main: &Arc<Script>, fallback: &Arc<Script>| Routes {
        main: route(main, "qwen-3.8", 50_000),
        fallback: Some(route(fallback, "qwen-4", 50_000)),
        rescue: None,
        pool: Vec::new(),
    };
    let within = |elapsed: Duration| elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(6);

    let (main, fallback) = (Script::new("main", vec![limited(), finish("c1")]), Script::new("spare", Vec::new()));
    let started = tokio::time::Instant::now();
    let r = run_with(routes(&main, &fallback), spec(&[]), Saved::new("t"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((main.seen().len(), fallback.seen().len()), (2, 0), "the main model answers after its short wait");
    assert!(within(started.elapsed()), "{:?}", started.elapsed());

    let (main, fallback) = (Script::new("main", vec![limited(), limited()]), Script::new("spare", vec![finish("c1")]));
    let routes = routes(&main, &fallback);
    let breaker = Arc::clone(&routes.main.breaker);
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("t"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((main.seen().len(), fallback.seen().len()), (2, 1), "limited again: the fallback");
    assert!(within(started.elapsed()), "{:?}", started.elapsed());
    let held = breaker.cooldown_remaining().unwrap();
    assert!(held > Duration::from_secs(19), "5 s was not enough: the others keep off for longer, {held:?}");
}

/// A server that falls silent, or asks to try again inside its stream, is not refusing the
/// request: the next route gets it, the conversation is not compacted, and nothing of the broken
/// answer is stored.
#[tokio::test(start_paused = true)]
async fn a_timeout_or_an_error_without_a_status_goes_to_the_next_route() {
    let retry = || ProviderError::Api { status: None, message: "Upstream error, please retry".into() };
    let silent = || ProviderError::IdleTimeout(Duration::from_secs(120));
    let half = |error| {
        let text = StreamEvent::TextDelta { text: "Half an answer".into() };
        Answer::Stream(vec![Ok(text), Err(error)])
    };
    for (n, broken) in
        [Answer::Refuse(silent()), Answer::Refuse(retry()), half(silent()), half(retry())].into_iter().enumerate()
    {
        let bad = Script::new(&format!("bad-{n}"), vec![broken]);
        let good = Script::new(&format!("good-{n}"), vec![finish("c1")]);
        let routes = Routes {
            main: route(&bad, "qwen", 50_000),
            fallback: None,
            rescue: None,
            pool: vec![route(&good, "qwen", 50_000)],
        };
        let breaker = Arc::clone(&routes.main.breaker);
        // Long enough that a compaction would have something to drop.
        let mut saved = Saved::new("task");
        for i in 0..6u64 {
            saved.messages.push((
                i + 1,
                ChatMessage::Assistant { reasoning: None, text: Some("x".repeat(9000)), tool_calls: Vec::new() },
            ));
        }
        let r = run_with(routes, spec(&[]), saved, Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished, "case {n}: {:?}", r.ended);
        assert_eq!((bad.seen().len(), good.seen().len()), (1, 1), "case {n}: one try each");
        assert_eq!(good.seen()[0].messages, bad.seen()[0].messages, "case {n}: the same conversation");
        assert!(r.book.checkpoints.lock().unwrap().is_empty(), "case {n}: no compaction");
        let bad_turns = r.book.bad.lock().unwrap().len();
        assert_eq!(bad_turns, usize::from(n >= 2), "case {n}: before any output it is not even a bad turn");
        assert!(assistant_texts(&r.book).is_empty(), "case {n}: the broken answer is not kept");
        assert_eq!(breaker.snapshot().bad, 1, "case {n}: the provider's fault, for its breaker");
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_is_told_when_its_turns_run_low() {
    let notes = |max_turns: u32, tools: &[&str]| {
        let mut s = spec(&[]);
        s.max_turns = max_turns;
        s.tools = tools.iter().map(|t| tool(t)).collect();
        async move {
            let turns = (0..max_turns).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")})));
            let p = Script::new("driftwood", turns.collect());
            let routes = Routes { main: route(&p, "qwen", 500_000), fallback: None, rescue: None, pool: Vec::new() };
            let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
            assert_eq!(r.ended, Ended::OutOfTurns);
            let note = |m: &ChatMessage| match m {
                ChatMessage::User { content } => match &content[0] {
                    ContentPart::Text { text } if text.contains("turns are left") => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            };
            let seen = p.seen();
            // Every request starts with the one before it, so the prompt cache stays good.
            for pair in seen.windows(2) {
                assert_eq!(pair[1].messages[..pair[0].messages.len()], pair[0].messages[..]);
            }
            // The requests that end with a note, and all the notes of the conversation.
            let told: Vec<(usize, String)> = seen
                .iter()
                .enumerate()
                .filter_map(|(turn, req)| req.messages.last().and_then(note).map(|text| (turn, text)))
                .collect();
            let kept = seen.last().unwrap().messages.iter().filter_map(note).count();
            assert_eq!(told.len(), kept, "each note is said once, as the newest message");
            told
        }
    };
    let told = notes(30, &["read", "finish"]).await;
    let turns: Vec<usize> = told.iter().map(|(turn, _)| *turn).collect();
    assert_eq!(turns, [20, 27], "with ten turns left, and with three");
    assert!(told[0].1.starts_with("[andaime] 10 turns are left") && told[0].1.contains("`finish`"), "{told:?}");
    assert!(told[1].1.starts_with("[andaime] 3 turns are left"), "{told:?}");
    let told = notes(12, &["read", "verdict"]).await;
    assert_eq!(told.len(), 1, "a short session is not told after its second turn: {told:?}");
    assert!(told[0].0 == 9 && told[0].1.contains("`verdict`"), "{told:?}");
    assert!(notes(4, &["read"]).await.is_empty());
}

/// A reply costs its waiting time however small it is, so replies with one small call each are pointed
/// out, seldom enough not to fill the conversation.
#[tokio::test(start_paused = true)]
async fn an_agent_that_sends_one_call_at_a_time_is_told() {
    let told = |turns: Vec<Answer>| async move {
        let p = Script::new("driftwood", turns);
        let routes = Routes { main: route(&p, "qwen", 500_000), fallback: None, rescue: None, pool: Vec::new() };
        let mut s = spec(&[]);
        s.tools.push(tool("todo"));
        let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished);
        let note = |m: &ChatMessage| match m {
            ChatMessage::User { content } => match &content[0] {
                ContentPart::Text { text } if text.starts_with("[andaime]") => Some(text.clone()),
                _ => None,
            },
            _ => None,
        };
        // The requests that end with a note.
        let seen = p.seen();
        let ends = seen.iter().enumerate();
        ends.filter_map(|(n, r)| r.messages.last().and_then(note).map(|text| (n, text))).collect::<Vec<_>>()
    };
    let read = |n: usize| one(&format!("c{n}"), "read", json!({"path": format!("f{n}")}));
    let two = |n: usize| {
        let (a, b) = (format!("a{n}"), format!("b{n}"));
        calls(&[(&a, "read", json!({"path": "a"})), (&b, "read", json!({"path": "b"}))])
    };
    let last = || finish("end");

    let notes = told((0..13).map(read).chain([last()]).collect()).await;
    assert_eq!(notes.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [4, 12], "after four, and after eight more");
    assert!(notes[0].1.contains("Your last 4 replies held one call each"), "{notes:?}");
    // Several calls in between, or one that ends the task, are what is wanted.
    assert!(told(vec![read(0), read(1), read(2), two(3), read(4), read(5), read(6), last()]).await.is_empty());
    // A checklist by itself is told at once.
    let list = one("t", "todo", json!({"items": []}));
    let notes = told(vec![read(0), list, read(1), last()]).await;
    assert!(notes.len() == 1 && notes[0].0 == 2 && notes[0].1.contains("`todo` went alone"), "{notes:?}");
}

/// The same model, three times slower on one provider: that one gets work only when the fast one
/// has no stream left.
#[tokio::test(start_paused = true)]
async fn a_slow_route_only_takes_what_the_fast_one_cannot() {
    for (fast_in_use, expected) in [(3, (0, 1)), (4, (1, 0))] {
        let (slow, fast) = (Script::new("slow", vec![finish("s")]), Script::new("fast", vec![finish("f")]));
        let (slow_load, fast_load) = (LoadProv::new(Arc::clone(&slow), 4), LoadProv::new(Arc::clone(&fast), 4));
        slow_load.pace_ms.store(17_900, Ordering::Relaxed);
        fast_load.pace_ms.store(5900, Ordering::Relaxed);
        fast_load.in_use.store(fast_in_use, Ordering::Relaxed);
        let routes = Routes {
            main: route_on(slow_load, "qwen", 50_000, 4),
            fallback: None,
            rescue: None,
            pool: vec![route_on(fast_load, "qwen", 50_000, 4)],
        };
        let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished);
        assert_eq!((slow.seen().len(), fast.seen().len()), expected, "{fast_in_use} of 4 streams in use");
    }
}

#[tokio::test(start_paused = true)]
async fn when_every_retry_fails_the_rescue_model_gets_one_turn() {
    let drops = (0..7).map(|_| dropped_mid_call()).collect();
    let main = Script::new("driftwood", drops);
    // The compaction finds nothing to drop on a fresh session, so it costs no request.
    let rescue = Script::new("driftwood", vec![finish("c1")]);
    let routes = Routes {
        main: route(&main, "qwen", 50_000),
        fallback: None,
        rescue: Some(route(&rescue, "glm", 50_000)),
        pool: Vec::new(),
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(main.seen().len(), 7, "the first try, five retries, then one after the compaction");
    assert_eq!(rescue.seen()[0].tool_choice, ToolChoice::Required);
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Rescue);
}

#[tokio::test(start_paused = true)]
async fn when_nothing_works_the_agent_is_parked_with_its_work_kept() {
    let mut answers = vec![one("c1", "read", json!({"path": "a.py"}))];
    answers.extend((0..7).map(|_| lazy()));
    let p = Script::new("driftwood", answers);
    let r = run(&p).await;
    let Ended::Parked { reason } = &r.ended else { panic!("{:?}", r.ended) };
    assert!(reason.contains("asked instead of acting"), "{reason}");
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Parked);
    assert_eq!(r.book.tool_results(), ["ran read"], "the good turn before is kept");
}

#[tokio::test(start_paused = true)]
async fn invented_paths_and_bad_calls_are_answered_without_running() {
    let p = Script::new(
        "driftwood",
        vec![
            calls(&[
                ("c1", "write", json!({"path": "/home/user/linkshort/a.py", "content": "x"})),
                ("c2", "teleport", json!({})),
                ("c3", "write", json!({"path": "src/other.py", "content": "x"})),
            ]),
            Answer::Stream(vec![
                Ok(StreamEvent::ToolCallStart { index: 0, id: "c4".into(), name: "read".into() }),
                Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: "{not json".into() }),
                Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
            ]),
            finish("c5"),
        ],
    );
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&["src/links/**"]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["finish"], "nothing else reached a worker");
    let results = r.book.tool_results();
    assert!(results[0].contains(WS), "the workspace is named: {}", results[0]);
    assert!(results[1].contains("no tool `teleport`"));
    assert!(results[2].contains("file lease"));
    assert!(results[3].contains("not valid JSON"));
    // The invalid arguments are echoed as `{}`, so the history stays valid JSON.
    let seen = p.seen();
    let ChatMessage::Assistant { tool_calls, .. } = &seen[2].messages[seen[2].messages.len() - 2] else { panic!() };
    assert_eq!(tool_calls[0].arguments, "{}");
}

#[tokio::test(start_paused = true)]
async fn read_only_calls_of_one_answer_run_at_once() {
    let p = Script::new(
        "driftwood",
        vec![
            calls(&[
                ("c1", "read", json!({"path": "a"})),
                ("c2", "list", json!({})),
                ("c3", "write", json!({"path": "b", "content": ""})),
            ]),
            finish("c4"),
        ],
    );
    let host = Arc::new(Host::default());
    let gate = CancellationToken::new();
    *host.hold.lock().unwrap() = Some(gate.clone());
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let task = tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::clone(&host)));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(*host.max_running.lock().unwrap(), 2, "read and list together; write waits");
    gate.cancel();
    let r = task.await.unwrap();
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["read", "list", "write", "finish"]);
}

#[tokio::test(start_paused = true)]
async fn after_a_restart_unanswered_calls_run_again_with_the_same_ids() {
    // A previous life stored an answer with two calls and the result of the first.
    let saved = Saved {
        messages: vec![
            (0, ChatMessage::user_text("task")),
            (
                1,
                ChatMessage::Assistant {
                    reasoning: None,
                    text: None,
                    tool_calls: vec![
                        andaime_core::ToolCall {
                            id: "c1".into(),
                            name: "read".into(),
                            arguments: r#"{"path":"a"}"#.into(),
                        },
                        andaime_core::ToolCall {
                            id: "c2".into(),
                            name: "shell".into(),
                            arguments: r#"{"command":"make"}"#.into(),
                        },
                    ],
                },
            ),
            (2, ChatMessage::tool_text("c1", "a's text")),
        ],
        checkpoint: None,
        compactions: 0,
    };
    let p = Script::new("driftwood", vec![finish("c3")]);
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&[]), saved, Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.ids(), ["builder-01.3.1.1", "builder-01.3.4.0"], "only the shell call, with its old id");
    let seen = p.seen();
    assert!(matches!(seen[0].messages.last(), Some(ChatMessage::Tool { call_id, .. }) if call_id == "c2"));
}

#[tokio::test(start_paused = true)]
async fn an_abort_during_a_tool_call_stores_no_result() {
    let p = Script::new("driftwood", vec![one("c1", "shell", json!({"command": "sleep 100"}))]);
    let host = Arc::new(Host::default());
    *host.hold.lock().unwrap() = Some(CancellationToken::new());
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::clone(&host) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let ctl = Ctl::default();
    let abort = ctl.abort.clone();
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(host.names(), ["shell"]);
    abort.cancel();
    assert_eq!(task.await.unwrap(), Ended::Stopped);
    assert!(book.tool_results().is_empty(), "the call is re-asked after a restart, never half-stored");
    assert!(matches!(book.saved().messages.last(), Some((_, ChatMessage::Assistant { .. }))));
}

#[tokio::test(start_paused = true)]
async fn messages_from_the_machine_arrive_at_the_next_turn() {
    let p = Script::new("driftwood", vec![one("c1", "read", json!({"path": "a"})), finish("c2")]);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (tx, mut rx) = mpsc::channel(4);
    tx.send("[andaime] The merge gate sent this back: test_expiry failed.".into()).await.unwrap();
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    let first = &p.seen()[0];
    let ChatMessage::User { content } = first.messages.last().unwrap() else { panic!() };
    let ContentPart::Text { text } = &content[0] else { panic!() };
    assert!(text.contains("merge gate sent this back"));
}

/// A tool host whose every result is big.
struct BigHost;
#[async_trait]
impl ToolHost for BigHost {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        HostResult { end: call.name == "finish", ..HostResult::ok("x".repeat(6000)) }
    }
}

#[tokio::test(start_paused = true)]
async fn a_long_session_is_compacted_and_keeps_going() {
    // A tiny window: every big tool result pushes the session over 60 %.
    let mut answers = Vec::new();
    for i in 0..3 {
        answers.push(one(&format!("c{i}"), "read", json!({"path": format!("f{i}")})));
    }
    answers.push(Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: tests. Done: read f0-f2.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]));
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);

    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 8000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    let cps = book.checkpoints.lock().unwrap().clone();
    assert_eq!(cps.len(), 1);
    assert!(cps[0].1.contains("Goal: tests"));
    let last = p.seen().last().unwrap().clone();
    let ChatMessage::User { content } = &last.messages[0] else { panic!() };
    let ContentPart::Text { text } = &content[0] else { panic!() };
    assert!(text.contains("<earlier-work>") && text.contains("Goal: tests"));
    assert!(last.messages.len() < 8, "older turns are gone from the request");
}

#[tokio::test(start_paused = true)]
async fn turns_book_under_the_sessions_role_and_summaries_apart() {
    // As in the compaction above: three big reads fill the window, the summary, then finish.
    let mut answers: Vec<Answer> =
        (0..3).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")}))).collect();
    answers.push(Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: tests. Done: read f0-f2.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]));
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let book = Arc::new(Book::default());
    let session = Session::new(
        Spec { role: Role::Researcher, ..spec(&[]) },
        Routes { main: route(&p, "qwen", 8000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    let (research, summary) = (UsageRole::Research, UsageRole::Summary);
    assert_eq!(*book.roles.lock().unwrap(), [research, research, research, summary, research]);
}

/// Books the role of each attempt a limiter hands it.
#[derive(Default)]
struct RoleSink(Mutex<Vec<UsageRole>>);

impl UsageSink for RoleSink {
    fn book(&self, role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {
        self.0.lock().unwrap().push(role);
    }
}

#[tokio::test(start_paused = true)]
async fn attempts_the_limiter_retries_book_under_the_sessions_role() {
    // A stream cut before any output, which the limiter retries: the session never sees it.
    let p = Script::new("driftwood", vec![Answer::Stream(Vec::new()), finish("c1")]);
    let sink = Arc::new(RoleSink::default());
    let limiter = Limiter::new("bulk", Limits::default()).unwrap();
    let limited = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, limiter, Lane::Bulk, 3)
        .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
    let mut main = route(&p, "qwen", 50_000);
    main.provider = Arc::new(limited);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let spec = Spec { role: Role::Planner, ..spec(&[]) };
    let r = run_with(routes, spec, Saved::new("plan"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(p.seen().len(), 2);
    assert_eq!(*sink.0.lock().unwrap(), [UsageRole::Plan], "the retried attempt");
    assert_eq!(*r.book.roles.lock().unwrap(), [UsageRole::Plan], "the attempt the session saw");
}

fn spent() -> Answer {
    Answer::Refuse(ProviderError::Unavailable("the deepseek budget for today is used up".into()))
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_model_hands_the_session_to_its_fallback_behind_its_pool() {
    let main = Script::new("deepseek", vec![spent()]);
    let fallback = Script::new("driftwood", vec![one("c1", "read", json!({"path": "a"})), finish("c2")]);
    let mut moved_to = route(&fallback, "qwen", 50_000);
    moved_to.scheduler = Scheduler::new("driftwood", 1, Duration::from_secs(60));
    let pool = Arc::clone(&moved_to.scheduler);
    let routes = Routes {
        main: route(&main, "deepseek-flash", 128_000),
        fallback: Some(moved_to),
        rescue: None,
        pool: Vec::new(),
    };
    // A worker holds the fallback pool's only stream.
    let worker = Ticket { agent: "builder-02".into(), what: "T-002".into(), priority: Priority::Normal, unblocks: 0 };
    let held = pool.acquire(worker).await;
    let task = tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let waiting: Vec<(String, Priority)> = pool.snapshot().waiting.into_iter().map(|w| (w.agent, w.priority)).collect();
    assert_eq!(waiting, [("builder-01".to_owned(), Priority::Improve)], "a moved session waits behind the pool's own");
    drop(held);
    let r = task.await.unwrap();
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(main.seen().len(), 1, "once unavailable, the main model is not asked again");
    assert_eq!(fallback.seen().iter().map(|r| r.model.as_str()).collect::<Vec<_>>(), ["qwen", "qwen"]);
    assert_eq!(*r.book.bad.lock().unwrap(), [(vec![BadKind::Unavailable], Resolution::Fallback)]);
    let booked: Vec<String> = r.book.usage.lock().unwrap().iter().map(|(p, _, _)| p.clone()).collect();
    assert_eq!(booked, ["driftwood", "driftwood"], "the refusal cost nothing");
}

#[tokio::test(start_paused = true)]
async fn without_a_fallback_an_unavailable_model_ends_the_session_at_once() {
    let main = Script::new("deepseek", vec![spent()]);
    let started = tokio::time::Instant::now();
    let r = run(&main).await;
    let Ended::Parked { reason } = &r.ended else { panic!("{:?}", r.ended) };
    assert!(reason.contains("model unavailable"), "{reason}");
    assert_eq!(started.elapsed(), Duration::ZERO, "nothing to wait for");
    assert_eq!(main.seen().len(), 1);
    assert!(r.book.usage.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_capped_fallback_hands_the_turn_back_to_a_healthy_main_route() {
    let main = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::ModelLimited {
                status: Some(429),
                message: "provider_usage_limit_exceeded".into(),
                retry_after: Duration::from_secs(20),
            }),
            finish("c1"),
        ],
    );
    let fallback = Script::new("yuca", vec![spent()]);
    let routes = Routes {
        main: route(&main, "qwen", 50_000),
        fallback: Some(route(&fallback, "deepseek", 50_000)),
        rescue: None,
        pool: Vec::new(),
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 2, "the healthy main route is asked again after the fallback cap");
    assert_eq!(fallback.seen().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_capped_pool_route_does_not_discard_the_healthy_main_route() {
    let main = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::Status { status: 503, message: "busy".into(), retry_after: None }),
            finish("c1"),
        ],
    );
    let paid = Script::new("openrouter", vec![spent()]);
    let routes = Routes {
        main: route(&main, "qwen", 50_000),
        fallback: None,
        rescue: None,
        pool: vec![route(&paid, "qwen-floor", 50_000)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 2);
    assert_eq!(paid.seen().len(), 1, "the capped pool route is left out of later attempts");
}

#[tokio::test(start_paused = true)]
async fn every_request_is_booked_even_when_its_usage_never_came() {
    let p = Script::new(
        "driftwood",
        vec![
            // Refused before the stream: the provider layer books it, not the session.
            Answer::Refuse(ProviderError::Status { status: 502, message: "Bad gateway".into(), retry_after: None }),
            dropped_mid_call(),
            lazy(),
            finish("c1"),
        ],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    let booked: Vec<Usage> = r.book.usage.lock().unwrap().iter().map(|(_, _, u)| *u).collect();
    assert_eq!(booked.len(), 3, "{booked:?}");
    let seen = p.seen();
    // The dropped call: the whole prompt, uncached, and a whole answer, since the server may have
    // gone on writing it.
    let dropped = Ceiling::of(&seen[1]);
    assert_eq!(booked[0], dropped.most(), "{:?}", booked[0]);
    assert_eq!((booked[0].output_tokens, booked[0].cache_read_tokens), (1000, 0));
    assert!(booked[0].input_tokens > dropped.prompt_tokens() / 2 && dropped.prompt_tokens() > 1000);
    // The lazy text finished: the whole prompt, and each of its 25 bytes as a token.
    let lazy = Ceiling::of(&seen[2]).unreported(Arrived { bytes: 25, calls: 0, finished: true });
    assert_eq!(booked[1], lazy);
    assert!(lazy.output_tokens >= 25);
    assert_eq!(booked[2], Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() }, "reported usage wins");
}

#[tokio::test(start_paused = true)]
async fn an_abort_mid_request_books_the_most_the_request_can_cost() {
    let p = Script::new("driftwood", vec![Answer::Hang]);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let ctl = Ctl::default();
    let abort = ctl.abort.clone();
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), 1, "the request is out");
    abort.cancel();
    assert_eq!(task.await.unwrap(), Ended::Stopped);
    let booked = book.usage.lock().unwrap().clone();
    assert_eq!(booked.len(), 1);
    let (provider, model, usage) = &booked[0];
    assert_eq!((provider.as_str(), model.as_str(), usage.output_tokens), ("driftwood", "qwen", 1000));
    assert!(usage.input_tokens > 0);
}

/// Books what a limiter hands it, with the role.
#[derive(Default)]
struct UsageBook(Mutex<Vec<(UsageRole, Usage)>>);

impl UsageSink for UsageBook {
    fn book(&self, role: UsageRole, _provider: &str, _model: &str, usage: &Usage) {
        self.0.lock().unwrap().push((role, *usage));
    }
}

/// Runs a session on `answers` behind a limiter whose failed and dropped attempts go to a sink,
/// aborts it once `sent` requests went out and everything settled, and returns what the sink and
/// the journal booked, and the requests.
async fn abort_after(
    answers: Vec<Answer>,
    sent: usize,
) -> (Vec<(UsageRole, Usage)>, Vec<(UsageRole, Usage)>, Vec<ChatRequest>) {
    let p = Script::new("driftwood", answers);
    let sink = Arc::new(UsageBook::default());
    let limiter = Limiter::new("bulk", Limits::default()).unwrap();
    let limited = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, limiter, Lane::Bulk, 3)
        .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
    let mut main = route(&p, "qwen", 50_000);
    main.provider = Arc::new(limited);
    let book = Arc::new(Book::default());
    let session = Session::new(
        Spec { role: Role::Planner, ..spec(&[]) },
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("plan"),
    );
    let ctl = Ctl::default();
    let abort = ctl.abort.clone();
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), sent, "the requests that went out before the abort");
    abort.cancel();
    assert_eq!(task.await.unwrap(), Ended::Stopped);
    let journal =
        book.roles.lock().unwrap().iter().copied().zip(book.usage.lock().unwrap().iter().map(|u| u.2)).collect();
    let sink = sink.0.lock().unwrap().clone();
    (sink, journal, p.seen())
}

#[tokio::test(start_paused = true)]
async fn an_abort_while_the_request_is_out_books_it_once_in_the_provider_layer() {
    let (sink, journal, seen) = abort_after(vec![Answer::Stall], 1).await;
    assert_eq!(sink, [(UsageRole::Plan, Ceiling::of(&seen[0]).most())], "the most it can cost");
    assert!(journal.is_empty(), "the session never saw it: it books nothing");
}

#[tokio::test(start_paused = true)]
async fn an_abort_mid_answer_books_what_arrived_once_in_the_session() {
    let partial = Answer::Partial(vec![Ok(StreamEvent::TextDelta { text: "Let me look at".into() })]);
    let (sink, journal, seen) = abort_after(vec![partial], 1).await;
    assert!(sink.is_empty(), "the stream was handed over: the limiter books nothing");
    // Cut short: the server may have gone on to max_tokens.
    assert_eq!(journal, [(UsageRole::Plan, Ceiling::of(&seen[0]).most())]);
}

#[tokio::test(start_paused = true)]
async fn an_abort_between_attempts_books_nothing_more() {
    // A reset with nothing back: the limiter books it at its ceiling and backs off. The abort
    // lands in the backoff, with nothing out: nothing more is booked.
    let reset = Answer::Refuse(ProviderError::Transport("connection reset".into()));
    let (sink, journal, seen) = abort_after(vec![reset], 1).await;
    assert_eq!(sink, [(UsageRole::Plan, Ceiling::of(&seen[0]).most())]);
    assert!(journal.is_empty(), "no phantom booking for a request that never went out again");
}

#[tokio::test(start_paused = true)]
async fn a_429_is_never_billed_and_the_retry_that_answers_is_booked_once() {
    let limited = Answer::Refuse(ProviderError::Status { status: 429, message: "slow down".into(), retry_after: None });
    let p = Script::new("driftwood", vec![limited, finish("c1")]);
    let sink = Arc::new(UsageBook::default());
    let limiter = Limiter::new("bulk", Limits::default()).unwrap();
    let limited = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, limiter, Lane::Bulk, 3)
        .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
    let mut main = route(&p, "qwen", 50_000);
    main.provider = Arc::new(limited);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(p.seen().len(), 2);
    assert!(sink.0.lock().unwrap().is_empty(), "the 429 was refused: not billed");
    let booked: Vec<Usage> = r.book.usage.lock().unwrap().iter().map(|(_, _, u)| *u).collect();
    assert_eq!(booked, [Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() }]);
}

#[tokio::test(start_paused = true)]
async fn failed_compaction_summaries_are_booked_too() {
    let mut answers: Vec<Answer> =
        (0..3).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")}))).collect();
    for _ in 0..3 {
        answers.push(Answer::Stream(vec![
            Ok(StreamEvent::TextDelta { text: "Goal: te".into() }),
            Err(ProviderError::Transport("reset".into())),
        ]));
    }
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 8000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1, "a plainer checkpoint stands in for the summary");
    let booked: Vec<Usage> = book.usage.lock().unwrap().iter().map(|(_, _, u)| *u).collect();
    assert_eq!(booked.len(), 3 + 3 + 1, "{booked:?}");
    let seen = p.seen();
    for (summary, req) in booked[3..6].iter().zip(&seen[3..6]) {
        // Cut short: its whole prompt, and the whole answer it may have gone on to write.
        assert_eq!(*summary, Ceiling::of(req).most(), "{summary:?}");
        assert_eq!(summary.output_tokens, u64::from(req.max_tokens.unwrap()));
    }
}

// ---- pictures from tools ------------------------------------------------------------------------

fn looking() -> Spec {
    let mut spec = spec(&[]);
    spec.tools.push(tool("look"));
    spec
}

/// The files of the pictures a request shows, and the text of its last message.
fn shown(req: &ChatRequest) -> (Vec<String>, String) {
    let users = req.messages.iter().filter_map(|m| match m {
        ChatMessage::User { content } => Some(content),
        _ => None,
    });
    let files = users
        .flatten()
        .filter_map(|p| match p {
            ContentPart::Picture(p) => p.file.clone(),
            _ => None,
        })
        .collect();
    let last = match req.messages.last() {
        Some(ChatMessage::User { content }) => content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("{other:?}"),
    };
    (files, last)
}

#[tokio::test(start_paused = true)]
async fn a_tools_pictures_reach_the_model_after_all_results_and_are_stored_with_theirs() {
    let p = Script::new(
        "vision",
        vec![
            calls(&[("c1", "look", json!({"page": "/"})), ("c2", "read", json!({"path": "a.css"}))]),
            one("c3", "read", json!({"path": "b.css"})),
            finish("c4"),
        ],
    );
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    let seen = p.seen();
    let (files, last) = shown(&seen[1]);
    assert_eq!(files, ["375.jpg", "1440.jpg"]);
    assert!(last.contains("Picture 1: / at 375 px\nPicture 2: / at 1440 px"), "{last}");
    let before = &seen[1].messages[seen[1].messages.len() - 3..];
    assert!(before[..2].iter().all(|m| matches!(m, ChatMessage::Tool { pictures, .. } if pictures.is_empty())));
    assert_eq!(seen[2].messages[..seen[1].messages.len()], seen[1].messages[..], "later turns keep the prefix");

    // What is stored: the results with their pictures, and no message nobody wrote.
    let stored = r.book.messages.lock().unwrap().clone();
    assert_eq!(stored.iter().filter(|(_, m)| matches!(m, ChatMessage::User { .. })).count(), 1, "the packet");
    let ChatMessage::Tool { content, pictures, .. } = &stored[2].1 else { panic!("{:?}", stored[2]) };
    assert_eq!((content.as_str(), pictures.len()), ("looked at /", 2));

    // A session resumed from there shows them again, once.
    let messages = stored.into_iter().take(4).collect();
    let again = Script::new("vision", vec![finish("c9")]);
    let routes = Routes { main: route(&again, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let saved = Saved { messages, checkpoint: None, compactions: 0 };
    let r = run_with(routes, looking(), saved, Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(shown(&again.seen()[0]).0, ["375.jpg", "1440.jpg"]);
}

#[tokio::test(start_paused = true)]
async fn a_route_that_takes_no_pictures_gets_their_lines() {
    let p = Script::new("text", vec![one("c1", "look", json!({"page": "/"})), finish("c2")]);
    let routes = Routes { main: named(&p, "plain", 50_000, false), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "it goes on instead of failing");
    let (files, last) = shown(&p.seen()[1]);
    assert!(files.is_empty());
    assert!(last.contains("which you cannot see") && last.ends_with("- / at 375 px\n- / at 1440 px"), "{last}");
}

#[tokio::test(start_paused = true)]
async fn new_pictures_go_to_a_route_that_takes_them() {
    let text = Script::new("text", vec![one("c1", "look", json!({"page": "/"})), finish("no")]);
    let vision = Script::new("vision", vec![finish("c2")]);
    // The text route comes first in the owner's order, and the session sticks to it.
    let routes = Routes {
        main: named(&text, "plain", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&vision, "seeing", 50_000, true)],
    };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!((text.seen().len(), vision.seen().len()), (1, 1));
    assert_eq!(shown(&vision.seen()[0]).0.len(), 2);

    // A window the pictures do not fit into, but their lines do.
    let text = Script::new("text", vec![one("c1", "look", json!({"page": "/"})), finish("c2")]);
    let small = Script::new("small", vec![finish("no")]);
    let routes = Routes {
        main: named(&text, "plain", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&small, "seeing", 3000, true)],
    };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!((text.seen().len(), small.seen().len()), (2, 0));
}

// ---- capability-aware route pools ---------------------------------------------------------------

fn image_saved() -> Saved {
    Saved {
        messages: vec![
            (0, ChatMessage::user_text("task")),
            (
                1,
                ChatMessage::User {
                    content: vec![
                        ContentPart::Text { text: "look at this".into() },
                        ContentPart::Image { mime: "image/png".into(), data_base64: "AAAA".into() },
                    ],
                },
            ),
        ],
        checkpoint: None,
        compactions: 0,
    }
}

fn named(p: &Arc<Script>, model: &str, window: u32, accepts_images: bool) -> ModelRoute {
    let mut route = route(p, model, window);
    route.accepts_images = accepts_images;
    route
}

#[tokio::test(start_paused = true)]
async fn an_image_request_never_uses_a_text_only_route_and_picks_the_vision_route() {
    let text = Script::new("text-provider", vec![finish("would-not-run")]);
    let vision = Script::new("vision-provider", vec![finish("c1")]);
    let routes = Routes {
        main: named(&text, "text-model", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&vision, "vision-model", 50_000, true)],
    };
    let r = run_with(routes, spec(&[]), image_saved(), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert!(text.seen().is_empty(), "a text-only route must never receive an image");
    let seen = vision.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].model, "vision-model");
    assert!(seen[0].messages.iter().any(
        |m| matches!(m, ChatMessage::User { content } if content.iter().any(|p| matches!(p, ContentPart::Image { .. })))
    ));
    let usage = r.book.usage.lock().unwrap();
    assert_eq!(usage[0].0, "vision-provider", "usage is attributed to the provider actually used");
    assert_eq!(usage[0].1, "vision-model");
}

#[tokio::test(start_paused = true)]
async fn an_image_request_with_no_vision_route_fails_before_any_provider_is_called() {
    let text = Script::new("text-provider", vec![finish("would-not-run")]);
    let other = Script::new("text-provider-2", vec![finish("would-not-run")]);
    let routes = Routes {
        main: named(&text, "text-model", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&other, "other-model", 50_000, false)],
    };
    let r = run_with(routes, spec(&[]), image_saved(), Arc::default(), Arc::default()).await;
    assert!(matches!(r.ended, Ended::Parked { .. }), "{:?}", r.ended);
    assert!(text.seen().is_empty() && other.seen().is_empty(), "no provider received the image");
    assert_eq!(r.book.usage.lock().unwrap().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_request_too_large_for_a_small_window_route_uses_the_larger_route() {
    let small = Script::new("small-provider", vec![finish("would-not-run")]);
    let big = Script::new("big-provider", vec![finish("c1")]);
    let routes = Routes {
        main: named(&small, "small-model", 1005, true),
        fallback: None,
        rescue: None,
        pool: vec![named(&big, "big-model", 50_000, true)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("Make the tests pass."), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert!(small.seen().is_empty(), "the request does not fit the small window");
    assert_eq!(big.seen().len(), 1);
    assert_eq!(big.seen()[0].model, "big-model");

    // No route's window fits: the session compacts and parks without sending anything.
    let small2 = Script::new("small-provider", vec![finish("would-not-run")]);
    let big2 = Script::new("big-provider", vec![finish("would-not-run")]);
    let routes = Routes {
        main: named(&small2, "small-model", 1005, true),
        fallback: None,
        rescue: None,
        pool: vec![named(&big2, "big-model", 1005, true)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("Make the tests pass."), Arc::default(), Arc::default()).await;
    assert!(matches!(r.ended, Ended::Parked { .. }), "{:?}", r.ended);
    assert!(small2.seen().is_empty() && big2.seen().is_empty());
    let bad = r.book.bad.lock().unwrap();
    assert_eq!(bad[0].0.first(), Some(&BadKind::Overflow), "{:?}", bad[0]);
}

#[tokio::test(start_paused = true)]
async fn what_the_last_prompt_came_to_says_whether_the_next_one_fits() {
    let counted = |came_to: u64| {
        let mut events = call("c1", "read_file", json!({"path": "a.txt"}));
        events[2] =
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: came_to, output_tokens: 10, ..Usage::default() } });
        Answer::Stream(events)
    };
    // 30,000 characters are taken for about 7,500 tokens. A table may have twice as many.
    for (came_to, stays) in [(7_500, true), (15_000, false)] {
        let small = Script::new("small-provider", vec![counted(came_to), finish("c2")]);
        let big = Script::new("big-provider", vec![finish("c3")]);
        let routes = Routes {
            main: named(&small, "small-model", 14_000, true),
            fallback: None,
            rescue: None,
            pool: vec![named(&big, "big-model", 90_000, true)],
        };
        // The first turn has to start on the small one.
        let saved = Saved::new("1.2.3\t".repeat(5_000));
        for _ in 0..40 {
            routes.pool[0].breaker.record_outcome(BreakerOutcome::Fault);
        }
        let r = run_with(routes, spec(&["a.txt"]), saved, Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished);
        assert_eq!((small.seen().len(), big.seen().len()), if stays { (2, 0) } else { (1, 1) }, "{came_to}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_retryable_or_unavailable_start_fails_over_to_another_pool_route() {
    for (n, error) in [
        ProviderError::Status { status: 503, message: "busy".into(), retry_after: None },
        ProviderError::Unavailable("the paid budget for today is used up".into()),
    ]
    .into_iter()
    .enumerate()
    {
        let paid = Script::new(&format!("paid-provider-{n}"), vec![Answer::Refuse(error.clone())]);
        let free = Script::new(&format!("free-provider-{n}"), vec![finish("c1")]);
        let routes = Routes {
            main: named(&paid, "paid-model", 50_000, true),
            fallback: None,
            rescue: None,
            pool: vec![named(&free, "free-model", 50_000, true)],
        };
        let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished, "{error:?}");
        assert_eq!(paid.seen().len(), 1);
        assert_eq!(free.seen().len(), 1);
        assert_eq!(free.seen()[0].model, "free-model");
        // The failed start booked nothing in the session; the answer is attributed to the free route.
        let usage = r.book.usage.lock().unwrap();
        assert_eq!(usage.len(), 1, "{error:?}");
        assert_eq!(usage[0].0, format!("free-provider-{n}"));
        assert_eq!(usage[0].1, "free-model");
    }
}

/// Two sessions ask at once, with a pool route that runs `pool_model`: how many of their requests
/// went to the primary, which runs `model-a`, and to that route.
async fn two_requests_at_once(pool_model: &str) -> (usize, usize) {
    let a = Script::new("provider-a", vec![Answer::Hang, Answer::Hang]);
    let b = Script::new("provider-b", vec![Answer::Hang]);
    let routes = Routes {
        main: named(&a, "model-a", 50_000, true),
        fallback: None,
        rescue: None,
        pool: vec![named(&b, pool_model, 50_000, true)],
    };
    let mut running = Vec::new();
    for asked in 1..=2 {
        let ctl = Ctl::default();
        let abort = ctl.abort.clone();
        let routes = routes.clone();
        let session = tokio::spawn(async move {
            let session = Session::new(
                spec(&[]),
                routes,
                Arc::new(Host::default()) as Arc<dyn ToolHost>,
                Arc::new(Book::default()) as Arc<dyn Journal>,
                Saved::new("task"),
            );
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        });
        for _ in 0..100 {
            if a.seen().len() + b.seen().len() == asked {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(a.seen().len() + b.seen().len(), asked);
        running.push((abort, session));
    }
    let went = (a.seen().len(), b.seen().len());
    for (abort, session) in running {
        abort.cancel();
        session.await.unwrap();
    }
    went
}

#[tokio::test(start_paused = true)]
async fn routes_with_the_main_model_split_the_load_and_the_others_wait_for_it_to_be_full() {
    assert_eq!(two_requests_at_once("model-a").await, (1, 1), "the second takes the idle one");
    assert_eq!(two_requests_at_once("model-b").await, (2, 0), "the primary has a free stream");
}

#[tokio::test(start_paused = true)]
async fn a_transient_failure_does_not_pin_a_session_to_a_smaller_pool_route() {
    let bulk = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::Status { status: 503, message: "busy".into(), retry_after: None }),
            finish("c2"),
        ],
    );
    let small = Script::new("openfield", vec![one("c1", "read", json!({"path": "a"}))]);
    let mut pool_route = route(&small, "deepseek", 50_000);
    pool_route.scheduler = Scheduler::new("openfield", 1, Duration::from_secs(60));
    let pool_sched = Arc::clone(&pool_route.scheduler);
    let routes =
        Routes { main: route(&bulk, "qwen-3.8-max", 50_000), fallback: None, rescue: None, pool: vec![pool_route] };
    let host = Arc::new(Host::default());
    let hold = CancellationToken::new();
    *host.hold.lock().unwrap() = Some(hold.clone());
    let task = {
        let host = Arc::clone(&host);
        tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), host))
    };
    for _ in 0..100 {
        if !host.names().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(host.names(), ["read"], "the first turn fails over to the small pool route");
    // While the first turn is held after its tool call, occupy the small route's only stream.
    // A session must not come back to it on the next turn thanks to a stale failure count.
    let worker = Ticket { agent: "builder-02".into(), what: "T-002".into(), priority: Priority::Normal, unblocks: 0 };
    let held = pool_sched.acquire(worker).await;
    hold.cancel();
    let r = task.await.unwrap();
    drop(held);
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(small.seen().len(), 1, "the pool was used only for the transient failure");
    let bulk_seen = bulk.seen();
    assert_eq!(bulk_seen.len(), 2, "the next turn returns to the larger healthy main route");
    assert_eq!(bulk_seen[1].model, "qwen-3.8-max");
}

// ---- routing health, cooldowns, rescue and control priorities -----------------------------------

#[tokio::test(start_paused = true)]
async fn a_failed_route_is_not_reselected_ahead_of_a_busy_healthy_route() {
    let main = Script::new("bulk", vec![dropped_mid_call(), finish("c0")]);
    let pool = Script::new("small", vec![finish("c1")]);
    let mut pool_route = route(&pool, "small-model", 50_000);
    pool_route.scheduler = Scheduler::new("small", 2, Duration::from_secs(60));
    let pool_sched = Arc::clone(&pool_route.scheduler);
    let worker = Ticket { agent: "builder-02".into(), what: "T-002".into(), priority: Priority::Normal, unblocks: 0 };
    let held = pool_sched.acquire(worker).await;
    let routes =
        Routes { main: route(&main, "qwen-3.8-max", 50_000), fallback: None, rescue: None, pool: vec![pool_route] };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    drop(held);
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 1, "the route that just failed is not retried while a healthy route exists");
    assert_eq!(pool.seen().len(), 1, "the healthy pool route is used even while busy");
}

#[tokio::test(start_paused = true)]
async fn a_paused_route_prefers_an_open_breaker_with_a_shorter_probe_wait() {
    let paused_source = Script::new("paused-provider", vec![finish("p1")]);
    let paused = LoadProv::new(Arc::clone(&paused_source), 4);
    paused.paused_ms.store(120_000, Ordering::Relaxed);
    let paused_route = route_on(Arc::clone(&paused) as Arc<dyn Provider>, "paused-model", 50_000, 4);
    let open_source = Script::new("open-provider", vec![finish("c1")]);
    let open_route = route_on(Arc::clone(&open_source) as Arc<dyn Provider>, "open-model", 50_000, 4);
    for _ in 0..10 {
        open_route.breaker.record(true);
    }
    assert!(open_route.breaker.snapshot().open);
    let routes = Routes { main: paused_route, fallback: None, rescue: None, pool: vec![open_route.clone()] };
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(open_source.seen().len(), 1, "the open route is probed after its shorter wait");
    assert_eq!(paused_source.seen().len(), 0, "the longer-paused route is not chosen first");
    assert!(started.elapsed() >= Duration::from_secs(30), "{:?}", started.elapsed());
    assert!(!open_route.breaker.snapshot().open, "a good probe closes the breaker");
}

#[tokio::test(start_paused = true)]
async fn open_breaker_routes_are_skipped_when_a_healthy_route_exists() {
    let open_source = Script::new("open-provider", vec![finish("x")]);
    let open_route = route_on(Arc::clone(&open_source) as Arc<dyn Provider>, "open-model", 50_000, 4);
    for _ in 0..10 {
        open_route.breaker.record(true);
    }
    let healthy = Script::new("healthy-provider", vec![finish("c1")]);
    let routes =
        Routes { main: open_route, fallback: None, rescue: None, pool: vec![route(&healthy, "healthy-model", 50_000)] };
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(healthy.seen().len(), 1);
    assert_eq!(open_source.seen().len(), 0);
    assert_eq!(started.elapsed(), Duration::ZERO, "no wait for the open route's probe");
}

#[tokio::test(start_paused = true)]
async fn sticky_is_honored_by_relative_load_not_absolute_count() {
    let a = Script::new("provider-a", vec![one("c1", "read", json!({"path": "a"})), finish("c2")]);
    let b = Script::new("provider-b", vec![finish("b1"), finish("b2")]);
    let load_a = LoadProv::new(Arc::clone(&a), 128);
    let load_b = LoadProv::new(Arc::clone(&b), 128);
    let routes = Routes {
        main: route_on(Arc::clone(&load_a) as Arc<dyn Provider>, "model-a", 50_000, 128),
        fallback: None,
        rescue: None,
        pool: vec![route_on(Arc::clone(&load_b) as Arc<dyn Provider>, "model-b", 50_000, 128)],
    };
    let host = Arc::new(Host::default());
    let hold = CancellationToken::new();
    *host.hold.lock().unwrap() = Some(hold.clone());
    let task = {
        let host = Arc::clone(&host);
        tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), host))
    };
    for _ in 0..100 {
        if !host.names().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(host.names(), ["read"]);
    // 10 active of 128 is 7.8 % load, within the stickiness margin of the idle route.
    load_a.in_use.store(10, Ordering::Relaxed);
    hold.cancel();
    let r = task.await.unwrap();
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(a.seen().len(), 2, "the sticky route is kept while its relative load is near the best");
    assert_eq!(b.seen().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn model_limited_cooldown_is_shared_across_sessions_and_sticky_is_not_pinned() {
    let limited = |_| {
        Answer::Refuse(ProviderError::ModelLimited {
            status: Some(429),
            message: "provider_usage_limit_exceeded".into(),
            retry_after: Duration::from_secs(60),
        })
    };
    let p = Script::new("driftwood", vec![limited(()), finish("c1"), finish("c2")]);
    let main = route(&p, "qwen", 50_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let first = {
        let routes = routes.clone();
        tokio::spawn(async move {
            run_with(routes, spec(&[]), Saved::new("task one"), Arc::default(), Arc::default()).await
        })
    };
    for _ in 0..200 {
        if p.seen().len() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), 1, "the first session hit the model limit");
    let second_started = tokio::time::Instant::now();
    let second = {
        let routes = routes.clone();
        tokio::spawn(async move {
            run_with(routes, spec(&[]), Saved::new("task two"), Arc::default(), Arc::default()).await
        })
    };
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), 1, "a second session does not hit the cooling route before the cooldown");
    let a = first.await.unwrap();
    let b = second.await.unwrap();
    assert_eq!((&a.ended, &b.ended), (&Ended::Finished, &Ended::Finished), "{:?} {:?}", a.ended, b.ended);
    assert_eq!(p.seen().len(), 3);
    assert!(second_started.elapsed() >= Duration::from_secs(59), "{:?}", second_started.elapsed());
    let snap = breaker.snapshot();
    assert!(!snap.open && snap.bad == 0, "a model limit is not a provider fault: {snap:?}");
}

#[tokio::test(start_paused = true)]
async fn a_model_limited_outcome_clears_sticky_and_cools_the_route() {
    let main = Script::new(
        "driftwood",
        vec![
            one("c1", "read", json!({"path": "a"})),
            Answer::Stream(vec![Err(ProviderError::ModelLimited {
                status: Some(429),
                message: "provider_usage_limit_exceeded".into(),
                retry_after: Duration::from_secs(20),
            })]),
        ],
    );
    let pool = Script::new("openrouter", vec![finish("c2")]);
    let routes = Routes {
        main: route(&main, "qwen-3.8-max", 50_000),
        fallback: None,
        rescue: None,
        pool: vec![route(&pool, "qwen-floor", 50_000)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 2);
    assert_eq!(pool.seen().len(), 1, "after the model limit and cooldown the healthy pool route answers");
}

/// The owner's pause: closed while it is true.
struct Pause(tokio::sync::watch::Sender<bool>);

#[async_trait]
impl Gate for Pause {
    async fn wait(&self, stop: &CancellationToken, abort: &CancellationToken) -> bool {
        let mut paused = self.0.subscribe();
        tokio::select! {
            biased;
            () = stop.cancelled() => false,
            () = abort.cancelled() => false,
            open = paused.wait_for(|paused| !paused) => open.is_ok(),
        }
    }

    async fn is_closed(&self) -> bool {
        *self.0.borrow()
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_paused_while_its_turn_waits_leaves_the_stream_to_others() {
    let ticket =
        |agent: &str| Ticket { agent: agent.into(), what: "a turn".into(), priority: Priority::Normal, unblocks: 0 };
    for resumes in [true, false] {
        let p = Script::new("driftwood", vec![finish("c1")]);
        let mut main = route(&p, "qwen", 50_000);
        main.scheduler = Scheduler::new("bulk", 1, Duration::from_secs(60));
        let scheduler = Arc::clone(&main.scheduler);
        let busy = scheduler.acquire(ticket("other-01")).await;
        let pause = Arc::new(Pause(tokio::sync::watch::Sender::new(false)));
        let ctl = Ctl { gate: Some(Arc::clone(&pause) as Arc<dyn Gate>), ..Ctl::default() };
        let session = Session::new(
            spec(&[]),
            Routes { main, fallback: None, rescue: None, pool: Vec::new() },
            Arc::new(Host::default()) as Arc<dyn ToolHost>,
            Arc::new(Book::default()) as Arc<dyn Journal>,
            Saved::new("task"),
        );
        let running = {
            let ctl = ctl.clone();
            tokio::spawn(async move {
                let (_tx, mut rx) = mpsc::channel(1);
                session.run(&mut rx, &ctl).await
            })
        };
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(scheduler.snapshot().waiting.len(), 1, "its turn waits");
        pause.0.send_replace(true);
        drop(busy);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(p.seen().is_empty(), "a paused run asks the model nothing");
        let now = scheduler.snapshot();
        assert_eq!((now.in_use, now.waiting.len()), (0, 0), "and holds nothing");
        if resumes {
            pause.0.send_replace(false);
            assert_eq!(running.await.unwrap(), Ended::Finished);
            assert_eq!(p.seen().len(), 1);
        } else {
            ctl.stop.cancel();
            assert_eq!(running.await.unwrap(), Ended::Stopped);
        }
        let now = scheduler.snapshot();
        assert_eq!((now.in_use, now.waiting.len()), (0, 0));
    }
}

/// Two routes with one stream each, both taken by others, and `n` sessions that may use either.
struct Crowded {
    main: (Arc<Script>, Arc<Scheduler>),
    other: (Arc<Script>, Arc<Scheduler>),
    taken: (Stream, Stream),
    pause: Arc<Pause>,
    /// Those of the first route and of the other one.
    breakers: [Arc<Breaker>; 2],
    running: Vec<tokio::task::JoinHandle<Ended>>,
}

async fn crowded(n: usize) -> Crowded {
    let taken = |what: &str| Ticket { agent: "x".into(), what: what.into(), priority: Priority::Normal, unblocks: 0 };
    let (p, q) = (
        Script::new("driftwood", (0..n).map(|_| finish("m")).collect()),
        Script::new("openfield", (0..n).map(|_| finish("o")).collect()),
    );
    let (mut main, mut other) = (route(&p, "qwen", 50_000), route(&q, "small", 50_000));
    main.scheduler = Scheduler::new("main", 1, Duration::from_secs(60));
    other.scheduler = Scheduler::new("other", 1, Duration::from_secs(60));
    let (a, b) = (Arc::clone(&main.scheduler), Arc::clone(&other.scheduler));
    let taken = (a.acquire(taken("a")).await, b.acquire(taken("b")).await);
    let pause = Arc::new(Pause(tokio::sync::watch::Sender::new(false)));
    let breakers = [&main, &other].map(|route| Arc::clone(&route.breaker));
    let routes = Routes { main, fallback: None, rescue: None, pool: vec![other] };
    let mut running = Vec::new();
    for _ in 0..n {
        let session = Session::new(
            spec(&[]),
            routes.clone(),
            Arc::new(Host::default()) as Arc<dyn ToolHost>,
            Arc::new(Book::default()) as Arc<dyn Journal>,
            Saved::new("task"),
        );
        let ctl = Ctl { gate: Some(Arc::clone(&pause) as Arc<dyn Gate>), ..Ctl::default() };
        running.push(tokio::spawn(async move {
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        }));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Crowded { main: (p, a), other: (q, b), taken, pause, breakers, running }
}

fn goes_away(breaker: &Breaker) {
    for _ in 0..10 {
        breaker.record(true);
    }
    assert!(breaker.is_open());
}

#[tokio::test(start_paused = true)]
async fn when_a_server_goes_away_all_who_wait_for_it_go_to_the_other_ones_line() {
    let c = crowded(3).await;
    tokio::time::sleep(Duration::from_secs(20)).await;
    let lines = (Arc::clone(&c.main.1), Arc::clone(&c.other.1));
    let waiting = || (lines.0.snapshot().waiting.len(), lines.1.snapshot().waiting.len());
    assert_eq!(waiting(), (2, 1), "the third took the shorter line from the start");
    goes_away(&c.breakers[0]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(waiting(), (0, 3), "nobody finds out by asking the dead one");
    drop(c.taken.0);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!((waiting(), c.main.0.seen().len()), ((0, 3), 0), "a stream free there means nothing now");
    // It answers a turn of somebody else's again: those who wait take its free stream.
    c.breakers[0].record(false);
    for session in c.running {
        assert_eq!(session.await.unwrap(), Ended::Finished);
    }
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (3, 0));
}

#[tokio::test(start_paused = true)]
async fn when_all_servers_went_away_a_turn_stays_where_it_waits() {
    let c = crowded(1).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    goes_away(&c.breakers[1]);
    goes_away(&c.breakers[0]);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!((c.main.1.snapshot().waiting.len(), c.other.1.snapshot().waiting.len()), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_turn_in_a_long_line_goes_where_a_stream_is_free() {
    let c = crowded(2).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!((c.main.1.snapshot().waiting.len(), c.other.1.snapshot().waiting.len()), (2, 0), "the usual route");
    drop(c.taken.1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (0, 2), "one after the other, as it is free");
    for session in c.running {
        assert_eq!(session.await.unwrap(), Ended::Finished);
    }
    let (main, other) = (c.main.1.snapshot(), c.other.1.snapshot());
    assert_eq!((main.waiting.len(), other.waiting.len(), other.in_use), (0, 0, 0), "it left its place in the line");
}

#[tokio::test(start_paused = true)]
async fn a_turn_keeps_its_place_while_nothing_else_is_free() {
    let c = crowded(1).await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    drop(c.taken.0);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_paused_run_sends_nothing_to_the_free_route_either() {
    let c = crowded(1).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    c.pause.0.send_replace(true);
    drop(c.taken.1);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (0, 0));
    assert_eq!(c.other.1.snapshot().in_use, 0, "and keeps no stream from others");
    c.pause.0.send_replace(false);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(c.main.0.seen().len() + c.other.0.seen().len(), 1);
}

/// Other projects' sessions go by the same breaker: a run that ends is no sign of a sick provider.
#[tokio::test(start_paused = true)]
async fn a_stream_ended_with_its_run_is_no_provider_fault() {
    let ended =
        Answer::Stream(vec![Ok(StreamEvent::TextDelta { text: "Let me".into() }), Err(ProviderError::Cancelled)]);
    let p = Script::new("driftwood", vec![ended, finish("c1")]);
    let main = route(&p, "qwen", 50_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    let snap = breaker.snapshot();
    assert_eq!((snap.bad, snap.turns), (0, 1), "only the good turn counts: {snap:?}");
}

#[tokio::test(start_paused = true)]
async fn rescue_is_tried_when_main_and_fallback_are_unavailable() {
    let main = Script::new("deepseek", vec![spent()]);
    let fallback = Script::new("yuca", vec![spent()]);
    let rescue = Script::new("openrouter", vec![finish("c1")]);
    let routes = Routes {
        main: route(&main, "deepseek-flash", 50_000),
        fallback: Some(route(&fallback, "deepseek-v4", 50_000)),
        rescue: Some(route(&rescue, "glm", 50_000)),
        pool: Vec::new(),
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((main.seen().len(), fallback.seen().len(), rescue.seen().len()), (1, 1, 1));
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Rescue);
}

#[tokio::test(start_paused = true)]
async fn summary_respects_model_limit_and_records_no_provider_fault() {
    let mut answers: Vec<Answer> =
        (0..3).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")}))).collect();
    answers.push(Answer::Refuse(ProviderError::ModelLimited {
        status: Some(429),
        message: "provider_usage_limit_exceeded".into(),
        retry_after: Duration::from_secs(20),
    }));
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let main = route(&p, "qwen", 8000);
    let breaker = Arc::clone(&main.breaker);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert_eq!(p.seen().len(), 5, "3 turns + one summary attempt + the final turn");
    assert!(p.seen()[3].max_tokens.is_some_and(|room| (3000..8000).contains(&room)), "what the small window leaves");
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1, "a fallback digest stands in");
    let snap = breaker.snapshot();
    assert!(!snap.open && snap.bad == 0, "a model limit is neutral for the breaker: {snap:?}");
    assert_eq!(snap.turns, 4, "three good turns and the final good turn; the model limit did not count");
}

#[tokio::test(start_paused = true)]
async fn needs_compaction_does_not_double_count_max_tokens() {
    let tools = spec(&[]).tools;
    let probe = |big: &str| ChatRequest {
        model: "qwen".into(),
        system: "system".into(),
        messages: vec![
            ChatMessage::user_text("task"),
            ChatMessage::Assistant { reasoning: None, text: Some(big.into()), tool_calls: Vec::new() },
            ChatMessage::Assistant { reasoning: None, text: Some("ok".into()), tool_calls: Vec::new() },
        ],
        tools: tools.clone(),
        max_tokens: Some(100),
        temperature: None,
        tool_choice: ToolChoice::Auto,
    };
    let base = estimate_prompt_tokens(&probe(""));
    let need = 450u64.saturating_sub(base);
    let big = "x".repeat(usize::try_from(need * 4).unwrap());
    let prompt = estimate_prompt_tokens(&probe(&big));
    assert!((401..=500).contains(&prompt), "tuned prompt tokens: {prompt}");
    // prompt + output(100) <= 600 (60 % of 1000) does not compact; counting max_tokens twice would.
    let saved = Saved {
        messages: vec![
            (0, ChatMessage::user_text("task")),
            (1, ChatMessage::Assistant { reasoning: None, text: Some(big), tool_calls: Vec::new() }),
            (2, ChatMessage::Assistant { reasoning: None, text: Some("ok".into()), tool_calls: Vec::new() }),
        ],
        checkpoint: None,
        compactions: 0,
    };
    let p = Script::new("driftwood", vec![finish("c1")]);
    let mut main = route(&p, "qwen", 1000);
    main.max_tokens = 100;
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        saved,
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert!(book.checkpoints.lock().unwrap().is_empty(), "no compaction below the configured threshold");
    assert_eq!(p.seen().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_planner_queues_behind_an_audit_in_the_scheduler() {
    let scheduler = Scheduler::new("control", 1, Duration::from_secs(60));
    let holder = Ticket { agent: "holder".into(), what: "hold".into(), priority: Priority::Normal, unblocks: 0 };
    let held = scheduler.acquire(holder).await;
    let p = Script::new("control-provider", vec![finish("a1"), finish("a2")]);
    let mut main = route(&p, "qwen", 50_000);
    main.scheduler = Arc::clone(&scheduler);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let planner_spec = Spec {
        agent: "master-plan".into(),
        role: Role::Planner,
        ticket: Ticket { agent: "master-plan".into(), what: "plan".into(), priority: Priority::Control, unblocks: 0 },
        ..spec(&[])
    };
    let audit_spec = Spec {
        agent: "master-audit".into(),
        role: Role::Auditor,
        ticket: Ticket { agent: "master-audit".into(), what: "audit".into(), priority: Priority::Control, unblocks: 0 },
        ..spec(&[])
    };
    let planner = {
        let routes = routes.clone();
        tokio::spawn(
            async move { run_with(routes, planner_spec, Saved::new("plan"), Arc::default(), Arc::default()).await },
        )
    };
    for _ in 0..100 {
        if scheduler.snapshot().waiting.len() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(scheduler.snapshot().waiting[0].priority, Priority::Path, "a planner queues below control");
    let audit = {
        let routes = routes.clone();
        tokio::spawn(
            async move { run_with(routes, audit_spec, Saved::new("audit"), Arc::default(), Arc::default()).await },
        )
    };
    for _ in 0..100 {
        if scheduler.snapshot().waiting.len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let waiting: Vec<(String, Priority)> =
        scheduler.snapshot().waiting.into_iter().map(|w| (w.agent, w.priority)).collect();
    assert_eq!(
        waiting,
        [("master-audit".to_owned(), Priority::Control), ("master-plan".to_owned(), Priority::Path),],
        "the audit is served before the planner of the same ticket priority"
    );
    drop(held);
    assert_eq!(planner.await.unwrap().ended, Ended::Finished);
    assert_eq!(audit.await.unwrap().ended, Ended::Finished);
}

/// Two streams, one of them kept for control turns. One planner streams and a second one waits
/// for a stream: the second must hold neither the account's other permit nor a start token while
/// it waits, or the audit's reserved stream is of no use.
#[tokio::test(start_paused = true)]
async fn an_audit_starts_at_once_while_a_planner_waits_for_a_stream() {
    let limits = Limits { max_concurrency: 2, max_rps: 0.1, min_rps: 0.02, burst: 2, ..Limits::default() };
    let limiter = Limiter::new("control", limits).unwrap();
    let planning = Answer::Partial(vec![Ok(StreamEvent::TextDelta { text: "Planning".into() })]);
    let p = Script::new("control", vec![planning, finish("a1"), finish("p2")]);
    let provider = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, Arc::clone(&limiter), Lane::Control, 4);
    let mut main = route_on(Arc::new(provider), "qwen", 50_000, 2);
    main.scheduler = Scheduler::with_control_reserve("control", 2, Duration::from_secs(60), 1);
    let scheduler = Arc::clone(&main.scheduler);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let start = |agent: &str, role: Role, ctl: &Ctl| {
        let ticket = Ticket { agent: agent.into(), what: agent.into(), priority: Priority::Control, unblocks: 0 };
        let spec = Spec { agent: agent.into(), role, ticket, ..spec(&[]) };
        let (host, book) = (Arc::new(Host::default()), Arc::new(Book::default()));
        let session = Session::new(spec, routes.clone(), host, book, Saved::new(agent));
        let ctl = ctl.clone();
        tokio::spawn(async move {
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        })
    };
    let settle = || async {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    };
    let first_ctl = Ctl::default();
    let first = start("planner-1", Role::Planner, &first_ctl);
    settle().await;
    let second = start("planner-2", Role::Planner, &Ctl::default());
    settle().await;
    assert_eq!((p.seen().len(), scheduler.snapshot().waiting.len()), (1, 1), "one streams, one waits");
    let s = limiter.snapshot();
    assert_eq!((s.in_use, s.requests), (1, 1), "the waiting planner took nothing from the account");

    let asked = tokio::time::Instant::now();
    let audit = start("audit", Role::Auditor, &Ctl::default());
    assert_eq!(audit.await.unwrap(), Ended::Finished);
    assert_eq!(asked.elapsed(), Duration::ZERO, "the audit waits for nobody");

    // The planner is not starved: it goes as soon as the first one's stream is free.
    first_ctl.abort.cancel();
    assert_eq!(first.await.unwrap(), Ended::Stopped);
    assert_eq!(second.await.unwrap(), Ended::Finished);
    assert_eq!((limiter.snapshot().in_use, scheduler.snapshot().in_use), (0, 0), "everything came back");
}

#[tokio::test(start_paused = true)]
async fn a_session_whose_turns_all_end_in_a_tool_call_goes_on_however_often_one_was_redone() {
    let mut answers = Vec::new();
    for turn in 0..6 {
        answers.push(lazy());
        answers.push(one(&format!("c{turn}"), "read", json!({"path": format!("f{turn}")})));
    }
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished, "its work got done on every turn");
    assert_eq!(r.host.names().len(), 7);
    let bad = r.book.bad.lock().unwrap();
    assert_eq!(bad.len(), 6);
    assert!(bad.iter().all(|(_, resolution)| *resolution == Resolution::Retry));
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_never_gets_a_tool_call_parks_the_session() {
    let p = Script::new("driftwood", std::iter::repeat_with(lazy).take(20).collect());
    let r = run(&p).await;
    assert!(matches!(r.ended, Ended::Parked { .. }), "{:?}", r.ended);
    assert!(p.seen().len() <= 9, "the ladder ends it: {}", p.seen().len());
}

/// `answer`, for which the provider counted `tokens` prompt tokens.
fn given(tokens: u64, answer: Answer) -> Answer {
    let Answer::Stream(mut events) = answer else { panic!("an answer that ran to its end") };
    events.retain(|e| !matches!(e, Ok(StreamEvent::Usage { .. })));
    events.push(Ok(StreamEvent::Usage { usage: Usage { input_tokens: tokens, output_tokens: 9, ..Usage::default() } }));
    Answer::Stream(events)
}

/// Every read brings `0` bytes of text.
struct Results(usize);

#[async_trait]
impl ToolHost for Results {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if call.name == "finish" {
            return HostResult { end: true, ..HostResult::ok("handed in") };
        }
        HostResult::ok(format!("{}:{}", call.args, "x".repeat(self.0)))
    }
}

async fn run_reading(routes: Routes, size: usize, saved: Saved) -> (Ended, Arc<Book>) {
    let book = Arc::new(Book::default());
    let host = Arc::new(Results(size)) as Arc<dyn ToolHost>;
    let session = Session::new(spec(&[]), routes, host, Arc::clone(&book) as Arc<dyn Journal>, saved);
    let (_tx, mut rx) = mpsc::channel(1);
    (session.run(&mut rx, &Ctl::default()).await, book)
}

fn results(req: &ChatRequest) -> Vec<&str> {
    req.messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::Tool { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

fn read(n: usize) -> Answer {
    one(&format!("c{n}"), "read", json!({"path": format!("f{n}")}))
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_half_a_prompt_is_redone_with_a_shorter_one() {
    // Three reads of 40,000 characters: with the third the provider gives the model only the end.
    // It answers with a call, but one from a model that never saw its task.
    let p = Script::new(
        "driftwood",
        vec![
            given(500, read(1)),
            given(12_000, read(2)),
            given(25_000, read(3)),
            given(6_000, one("wrong", "write", json!({"path": "summary.md", "content": "The attached file…"}))),
            given(26_000, finish("c4")),
        ],
    );
    let main = route(&p, "qwen", 500_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 40_000, Saved::new("Make the tests pass.")).await;
    assert_eq!(ended, Ended::Finished);

    let seen = p.seen();
    assert_eq!(seen.len(), 5);
    assert!(results(&seen[3]).iter().all(|r| r.len() > 40_000), "nothing is known yet");
    let shown = results(&seen[4]);
    assert_eq!(shown.len(), 3, "every call keeps its result");
    assert!(shown[0].contains("characters left out"), "{}", shown[0]);
    assert!(shown[1].len() > 40_000 && shown[2].len() > 40_000, "the newer ones stay whole");
    assert_eq!(seen[4].messages[0], seen[3].messages[0], "and so does the task");
    assert_eq!(breaker.reach().limit(), Some(90_000));

    let bad = book.bad.lock().unwrap();
    assert_eq!((bad.len(), bad[0].0.as_slice(), bad[0].1), (1, [BadKind::Cut].as_slice(), Resolution::Retry));
    let stored = book.messages.lock().unwrap();
    let kept = stored.iter().filter(|(_, m)| matches!(m, ChatMessage::Tool { content, .. } if content.len() > 40_000));
    assert_eq!(kept.count(), 3, "the conversation itself loses nothing");
    assert!(!format!("{stored:?}").contains("summary.md"), "the answer to half a prompt is thrown away");
}

#[tokio::test(start_paused = true)]
async fn what_one_session_learned_of_a_route_holds_for_the_next() {
    let answers = vec![read(1), read(2), given(25_000, read(3)), given(26_000, finish("c4"))];
    let p = Script::new("driftwood", answers);
    let main = route(&p, "qwen", 500_000);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 40_000, Saved::new("task")).await;
    assert_eq!(ended, Ended::Finished);
    assert!(book.bad.lock().unwrap().is_empty(), "no turn is lost to a limit that is known");
    let last = p.seen().pop().unwrap();
    assert!(results(&last)[0].contains("characters left out"));
    assert!(book.checkpoints.lock().unwrap().is_empty(), "shortening is enough");
}

#[tokio::test(start_paused = true)]
async fn a_task_longer_than_a_route_gives_whole_goes_to_one_that_does() {
    let short = Script::new("driftwood", vec![]);
    let long = Script::new("control", vec![given(33_000, finish("c1"))]);
    let main = named(&short, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: vec![named(&long, "deepseek", 200_000, true)] };
    let (ended, _) = run_reading(routes, 0, Saved::new("t".repeat(130_000))).await;
    assert_eq!(ended, Ended::Finished);
    assert_eq!((short.seen().len(), long.seen().len()), (0, 1));

    // With no such route it says why instead of asking a model that would not see the task.
    let short = Script::new("driftwood", vec![]);
    let main = named(&short, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 0, Saved::new("t".repeat(130_000))).await;
    assert!(matches!(ended, Ended::Parked { .. }), "{ended:?}");
    assert!(short.seen().is_empty());
    assert_eq!(book.bad.lock().unwrap()[0].0[0], BadKind::Overflow);
}

/// A turn in which the agent says a little, too short to be cut, and reads a file.
fn said(n: usize) -> Answer {
    let Answer::Stream(mut events) = read(n) else { panic!("a stream") };
    events.insert(0, Ok(StreamEvent::TextDelta { text: "w".repeat(560) }));
    Answer::Stream(events)
}

fn answers_in(req: &ChatRequest) -> usize {
    req.messages.iter().filter(|m| matches!(m, ChatMessage::Assistant { .. })).count()
}

#[tokio::test(start_paused = true)]
async fn a_session_whose_own_turns_fill_a_short_route_compacts_to_what_it_takes() {
    // The task leaves 30,000 of 90,000. After 11 turns what the agent says fills a quarter of
    // that, and leaving out results does not help.
    let mut answers: Vec<Answer> = (0..11).map(said).collect();
    answers.push(Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: files. Done: read some.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]));
    answers.push(finish("c99"));
    let p = Script::new("driftwood", answers);
    let other = Script::new("other", vec![]);
    let main = named(&p, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    // The fallback takes far more, but no turn starts there: its size says nothing here.
    let fallback = Some(named(&other, "qwen-4", 500_000, true));
    let routes = Routes { main, fallback, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 8_000, Saved::new("t".repeat(60_000))).await;
    assert_eq!(ended, Ended::Finished);
    assert!(book.bad.lock().unwrap().is_empty());
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    let last = p.seen().pop().unwrap();
    assert!((2..=4).contains(&answers_in(&last)), "about a tenth of the room: {}", answers_in(&last));
    assert!(results(&last).iter().all(|r| r.len() > 8_000), "with their results, as there is room for them");
}

#[tokio::test(start_paused = true)]
async fn a_session_with_a_long_task_makes_room_instead_of_ending() {
    // The task takes nearly all of what the route gives whole. Three turns are little beside that
    // limit, but more than half of what the task leaves of it.
    let summary = Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: files. Done: f0.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]);
    let mut answers: Vec<Answer> = (0..3).map(said).collect();
    answers.extend([summary, finish("c9")]);
    let p = Script::new("driftwood", answers);
    let main = named(&p, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 1_000, Saved::new("t".repeat(85_500))).await;
    assert_eq!(ended, Ended::Finished);
    assert!(book.bad.lock().unwrap().is_empty(), "no request was too long to send");
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    assert_eq!(answers_in(&p.seen().pop().unwrap()), 1, "the last turn stays");
}

#[tokio::test(start_paused = true)]
async fn a_summary_of_turns_the_model_was_not_given_is_written_again_from_fewer() {
    let summary = |text: &str| {
        Answer::Stream(vec![
            Ok(StreamEvent::TextDelta { text: text.into() }),
            Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
        ])
    };
    let answers = vec![
        given(5_000, summary("I have read the attached file.")),
        given(25_000, summary("Goal: tests. Done: read them.")),
        given(20_000, finish("c99")),
    ];
    let p = Script::new("driftwood", answers);
    let mut saved = Saved::new("task");
    for turn in 0..90u64 {
        let id = format!("c{turn}");
        let arguments = json!({"path": format!("f{turn}")}).to_string();
        let tool_calls = vec![ToolCall { id: id.clone(), name: "read".into(), arguments }];
        saved.messages.push((2 * turn + 1, ChatMessage::Assistant { reasoning: None, text: None, tool_calls }));
        saved.messages.push((2 * turn + 2, ChatMessage::tool_text(id, "x".repeat(7_000))));
    }
    let routes = Routes { main: route(&p, "qwen", 170_000), fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 7_000, saved).await;
    assert_eq!(ended, Ended::Finished);
    let checkpoints = book.checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 1);
    assert!(checkpoints[0].1.contains("Goal: tests"), "{}", checkpoints[0].1);
    let seen = p.seen();
    let asked: Vec<usize> =
        seen.iter().filter(|r| r.tools.is_empty()).map(|r| serde_json::to_string(&r.messages).unwrap().len()).collect();
    assert!(asked.len() == 2 && asked[0] > 95_000 && asked[1] < 90_000, "{asked:?}");
}

#[tokio::test(start_paused = true)]
async fn a_clean_turn_resets_the_lazy_streak() {
    let p = Script::new(
        "driftwood",
        vec![
            lazy(),
            one("c1", "read", json!({"path": "a"})),
            lazy(),
            one("c2", "read", json!({"path": "a"})),
            one("c3", "read", json!({"path": "a"})),
            lazy(),
            one("c4", "read", json!({"path": "a"})),
            lazy(),
            one("c5", "read", json!({"path": "a"})),
            finish("c6"),
        ],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished, "two lazy streaks of two turns do not park");
    assert_eq!(p.seen().len(), 10);
}

#[tokio::test(start_paused = true)]
async fn the_same_terminal_tool_error_repeated_parks_instead_of_looping() {
    // A spec without `finish`: each call is refused with the same terminal state error.
    let mut s = spec(&["src/**"]);
    s.tools.retain(|t| t.name != "finish");
    let attempt = || one("c1", "finish", json!({"summary": "done"}));
    let p = Script::new("driftwood", vec![attempt(), attempt(), attempt(), attempt(), attempt()]);
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
    let Ended::Parked { reason } = &r.ended else { panic!("{:?}", r.ended) };
    assert!(reason.contains("failed the same way 5 times in a row"), "{reason}");
    assert!(reason.contains("finish"), "{reason}");
    assert_eq!(p.seen().len(), 5, "the session stops at the fifth identical error instead of looping");
    assert!(r.host.names().is_empty(), "the unknown finish never reached the worker");
}

#[tokio::test(start_paused = true)]
async fn a_successful_call_resets_the_repeated_error_guard() {
    let mut s = spec(&["src/**"]);
    s.tools.retain(|t| t.name != "finish");
    s.max_turns = 10;
    let attempt = || one("c1", "finish", json!({"summary": "done"}));
    let read = || one("r1", "read", json!({"path": "src/a.py"}));
    let p = Script::new(
        "driftwood",
        vec![attempt(), attempt(), attempt(), attempt(), read(), attempt(), attempt(), attempt(), attempt(), read()],
    );
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::OutOfTurns, "a successful call between the errors breaks the streak");
    assert_eq!(p.seen().len(), 10);
    assert_eq!(r.host.names(), ["read", "read"], "the reads succeeded between the failing finish calls");
}
