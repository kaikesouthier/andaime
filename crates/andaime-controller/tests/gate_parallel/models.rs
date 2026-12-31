//! Pretend models that audit: one that approves, and one that is strict once.

use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::run::{ModelRole, Models, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;

/// A provider that waits until both concurrent audits have asked, then approves each; later
/// calls (a CAS loser's new attempt) approve at once.
pub(super) struct JointAuditProvider {
    pub(super) ready: Arc<Barrier>,
    pub(super) calls: AtomicUsize,
}

#[async_trait]
impl Provider for JointAuditProvider {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < 2 {
            self.ready.wait().await;
        }
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"decision": "approve"}).to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// An auditor that sends the first change it sees back, and approves what comes after.
#[derive(Default)]
pub(super) struct StrictOnce {
    asked: AtomicUsize,
}

#[async_trait]
impl Provider for StrictOnce {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let verdict = if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
            json!({"decision": "send_back", "reasons": ["The key is logged."]})
        } else {
            json!({"decision": "approve"})
        };
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: verdict.to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct JointAuditModels {
    routes: Routes,
}

impl Models for JointAuditModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        Ok(self.routes.clone())
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) fn joint_audit_models(ready: Arc<Barrier>) -> Arc<dyn Models> {
    audit_models(Arc::new(JointAuditProvider { ready, calls: AtomicUsize::new(0) }))
}

pub(super) fn audit_models(provider: Arc<dyn Provider>) -> Arc<dyn Models> {
    let routes = Routes {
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
    };
    Arc::new(JointAuditModels { routes })
}
