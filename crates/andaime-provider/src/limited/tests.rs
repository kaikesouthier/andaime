//! The permit and the budget of a request, from its start to the end of its stream.

use super::*;
use crate::limiter::Limits;
use andaime_core::{ChatMessage, FinishReason};
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::time::Instant;

type Script = Vec<Result<StreamEvent, ProviderError>>;

/// Answers each call with the next scripted outcome, and records when each call came.
pub(super) struct Scripted {
    calls: Mutex<VecDeque<Result<Script, ProviderError>>>,
    times: Mutex<Vec<Instant>>,
    replaying: bool,
}

impl Scripted {
    pub(super) fn new(script: Vec<Result<Script, ProviderError>>) -> Arc<Self> {
        Self::with_reasoning(script, false)
    }

    /// A provider whose client passes assistant reasoning back when tools are offered.
    pub(super) fn with_reasoning(script: Vec<Result<Script, ProviderError>>, replaying: bool) -> Arc<Self> {
        Arc::new(Self { calls: Mutex::new(script.into()), times: Mutex::new(Vec::new()), replaying })
    }

    pub(super) fn calls(&self) -> usize {
        self.times.lock().unwrap().len()
    }

    pub(super) fn gaps(&self) -> Vec<Duration> {
        self.times.lock().unwrap().windows(2).map(|w| w[1] - w[0]).collect()
    }
}

#[async_trait]
impl Provider for Scripted {
    fn id(&self) -> &str {
        "scripted"
    }

    fn sends_reasoning(&self) -> bool {
        self.replaying
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.times.lock().unwrap().push(Instant::now());
        let events = self.calls.lock().unwrap().pop_front().expect("an unscripted call")?;
        Ok(futures::stream::iter(events).boxed())
    }
}

pub(super) fn req() -> ChatRequest {
    ChatRequest {
        model: "m".into(),
        system: "s".into(),
        messages: vec![ChatMessage::user_text("hi")],
        tools: Vec::new(),
        max_tokens: Some(100),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    }
}

pub(super) fn status(status: u16, retry_after: Option<Duration>) -> ProviderError {
    ProviderError::Status { status, message: "no".into(), retry_after }
}

pub(super) fn model_limited(retry_after: Duration) -> ProviderError {
    ProviderError::ModelLimited { status: Some(429), message: "shared usage limit".into(), retry_after }
}

pub(super) fn usage(input_tokens: u64, output_tokens: u64) -> StreamEvent {
    StreamEvent::Usage { usage: Usage { input_tokens, output_tokens, ..Usage::default() } }
}

pub(super) fn ok_turn() -> Script {
    vec![
        Ok(StreamEvent::TextDelta { text: "hi".into() }),
        Ok(usage(40, 2)),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]
}

pub(super) fn limiter(limits: Limits) -> Arc<Limiter> {
    limiter_of("scripted", limits)
}

pub(super) fn limiter_of(account: &str, limits: Limits) -> Arc<Limiter> {
    Limiter::new(account, limits).unwrap()
}

pub(super) fn fast() -> Limits {
    Limits { max_rps: 1000.0, ..Limits::default() }
}

pub(super) async fn collect(p: &LimitedProvider) -> Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError> {
    Ok(p.stream(req(), CancellationToken::new()).await?.collect().await)
}

pub(super) fn between(d: Duration, low: Duration, high: Duration) -> bool {
    d >= low && d <= high
}

#[tokio::test(start_paused = true)]
async fn an_empty_stream_is_incomplete_and_retried() {
    let inner = Scripted::new(vec![Ok(Vec::new()), Ok(ok_turn())]);
    let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 2);
    assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
    assert_eq!(inner.calls(), 2);
    let inner = Scripted::new(vec![Ok(Vec::new())]);
    let p = LimitedProvider::new(inner, limiter(Limits::default()), Lane::Bulk, 1);
    assert_eq!(collect(&p).await.unwrap_err(), ProviderError::Incomplete);
}

#[tokio::test(start_paused = true)]
async fn an_accepted_start_lets_the_rate_recover() {
    let limiter = limiter(Limits::default());
    limiter.on_rate_limited(Some(Duration::ZERO));
    assert_eq!(limiter.snapshot().rps, 1.6);
    tokio::time::sleep(Duration::from_secs(4)).await;
    let p = LimitedProvider::new(Scripted::new(vec![Ok(ok_turn())]), limiter.clone(), Lane::Bulk, 1);
    let _stream = p.stream(req(), CancellationToken::new()).await.unwrap();
    assert!((limiter.snapshot().rps - 1.8).abs() < 1e-9, "{}", limiter.snapshot().rps);
}

#[tokio::test(start_paused = true)]
async fn the_permit_is_held_until_the_stream_ends_not_finish() {
    let inner = Scripted::new(vec![Ok(ok_turn())]);
    let limiter = limiter(Limits::default());
    let p = LimitedProvider::new(inner, limiter.clone(), Lane::Control, 1);
    let mut stream = p.stream(req(), CancellationToken::new()).await.unwrap();
    assert_eq!((limiter.snapshot().in_use, limiter.snapshot().in_use_control), (1, 1));
    stream.next().await.unwrap().unwrap();
    stream.next().await.unwrap().unwrap();
    assert_eq!(limiter.snapshot().in_use, 1);
    assert!(matches!(stream.next().await, Some(Ok(StreamEvent::Finish { .. }))));
    assert_eq!(limiter.snapshot().in_use, 1, "still held at Finish: trailing events/connection close");
    assert!(stream.next().await.is_none());
    assert_eq!(limiter.snapshot().in_use, 0, "released when the stream ends");
}

#[tokio::test(start_paused = true)]
async fn the_load_reports_active_requests_and_effective_capacity() {
    let inner = Scripted::new(vec![Ok(ok_turn())]);
    let limiter = limiter(Limits { max_concurrency: 3, ..Limits::default() });
    let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
    let load = p.load();
    assert_eq!((load.in_use, load.queued, load.capacity), (0, 0, 3));
    let stream = p.stream(req(), CancellationToken::new()).await.unwrap();
    let load = p.load();
    assert_eq!((load.in_use, load.capacity), (1, 3));
    drop(stream);
    assert_eq!(p.load().in_use, 0);
}

/// Seen live: a review left its model for one with two places, for a line of eighty builders that it goes before.
#[tokio::test(start_paused = true)]
async fn the_load_counts_of_those_waiting_only_who_goes_first() {
    let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
    let p = LimitedProvider::new(Scripted::new(Vec::new()), limiter.clone(), Lane::Bulk, 1);
    let _held = limiter.acquire(Lane::Bulk, 0).await;
    let ask = |rank: u32| {
        let limiter = Arc::clone(&limiter);
        tokio::spawn(crate::at_rank(rank, async move { drop(limiter.acquire(Lane::Bulk, 0).await) }))
    };
    let waiting: Vec<_> = [2, 2, 2, 3, 0].into_iter().map(ask).collect();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(limiter.snapshot().queued_bulk, 5);
    let ahead = |rank| crate::with_rank(rank, || p.load().queued);
    assert_eq!((ahead(0), ahead(2), ahead(3)), (1, 4, 5));
    waiting.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_stream_early_settles_with_the_estimate() {
    let inner = Scripted::new(vec![Ok(ok_turn())]);
    let limiter = limiter(Limits { max_tpm: 100_000, ..Limits::default() });
    let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
    let mut stream = p.stream(req(), CancellationToken::new()).await.unwrap();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    let s = limiter.snapshot();
    assert_eq!((s.in_use, s.tokens_used), (0, estimate_tokens(&req())), "no usage seen: the estimate counts");
}

#[tokio::test(start_paused = true)]
async fn usage_corrects_the_token_budget() {
    let inner = Scripted::new(vec![Ok(ok_turn())]);
    let limiter = limiter(Limits { max_tpm: 10_000, ..Limits::default() });
    let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
    let est = estimate_tokens(&req());
    let mut stream = p.stream(req(), CancellationToken::new()).await.unwrap();
    assert!((limiter.snapshot().tpm_available - (10_000 - est) as f64).abs() < 1.0, "the estimate is reserved");
    while stream.next().await.is_some() {}
    assert!((limiter.snapshot().tpm_available - 9_958.0).abs() < 1.0, "settled at the real 42");
    assert_eq!(limiter.snapshot().tokens_used, 42);
}

/// A request with tools offered and a long stored reasoning turn.
fn reasoning_request() -> ChatRequest {
    let mut r = req();
    r.tools = vec![andaime_core::ToolSpec {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
    }];
    r.messages.push(ChatMessage::Assistant {
        reasoning: Some("r".repeat(4_000)),
        text: Some("done".into()),
        tool_calls: Vec::new(),
    });
    r
}

#[tokio::test(start_paused = true)]
async fn replayed_reasoning_is_reserved_only_when_the_route_sends_it() {
    let request = reasoning_request();
    let plain = estimate_tokens_for(&request, false);
    let replayed = estimate_tokens_for(&request, true);
    assert!(replayed > plain + 900, "stored reasoning is worth about a thousand tokens here");

    for (sends, expected) in [(false, plain), (true, replayed)] {
        let inner = Scripted::with_reasoning(vec![Ok(ok_turn())], sends);
        let limiter = limiter(Limits { max_tpm: 1_000_000, ..Limits::default() });
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
        let mut stream = p.stream(request.clone(), CancellationToken::new()).await.unwrap();
        stream.next().await.unwrap().unwrap();
        drop(stream);
        assert_eq!(
            limiter.snapshot().tokens_used,
            expected,
            "the permit is settled at the route's wire size (sends_reasoning = {sends})"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn replayed_reasoning_is_booked_in_the_ceiling_only_when_the_route_sends_it() {
    let request = reasoning_request();
    let plain = crate::Ceiling::of(&request).most();
    let replayed = crate::Ceiling::of_for(&request, true).most();
    assert!(replayed.input_tokens > plain.input_tokens + 900);
    for (sends, expected) in [(false, plain), (true, replayed)] {
        let inner = Scripted::with_reasoning(vec![Err(ProviderError::Transport("reset".into()))], sends);
        let limiter = limiter(Limits::default());
        let sink = Arc::new(Recording::default());
        let p = LimitedProvider::new(inner, limiter, Lane::Bulk, 1)
            .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
        assert!(p.stream(request.clone(), CancellationToken::new()).await.is_err());
        assert_eq!(
            sink.usages(),
            [expected],
            "a failed attempt is booked at the route's ceiling (sends_reasoning = {sends})"
        );
    }
}

#[derive(Default)]
struct Recording(Mutex<Vec<Usage>>);

impl Recording {
    fn usages(&self) -> Vec<Usage> {
        self.0.lock().unwrap().clone()
    }
}

impl UsageSink for Recording {
    fn book(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, usage: &Usage) {
        self.0.lock().unwrap().push(*usage);
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_ends_the_wait_for_a_permit() {
    let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
    let _held = limiter.acquire(Lane::Control, 0).await;
    let inner = Scripted::new(Vec::new());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
    let cancel = CancellationToken::new();
    let mut waiting = Box::pin(p.stream(req(), cancel.clone()));
    assert!(tokio::time::timeout(Duration::from_secs(5), waiting.as_mut()).await.is_err());
    assert_eq!(limiter.snapshot().queued_bulk, 1);
    cancel.cancel();
    assert_eq!(waiting.await.err(), Some(ProviderError::Cancelled));
    assert_eq!(limiter.snapshot().queued_bulk, 0, "the cancelled request left the queue");
    assert_eq!(inner.calls(), 0);
}

#[tokio::test(start_paused = true)]
async fn cancellation_ends_the_wait_between_attempts() {
    let busy =
        ProviderError::Status { status: 503, message: "busy".into(), retry_after: Some(Duration::from_secs(20)) };
    let inner = Scripted::new(vec![Err(busy)]);
    let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 3);
    let cancel = CancellationToken::new();
    let mut retrying = Box::pin(p.stream(req(), cancel.clone()));
    assert!(tokio::time::timeout(Duration::from_secs(5), retrying.as_mut()).await.is_err());
    cancel.cancel();
    assert_eq!(retrying.await.err(), Some(ProviderError::Cancelled));
    assert_eq!(inner.calls(), 1);
}

#[test]
fn debug_names_the_provider_the_account_and_the_lane() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
    let p = rt.block_on(async {
        LimitedProvider::new(Scripted::new(Vec::new()), limiter(Limits::default()), Lane::Control, 2)
    });
    let shown = format!("{p:?}");
    assert!(shown.contains("scripted") && shown.contains("Control"), "{shown}");
    assert_eq!(p.id(), "scripted");
    assert_eq!(p.limiter().account(), "scripted");
}
