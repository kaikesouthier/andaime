//! Stopping a session keeps what was paid for and what was said. A stop (pause, shutdown)
//! lands at a turn boundary: an answer under way is kept with its tool results, no request
//! starts once the stop is asked, and the machine's messages waiting in the inbox are stored
//! for the next life. An abort while a compaction's summary is written leaves the turns as they
//! are, instead of replacing them with the plain digest.
//!
//! No real provider is called; nothing sleeps to wait.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value
)]

use andaime_agent::{
    Activity, Bad, Breaker, BreakerConfig, Ctl, Ended, HostCall, HostResult, Journal, JournalError, LadderConfig,
    ModelRoute, PathRules, Priority, Resolution, Role, Routes, Saved, Scheduler, Session, Spec, Ticket, ToolHost,
};
use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, ToolCall, ToolSpec, Usage, UsageRole};
use andaime_provider::{EventStream, Lane, LimitedProvider, Limiter, Limits, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// A provider whose every answer waits until its request is cancelled (a slow summarizer).
#[derive(Default)]
struct Slow {
    seen: Mutex<Vec<ChatRequest>>,
    asked: Notify,
}

#[async_trait]
impl Provider for Slow {
    fn id(&self) -> &str {
        "driftwood"
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.seen.lock().unwrap().push(req);
        self.asked.notify_one();
        Ok(Box::pin(futures::stream::once(async move {
            cancel.cancelled().await;
            Err(ProviderError::Transport("cancelled".into()))
        })))
    }
}

/// A provider whose answers come only once the test releases them.
#[derive(Default)]
struct Gated {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
    seen: Mutex<Vec<ChatRequest>>,
    asked: Notify,
    release: CancellationToken,
}

impl Gated {
    fn new(answers: Vec<Vec<Result<StreamEvent, ProviderError>>>) -> Arc<Self> {
        Arc::new(Self { answers: Mutex::new(answers.into()), ..Self::default() })
    }
}

#[async_trait]
impl Provider for Gated {
    fn id(&self) -> &str {
        "driftwood"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.seen.lock().unwrap().push(req);
        let events = self.answers.lock().unwrap().pop_front().expect("the script ran out");
        self.asked.notify_one();
        let release = self.release.clone();
        let wait = futures::stream::once(async move {
            release.cancelled().await;
        });
        Ok(Box::pin(futures::StreamExt::flat_map(wait, move |()| futures::stream::iter(events.clone()))))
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

struct Host;

#[async_trait]
impl ToolHost for Host {
    async fn call(&self, _call: HostCall<'_>) -> HostResult {
        HostResult::ok("ran")
    }
}

#[derive(Default)]
struct Book {
    messages: Mutex<Vec<(u64, ChatMessage)>>,
    checkpoints: Mutex<Vec<(u64, String)>>,
    queued: Notify,
}

#[async_trait]
impl Journal for Book {
    async fn message(&self, seq: u64, message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        self.messages.lock().unwrap().push((seq, message.clone()));
        Ok(())
    }

    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError> {
        self.checkpoints.lock().unwrap().push((first_kept, text.to_owned()));
        Ok(())
    }

    async fn bad_turns(&self, _bad: &[Bad], _resolution: Resolution) {}

    async fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    async fn activity(&self, activity: Activity<'_>) {
        if activity == Activity::Queued {
            self.queued.notify_one();
        }
    }
}

fn tool(name: &str) -> ToolSpec {
    ToolSpec { name: name.into(), description: name.into(), parameters: json!({"type": "object"}) }
}

fn ticket() -> Ticket {
    Ticket { agent: "builder-01".into(), what: "T-001".into(), priority: Priority::Normal, unblocks: 0 }
}

fn spec() -> Spec {
    Spec {
        agent: "builder-01".into(),
        session: 3,
        role: Role::Builder,
        system: "system".into(),
        tools: ["read", "write", "finish"].map(tool).to_vec(),
        parallel: ["read"].map(String::from).into_iter().collect(),
        rules: PathRules::new(Some("/work/a".into()), &[]).unwrap(),
        ladder: LadderConfig::default(),
        compact_at_pct: 60,
        max_turns: 50,
        ticket: ticket(),
    }
}

fn route(provider: Arc<dyn Provider>, scheduler: Arc<Scheduler>, context_window: u32) -> ModelRoute {
    ModelRoute {
        provider,
        model: "qwen".into(),
        scheduler,
        breaker: Arc::new(Breaker::new("driftwood", BreakerConfig::default())),
        accepts_images: true,
        context_window,
        max_tokens: 1000,
    }
}

fn session(main: ModelRoute, book: &Arc<Book>, saved: Saved) -> Session {
    Session::new(
        spec(),
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host) as Arc<dyn ToolHost>,
        Arc::clone(book) as Arc<dyn Journal>,
        saved,
    )
}

/// A stored session long enough to be compacted on its next turn: three reads of big files,
/// each with the agent's reasoning about it.
fn long_session() -> Saved {
    let mut messages = vec![(0, ChatMessage::user_text("Make the tests pass."))];
    let mut seq = 1;
    for i in 0..3 {
        messages.push((
            seq,
            ChatMessage::Assistant {
                reasoning: None,
                text: Some(format!("Decision {i}: keep the links in links.json, keyed by code.")),
                tool_calls: vec![ToolCall {
                    id: format!("c{i}"),
                    name: "read".into(),
                    arguments: format!(r#"{{"path":"f{i}"}}"#),
                }],
            },
        ));
        messages.push((seq + 1, ChatMessage::tool_text(format!("c{i}"), "x".repeat(6000))));
        seq += 2;
    }
    Saved { messages, checkpoint: None, compactions: 0 }
}

/// A pause or shutdown while a compaction's summary is being written must not store the
/// no-model fallback digest as the checkpoint: the stop is not the summarizer failing, and the
/// older turns (the agent's reasoning and decisions) would be gone for the resumed agent.
#[tokio::test(start_paused = true)]
async fn an_abort_during_compaction_does_not_replace_the_turns_with_the_fallback_digest() {
    let slow = Arc::new(Slow::default());
    let main = route(Arc::clone(&slow) as Arc<dyn Provider>, Scheduler::new("bulk", 4, Duration::from_secs(60)), 8000);
    let book = Arc::new(Book::default());
    let session = session(main, &book, long_session());
    let ctl = Ctl::default();
    let abort = ctl.abort.clone();
    let running = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    slow.asked.notified().await;
    assert!(slow.seen.lock().unwrap()[0].tools.is_empty(), "the first request is the compaction's summary");
    abort.cancel();
    assert_eq!(running.await.unwrap(), Ended::Stopped);
    let cps = book.checkpoints.lock().unwrap().clone();
    assert!(
        cps.is_empty(),
        "the stop was stored as a compaction with the fallback digest; the decisions are gone: {cps:?}"
    );
}

/// The same while the only server is out, and the summary waits for its next probe: nobody waits for that.
#[tokio::test(start_paused = true)]
async fn a_stop_while_a_summary_waits_for_a_server_that_is_out_is_heard_at_once() {
    let slow = Arc::new(Slow::default());
    let main = route(Arc::clone(&slow) as Arc<dyn Provider>, Scheduler::new("bulk", 4, Duration::from_secs(60)), 8000);
    for _ in 0..10 {
        main.breaker.record(true);
    }
    assert!(main.breaker.is_open());
    let book = Arc::new(Book::default());
    let session = session(main, &book, long_session());
    let ctl = Ctl::default();
    let stop = ctl.stop.clone();
    let running = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    let asked = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    stop.cancel();
    assert_eq!(running.await.unwrap(), Ended::Stopped);
    assert_eq!(asked.elapsed(), Duration::from_secs(1), "the stop ends the wait");
    assert!(slow.seen.lock().unwrap().is_empty() && book.checkpoints.lock().unwrap().is_empty());
}

/// A stop while an answer streams waits for it: the paid answer and its tool results are
/// stored, then the session stops before the next turn.
#[tokio::test(start_paused = true)]
async fn a_stop_during_an_answer_keeps_the_answer_and_its_results() {
    let gated = Gated::new(vec![call("c1", "read", json!({"path": "src/a.py"}))]);
    let main =
        route(Arc::clone(&gated) as Arc<dyn Provider>, Scheduler::new("bulk", 4, Duration::from_secs(60)), 50_000);
    let book = Arc::new(Book::default());
    let session = session(main, &book, Saved::new("Make the tests pass."));
    let ctl = Ctl::default();
    let stop = ctl.stop.clone();
    let running = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    gated.asked.notified().await;
    stop.cancel();
    gated.release.cancel();
    assert_eq!(running.await.unwrap(), Ended::Stopped);
    let messages = book.messages.lock().unwrap().clone();
    let seqs: Vec<u64> = messages.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, [1, 2], "the answer and its result: {messages:?}");
    assert!(matches!(&messages[0].1, ChatMessage::Assistant { tool_calls, .. } if tool_calls[0].id == "c1"));
    assert!(
        matches!(&messages[1].1, ChatMessage::Tool { call_id, content, .. } if call_id == "c1" && content == "ran")
    );
    assert_eq!(gated.seen.lock().unwrap().len(), 1, "no turn after the stop");
}

/// A stop while the session waits for a stream ends it there: no request goes out once the
/// stop was asked, so nothing paid is thrown away by the abort that may follow.
#[tokio::test(start_paused = true)]
async fn a_stop_while_waiting_for_a_stream_sends_no_request() {
    let gated = Gated::new(Vec::new());
    let scheduler = Scheduler::new("bulk", 1, Duration::from_secs(60));
    let taken = scheduler.acquire(ticket()).await;
    let main = route(Arc::clone(&gated) as Arc<dyn Provider>, Arc::clone(&scheduler), 50_000);
    let book = Arc::new(Book::default());
    let session = session(main, &book, Saved::new("Make the tests pass."));
    let ctl = Ctl::default();
    let stop = ctl.stop.clone();
    let running = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    book.queued.notified().await;
    stop.cancel();
    // Time is paused: the timeout fires only if the session waits for the stream regardless.
    let ended = tokio::time::timeout(Duration::from_secs(3600), running).await;
    assert_eq!(ended.expect("the stop did not end the wait for a stream").unwrap(), Ended::Stopped);
    assert!(gated.seen.lock().unwrap().is_empty(), "a request went out after the stop");
    assert!(book.messages.lock().unwrap().is_empty());
    drop(taken);
}

/// The same while the session has its stream and waits for the account's next start.
#[tokio::test(start_paused = true)]
async fn a_stop_while_waiting_for_a_start_sends_no_request() {
    let gated = Gated::new(Vec::new());
    let limits = Limits { max_rps: 0.1, min_rps: 0.02, ..Limits::default() };
    let limiter = Limiter::new("bulk", limits).unwrap();
    drop(limiter.acquire(Lane::Bulk, 0).await); // the next start is ten seconds away
    let limited = LimitedProvider::new(Arc::clone(&gated) as Arc<dyn Provider>, Arc::clone(&limiter), Lane::Bulk, 4);
    let scheduler = Scheduler::new("bulk", 1, Duration::from_secs(60));
    let book = Arc::new(Book::default());
    let session = session(route(Arc::new(limited), Arc::clone(&scheduler), 50_000), &book, Saved::new("Go."));
    let ctl = Ctl::default();
    let stop = ctl.stop.clone();
    let running = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    let asked = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((scheduler.snapshot().in_use, limiter.snapshot().queued_bulk), (1, 1), "a stream, but no start yet");
    stop.cancel();
    assert_eq!(running.await.unwrap(), Ended::Stopped);
    assert_eq!(asked.elapsed(), Duration::from_secs(1), "the stop ends the wait");
    assert!(gated.seen.lock().unwrap().is_empty(), "a request went out after the stop");
    assert_eq!((scheduler.snapshot().in_use, limiter.snapshot().queued_bulk), (0, 0), "both came back");
}

/// Messages from the machine waiting at a stop are stored, so the resumed session reads them.
#[tokio::test(start_paused = true)]
async fn messages_waiting_at_a_stop_are_kept_for_the_next_life() {
    let gated = Gated::new(Vec::new());
    let main =
        route(Arc::clone(&gated) as Arc<dyn Provider>, Scheduler::new("bulk", 4, Duration::from_secs(60)), 50_000);
    let book = Arc::new(Book::default());
    let session = session(main, &book, Saved::new("Make the tests pass."));
    let ctl = Ctl::default();
    ctl.stop.cancel();
    let (tx, mut rx) = mpsc::channel(4);
    tx.send("[andaime] The owner writes: use SQLite.".to_owned()).await.unwrap();
    assert_eq!(session.run(&mut rx, &ctl).await, Ended::Stopped);
    let messages = book.messages.lock().unwrap().clone();
    assert_eq!(messages, [(1, ChatMessage::user_text("[andaime] The owner writes: use SQLite."))]);
    assert!(gated.seen.lock().unwrap().is_empty());
}
