//! A pretend model that audits, from a script.

use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::run::{ModelRole, Models, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) type Answer = Vec<Result<StreamEvent, ProviderError>>;

struct Script {
    answers: Mutex<VecDeque<Answer>>,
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

pub(super) fn call(id: &str, name: &str, args: &Value) -> Answer {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

struct TestModels {
    routes: Option<Routes>,
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        self.routes.clone().ok_or(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) fn models(audit: Option<Vec<Answer>>) -> Arc<dyn Models> {
    let routes = audit.map(|answers| {
        let provider: Arc<dyn Provider> = Arc::new(Script { answers: Mutex::new(answers.into()) });
        Routes {
            main: ModelRoute {
                provider,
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
    Arc::new(TestModels { routes })
}
