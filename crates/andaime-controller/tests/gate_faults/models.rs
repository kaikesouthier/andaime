//! A pretend model that audits from a script, and keeps what it was asked.

use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::run::{ModelRole, Models, Spend, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) type Answer = Vec<Result<StreamEvent, ProviderError>>;

struct Script {
    answers: Mutex<VecDeque<Answer>>,
    /// The last message of every request, as text.
    asked: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let last = match req.messages.last() {
            Some(ChatMessage::Tool { content, .. }) => content.clone(),
            other => format!("{other:?}"),
        };
        self.asked.lock().unwrap().push(last);
        let events = self.answers.lock().unwrap().pop_front().expect("the audit script ran out");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) fn call(id: &str, name: &str, args: &Value) -> Answer {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

pub(super) struct TestModels {
    routes: Option<Routes>,
    /// How often the audit model is still given before its budget for the day is spent.
    pub(super) left: AtomicU32,
    /// Every second `routes` call answers over budget, so the look before an attempt finds a
    /// model and the audit itself finds none.
    pub(super) fail_every_second: AtomicBool,
    route_calls: AtomicU32,
}

/// Takes one of what is `left`; false when there is none.
#[allow(deprecated, reason = "its new name, `try_update`, needs a newer Rust than this project's")]
fn take_one(left: &AtomicU32) -> bool {
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        let call = self.route_calls.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if self.fail_every_second.load(Ordering::SeqCst) && call.is_multiple_of(2) {
            return Err(Unavailable::OverBudget { provider: "control".into() });
        }
        if !take_one(&self.left) {
            return Err(Unavailable::OverBudget { provider: "control".into() });
        }
        self.routes.clone().ok_or(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) fn models(script: Option<Vec<Answer>>, asked: Arc<Mutex<Vec<String>>>) -> Arc<TestModels> {
    let routes = script.map(|answers| {
        let p: Arc<dyn Provider> = Arc::new(Script { answers: Mutex::new(answers.into()), asked });
        Routes {
            main: ModelRoute {
                provider: p,
                model: "qwen".into(),
                scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
                breaker: Arc::new(Breaker::new("bulk", BreakerConfig::default())),
                accepts_images: true,
                context_window: 100_000,
                max_tokens: 1000,
            },
            fallback: None,
            rescue: None,
            pool: Vec::new(),
        }
    });
    Arc::new(TestModels {
        routes,
        left: AtomicU32::new(u32::MAX),
        fail_every_second: AtomicBool::new(false),
        route_calls: AtomicU32::new(0),
    })
}
