//! A pretend model that audits, from a script.

use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::run::{ModelRole, Models, Spend, SpendState, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

// ---- a scripted audit model -----------------------------------------------------------------------

struct Script {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let events = self.answers.lock().unwrap().pop_front().expect("the audit script ran out");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) fn call(id: &str, name: &str, args: &Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

pub(super) struct TestModels {
    pub(super) routes: Option<Routes>,
    /// The role of each request booked.
    pub(super) used: Mutex<Vec<(UsageRole, Usage)>>,
    /// Whether DeepSeek's day is capped, so the masters run on the bulk route.
    pub(super) capped: AtomicBool,
    /// Told each time a session asks for its routes.
    pub(super) routed: Notify,
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        self.routed.notify_one();
        self.routes.clone().ok_or(Unavailable::NotConfigured(role))
    }

    fn usage(&self, role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, usage: &Usage) {
        self.used.lock().unwrap().push((role, *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        if !self.capped.load(Ordering::SeqCst) {
            return Vec::new();
        }
        vec![Spend {
            provider: "deepseek".into(),
            day: "2026-12-18".into(),
            dollars: 5.2,
            target: 2.0,
            cap: 5.0,
            balance: None,
            balance_shared: true,
            balance_floor: Some(15.0),
            state: SpendState::Capped,
        }]
    }
}

pub(super) fn models(script: Option<Vec<Vec<Result<StreamEvent, ProviderError>>>>) -> Arc<TestModels> {
    let routes = script.map(|answers| {
        let p: Arc<dyn Provider> = Arc::new(Script { answers: Mutex::new(answers.into()) });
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
    Arc::new(TestModels { routes, used: Mutex::default(), capped: AtomicBool::new(false), routed: Notify::new() })
}

// ---- the world ------------------------------------------------------------------------------------

pub(super) fn approve_after_reading() -> Vec<Vec<Result<StreamEvent, ProviderError>>> {
    vec![call("c1", "read", &json!({"path": "app.py"})), call("c2", "verdict", &json!({"decision": "approve"}))]
}
