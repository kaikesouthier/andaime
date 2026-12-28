//! A scriptable OpenAI-compatible server: every request is recorded and answered with the next
//! scripted [`Reply`], whatever its path (tests check the path the client used).

use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, ToolSpec, Usage};
use andaime_provider::{EventStream, OpenAiClient, OpenAiConfig, Provider, ProviderError, Secret};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::json;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

/// The key the test clients send.
pub(crate) const KEY: &str = "sk-test-0123456789abcdef";

/// A DeepSeek-style answer: reasoning, text, two parallel tool calls split across chunks, a
/// keep-alive comment, a usage-only chunk and `[DONE]`.
pub(crate) const FIXTURE: &str = include_str!("../fixtures/reasoning_tool_calls.sse");

/// How a scripted body ends after its chunks.
#[derive(Clone, Debug)]
pub(crate) enum End {
    /// The body ends cleanly.
    Close,
    /// The connection stays open and nothing more comes.
    Stall,
    /// The connection stays open and only a comment comes, every 10 seconds.
    KeepAlive,
    /// The connection is cut mid-body once the test says so (after the client read what it
    /// must have received first).
    Abort(Arc<Notify>),
}

impl End {
    /// An abort and the handle that triggers it.
    pub(crate) fn abort() -> (Self, Arc<Notify>) {
        let trigger = Arc::new(Notify::new());
        (Self::Abort(Arc::clone(&trigger)), trigger)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Reply {
    Respond {
        status: u16,
        headers: Vec<(&'static str, String)>,
        chunks: Vec<Bytes>,
        end: End,
    },
    /// Never send response headers.
    Hang,
}

impl Reply {
    /// A 200 whose body is `chunks`, each written on its own.
    pub(crate) fn sse<B: Into<Bytes>>(chunks: impl IntoIterator<Item = B>, end: End) -> Self {
        let headers = vec![("content-type", "text/event-stream".to_owned())];
        Self::Respond { status: 200, headers, chunks: chunks.into_iter().map(Into::into).collect(), end }
    }

    /// A 200 with one `data:` event per payload, each written on its own.
    pub(crate) fn events(payloads: &[&str], end: End) -> Self {
        Self::sse(payloads.iter().map(|p| format!("data: {p}\n\n")), end)
    }

    /// A complete response with `status` and `body`.
    pub(crate) fn status(status: u16, body: impl Into<Bytes>) -> Self {
        Self::Respond { status, headers: Vec::new(), chunks: vec![body.into()], end: End::Close }
    }

    pub(crate) fn header(mut self, name: &'static str, value: &str) -> Self {
        if let Self::Respond { headers, .. } = &mut self {
            headers.retain(|(n, _)| *n != name);
            headers.push((name, value.to_owned()));
        }
        self
    }
}

/// A request as the server saw it.
#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    pub(crate) path: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: serde_json::Value,
}

impl Recorded {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

struct Shared {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<Recorded>>,
    /// Requests received so far.
    seen: watch::Sender<usize>,
    /// Response bodies that ended: finished, or dropped because the client went away.
    bodies_ended: watch::Sender<usize>,
}

pub(crate) struct Mock {
    /// `http://127.0.0.1:<port>/v1`
    pub(crate) base_url: String,
    shared: Arc<Shared>,
}

impl Mock {
    pub(crate) async fn start(replies: Vec<Reply>) -> Self {
        let shared = Arc::new(Shared {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
            seen: watch::Sender::new(0),
            bodies_ended: watch::Sender::new(0),
        });
        let app = axum::Router::new().fallback(handle).with_state(Arc::clone(&shared));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base_url: format!("http://{addr}/v1"), shared }
    }

    pub(crate) fn requests(&self) -> Vec<Recorded> {
        self.shared.requests.lock().unwrap().clone()
    }

    /// Waits until the server has received `n` requests.
    pub(crate) async fn wait_for_requests(&self, n: usize) {
        let mut seen = self.shared.seen.subscribe();
        within(seen.wait_for(|count| *count >= n)).await.unwrap();
    }

    /// Waits until `n` response bodies have ended (a dropped connection ends its body).
    pub(crate) async fn wait_for_bodies_ended(&self, n: usize) {
        let mut ended = self.shared.bodies_ended.subscribe();
        within(ended.wait_for(|count| *count >= n)).await.unwrap();
    }

    pub(crate) fn config(&self) -> OpenAiConfig {
        OpenAiConfig {
            api_key: Some(Secret::new(KEY)),
            idle_timeout: Duration::from_secs(30),
            ..OpenAiConfig::new("mock", self.base_url.clone())
        }
    }

    pub(crate) fn client(&self) -> OpenAiClient {
        OpenAiClient::new(self.config()).unwrap()
    }

    pub(crate) fn client_with(&self, change: impl FnOnce(&mut OpenAiConfig)) -> OpenAiClient {
        let mut config = self.config();
        change(&mut config);
        OpenAiClient::new(config).unwrap()
    }
}

/// Counts the body as ended when the server drops it.
struct BodyGuard(Arc<Shared>);

impl Drop for BodyGuard {
    fn drop(&mut self) {
        self.0.bodies_ended.send_modify(|n| *n += 1);
    }
}

async fn handle(State(shared): State<Arc<Shared>>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let body = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    shared.requests.lock().unwrap().push(Recorded { path: uri.path().to_owned(), headers, body });
    shared.seen.send_modify(|n| *n += 1);
    let reply = shared.replies.lock().unwrap().pop_front();
    let (status, headers, chunks, end) = match reply {
        None => return Response::builder().status(500).body(Body::from("mock: no scripted reply left")).unwrap(),
        Some(Reply::Hang) => return std::future::pending().await,
        Some(Reply::Respond { status, headers, chunks, end }) => (status, headers, chunks, end),
    };
    let guard = BodyGuard(Arc::clone(&shared));
    let tail: BoxStream<'static, Result<Bytes, std::io::Error>> = match end {
        End::Close => futures::stream::empty().boxed(),
        End::Stall => futures::stream::pending().boxed(),
        End::KeepAlive => futures::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Some((Ok(Bytes::from_static(b": keep-alive\n\n")), ()))
        })
        .boxed(),
        End::Abort(trigger) => futures::stream::once(async move {
            trigger.notified().await;
            Err(std::io::Error::other("mock: connection cut"))
        })
        .boxed(),
    };
    let body = futures::stream::iter(chunks.into_iter().map(Ok)).chain(tail).map(move |chunk| {
        let _alive = &guard;
        chunk
    });
    let mut response = Response::builder().status(status);
    for (name, value) in headers {
        response = response.header(name, value);
    }
    response.body(Body::from_stream(body)).unwrap()
}

/// Bounds a wait on the server, so a broken test fails instead of hanging. Not for paused-clock
/// tests: there the bound would pass in an instant.
pub(crate) async fn within<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), f).await.expect("the mock server did not get there in 10 s")
}

pub(crate) fn request() -> ChatRequest {
    ChatRequest {
        model: "test-model".into(),
        system: "You are terse.".into(),
        messages: vec![ChatMessage::user_text("Read a.txt and b.txt.")],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        }],
        max_tokens: Some(256),
        temperature: Some(0.5),
        tool_choice: andaime_core::ToolChoice::Auto,
    }
}

pub(crate) fn expect_err(result: Result<EventStream, ProviderError>) -> ProviderError {
    match result {
        Ok(_) => panic!("expected an error, got a stream"),
        Err(e) => e,
    }
}

/// Streams [`request`] through `provider` to the end.
pub(crate) async fn run(provider: &dyn Provider) -> Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError> {
    Ok(provider.stream(request(), CancellationToken::new()).await?.collect().await)
}

/// The events of a stream that must not fail.
pub(crate) fn ok_events(items: Vec<Result<StreamEvent, ProviderError>>) -> Vec<StreamEvent> {
    items.into_iter().map(|item| item.unwrap()).collect()
}

/// One chunk payload with `delta` and `finish_reason`.
pub(crate) fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    let mut chunk =
        json!({"id": "c", "object": "chat.completion.chunk", "choices": [{"index": 0, "finish_reason": finish}]});
    chunk["choices"][0]["delta"] = delta;
    chunk.to_string()
}

pub(crate) fn content(text: &str) -> String {
    chunk(json!({"content": text}), None)
}

pub(crate) fn text(text: &str) -> StreamEvent {
    StreamEvent::TextDelta { text: text.into() }
}

pub(crate) fn finish(reason: FinishReason) -> StreamEvent {
    StreamEvent::Finish { reason }
}

/// What [`FIXTURE`] decodes to.
pub(crate) fn fixture_events() -> Vec<StreamEvent> {
    vec![
        StreamEvent::ReasoningDelta { text: "The user wants ".into() },
        StreamEvent::ReasoningDelta { text: "both files: read them.".into() },
        text("Reading both files – "),
        text("one moment.\n"),
        StreamEvent::ToolCallStart { index: 0, id: "call_a".into(), name: "read".into() },
        StreamEvent::ToolCallArgsDelta { index: 0, delta: "{\"path\":".into() },
        StreamEvent::ToolCallStart { index: 1, id: "call_b".into(), name: "read".into() },
        StreamEvent::ToolCallArgsDelta { index: 1, delta: "{\"path\":\"b.txt\"}".into() },
        StreamEvent::ToolCallArgsDelta { index: 0, delta: " \"a.txt\"}".into() },
        StreamEvent::Usage {
            usage: Usage { input_tokens: 120, output_tokens: 40, reasoning_tokens: 12, cache_read_tokens: 64 },
        },
        finish(FinishReason::ToolCalls),
    ]
}

/// `text` cut into pieces of `size` bytes (UTF-8 sequences may be split).
pub(crate) fn pieces(text: &str, size: usize) -> Vec<Bytes> {
    text.as_bytes().chunks(size).map(Bytes::copy_from_slice).collect()
}
