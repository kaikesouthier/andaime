//! A fake DeepSeek over HTTP, and what the store has of its answers.

use crate::rig::{CONFIG, NOON};
use andaime_controller::config::{Config, Env, Prices};
use andaime_controller::run::budget::{Budget, Clock, ManualClock};
use andaime_core::{ChatRequest, Usage};
use andaime_provider::{Ceiling, EventStream, OpenAiClient, OpenAiConfig, Provider, ProviderError};
use andaime_store::Store;
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// A DeepSeek answer as it streams: a `note` call in pieces, a keep-alive, the finish, and the
/// usage-only chunk `stream_options.include_usage` asks for: 4,000 prompt tokens, 1,000 of them
/// cache hits and 3,000 misses, and 500 output tokens.
pub(super) const RECORDED: &str = include_str!("../fixtures/deepseek_note_call.sse");

/// What [`RECORDED`] reports.
pub(super) const RECORDED_USAGE: Usage =
    Usage { input_tokens: 4000, output_tokens: 500, reasoning_tokens: 0, cache_read_tokens: 1000 };

/// The fake's answer to one request.
pub(super) enum Answer {
    /// An error status, with its `Retry-After`.
    Status(u16, &'static str),
    /// A 200 with this content type and body, which then ends.
    Body(&'static str, String),
    /// A 200 whose body sends this, then nothing more without ending.
    Stall(String),
}

pub(super) fn sse(body: &str) -> Answer {
    Answer::Body("text/event-stream", body.to_owned())
}

/// The start of an answer: its first chunk, and `text`, with no finish reason.
pub(super) fn partial(text: &str) -> String {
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
pub(super) struct Fake {
    base_url: String,
    /// Requests received so far.
    seen: watch::Receiver<usize>,
}

impl Fake {
    pub(super) async fn start(answers: Vec<Answer>) -> Self {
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
    pub(super) fn config(&self) -> Config {
        Config::parse(&CONFIG.replacen("http://127.0.0.1:9", &self.base_url, 1)).unwrap()
    }

    /// The real client of DeepSeek at this fake, recording every request it sends.
    pub(super) fn client(&self) -> Arc<Recorder> {
        let client = OpenAiClient::new(OpenAiConfig::new("deepseek", self.base_url.clone())).unwrap();
        Arc::new(Recorder { client, sent: Mutex::new(Vec::new()) })
    }

    pub(super) async fn wait_for(&mut self, requests: usize) {
        tokio::time::timeout(Duration::from_secs(30), self.seen.wait_for(|n| *n >= requests))
            .await
            .expect("the fake never got the request")
            .unwrap();
    }
}

/// The real client, keeping each request it sends: the ceilings come from them.
pub(super) struct Recorder {
    client: OpenAiClient,
    sent: Mutex<Vec<ChatRequest>>,
}

impl Recorder {
    pub(super) fn ceiling(&self, attempt: usize) -> Ceiling {
        Ceiling::of(&self.sent.lock().unwrap()[attempt])
    }

    pub(super) fn attempts(&self) -> usize {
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
pub(super) async fn loaded(config: &Config) -> (tempfile::TempDir, Store, Arc<Budget>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let clock = ManualClock::new(NOON) as Arc<dyn Clock>;
    let budget = Budget::load(config, &Env::default(), store.clone(), clock).await.unwrap();
    (dir, store, budget)
}

pub(super) fn prices(config: &Config) -> Prices {
    config.providers["deepseek"].prices.unwrap()
}

/// Today's (provider, role, requests, input, cached, output) rows, as stored.
pub(super) async fn rows(store: &Store) -> Vec<(String, String, u64, u64, u64, u64)> {
    let by_role = store.usage_by_role_on("2026-12-18").await.unwrap();
    let totals = store.usage_on("2026-12-18").await.unwrap();
    for t in &totals {
        let mine = by_role.iter().filter(|r| r.provider == t.provider && r.model == t.model);
        let sum = mine.fold((0, 0, 0, 0), |(n, i, o, c), r| (n + r.requests, i + r.input, o + r.output, c + r.cached));
        assert_eq!(sum, (t.requests, t.input, t.output, t.cached), "the rows per role add up to {}", t.provider);
    }
    by_role.into_iter().map(|r| (r.provider, r.role, r.requests, r.input, r.cached, r.output)).collect()
}
