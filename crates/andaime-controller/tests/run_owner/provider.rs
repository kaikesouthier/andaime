//! A provider that answers from a script, and says what it was asked.

use crate::rig::PATIENCE;
use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::run::{ModelRole, Models, Spend, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

type Answer = Vec<Result<StreamEvent, ProviderError>>;

/// Who asks, by the tools a request offers: the plan master, the overseer or a builder.
fn asker(req: &ChatRequest) -> &'static str {
    let offers = |name: &str| req.tools.iter().any(|t| t.name == name);
    if offers("add_tasks") {
        "planner"
    } else if offers("finish_review") {
        "overseer"
    } else {
        "builder"
    }
}

/// Answers each asker's requests in order. A request with no answer scripted hangs until its
/// session is cancelled, so a turn that should not happen shows in `seen` and goes no further.
#[derive(Default)]
pub(super) struct Script {
    answers: Mutex<HashMap<&'static str, VecDeque<Answer>>>,
    seen: Mutex<Vec<(&'static str, ChatRequest)>>,
    asked: Notify,
}

impl Script {
    pub(super) fn push(&self, who: &'static str, answer: Answer) {
        self.answers.lock().unwrap().entry(who).or_default().push_back(answer);
    }

    pub(super) fn seen(&self, who: &str) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().iter().filter(|(w, _)| *w == who).map(|(_, r)| r.clone()).collect()
    }

    /// Waits until `who` has asked `n` times.
    pub(super) async fn asked(&self, who: &str, n: usize) {
        tokio::time::timeout(PATIENCE, async {
            loop {
                let next = self.asked.notified();
                if self.seen(who).len() >= n {
                    return;
                }
                next.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{who} never asked {n} times"));
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "driftwood"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let who = asker(&req);
        self.seen.lock().unwrap().push((who, req));
        self.asked.notify_waiters();
        let answer = self.answers.lock().unwrap().get_mut(who).and_then(VecDeque::pop_front);
        Ok(match answer {
            Some(events) => Box::pin(futures::stream::iter(events)),
            None => Box::pin(futures::stream::pending()),
        })
    }
}

pub(super) fn call(id: &str, name: &str, args: Value) -> Answer {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

pub(super) fn write(id: &str) -> Answer {
    call(id, "write", json!({"path": "src/links.py", "content": "LINKS = {}\n"}))
}

pub(super) fn finish(id: &str) -> Answer {
    call(
        id,
        "finish",
        json!({"summary": "Short links", "done": "store", "confidence": "high", "tests": "4 passed, 0 failed"}),
    )
}

/// The text of a message, whatever its kind.
pub(super) fn text(m: &ChatMessage) -> String {
    match m {
        ChatMessage::User { content } => content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::Image { .. } | ContentPart::Picture(_) => None,
            })
            .collect(),
        ChatMessage::Assistant { text, .. } => text.clone().unwrap_or_default(),
        ChatMessage::Tool { content, .. } => content.clone(),
    }
}

pub(super) struct TestModels(pub(super) Arc<Script>);

impl Models for TestModels {
    fn routes(&self, _role: ModelRole) -> Result<Routes, Unavailable> {
        let main = ModelRoute {
            provider: Arc::clone(&self.0) as Arc<dyn Provider>,
            model: "qwen".into(),
            scheduler: Scheduler::new("driftwood", 8, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("driftwood", BreakerConfig::default())),
            accepts_images: true,
            context_window: 50_000,
            max_tokens: 1000,
        };
        Ok(Routes { main, fallback: None, rescue: None, pool: Vec::new() })
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}
