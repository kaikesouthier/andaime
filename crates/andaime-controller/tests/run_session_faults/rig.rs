//! A run with a scripted provider and agents, and what to wait for in it.

use crate::link::FakeLink;
use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::{Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{NewTask, Store, TaskData};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

// ---- a scripted provider ------------------------------------------------------------------------

pub(super) struct Script {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
    pub(super) seen: Mutex<Vec<ChatRequest>>,
}

impl Script {
    pub(super) fn new(answers: Vec<Vec<Result<StreamEvent, ProviderError>>>) -> Arc<Self> {
        Arc::new(Self { answers: Mutex::new(answers.into()), seen: Mutex::new(Vec::new()) })
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "driftwood"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.seen.lock().unwrap().push(req);
        let events = self.answers.lock().unwrap().pop_front().expect("the script ran out");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) fn call(id: &str, name: &str, args: Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

pub(super) fn finish(id: &str) -> Vec<Result<StreamEvent, ProviderError>> {
    call(id, "finish", json!({"summary": "Short links", "done": "store", "confidence": "high", "tests": "4 passed"}))
}

struct TestModels {
    provider: Arc<Script>,
}

impl Models for TestModels {
    fn routes(&self, _role: ModelRole) -> Result<Routes, Unavailable> {
        let main = ModelRoute {
            provider: Arc::clone(&self.provider) as Arc<dyn Provider>,
            model: "qwen".into(),
            scheduler: Scheduler::new("driftwood", 4, Duration::from_secs(60)),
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

pub(super) fn models(script: &Arc<Script>) -> Arc<dyn Models> {
    Arc::new(TestModels { provider: Arc::clone(script) })
}

// ---- the setup ----------------------------------------------------------------------------------

pub(super) fn settings(agents: u32, max_turns: u32) -> RunSettings {
    RunSettings {
        project: "linkshort".into(),
        goal: "A link shortener".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: Vec::new(),
        clusters: vec![Cluster {
            id: "build".into(),
            role: Role::Builder,
            agents,
            playbook: Playbook { name: "build".into(), text: "Use the standard library.".into() },
            network_profile: "open".into(),
        }],
        exclude_workers: vec!["w-ctl".into()],
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: andaime_controller::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

pub(super) async fn ctx_on(dir: &std::path::Path, store: Store, models: Arc<dyn Models>, s: RunSettings) -> RunCtx {
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let run_id = store.current_run("linkshort").await.unwrap().id;
    let (events, _) = broadcast::channel(1024);
    RunCtx {
        store,
        hub,
        repos: Arc::new(Repos::new(dir).unwrap()),
        models,
        settings: Arc::new(s),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    }
}

pub(super) async fn add_task(ctx: &RunCtx) -> String {
    let task = NewTask {
        key: "links".into(),
        cluster: "build".into(),
        title: "Store short links".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Keep the links in a file.".into(),
            done_test: "python3 -m unittest".into(),
            files: vec!["src/**".into()],
            ..TaskData::default()
        },
    };
    ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
}

/// How long a wait may take before the test fails.
const PATIENCE: Duration = Duration::from_secs(30);

/// Waits, on run events, until `check` holds.
pub(super) async fn wait_for<F, Fut>(ctx: &RunCtx, what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut events = ctx.events.subscribe();
    tokio::time::timeout(PATIENCE, async {
        while !check().await {
            if let Err(broadcast::error::RecvError::Closed) = events.recv().await {
                panic!("the events ended");
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Waits until the link has been asked for exec `id`.
pub(super) async fn wait_arrival(link: &FakeLink, id: &str) {
    tokio::time::timeout(PATIENCE, async {
        while !link.arrivals.lock().unwrap().iter().any(|a| a == id) {
            link.arrived.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {id}"));
}

pub(super) fn all_text(req: &ChatRequest) -> String {
    let mut s = String::new();
    for m in &req.messages {
        if let ChatMessage::User { content } = m {
            for p in content {
                if let ContentPart::Text { text } = p {
                    s.push_str(text);
                    s.push('\n');
                }
            }
        }
    }
    s
}
