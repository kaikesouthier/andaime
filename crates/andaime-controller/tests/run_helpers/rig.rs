//! A run with a parent task and its helpers: a scripted provider and a fake worker link.

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::{Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{HelperLimits, NewExec, NewTask, Store, TaskData};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, broadcast};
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
    call(
        id,
        "finish",
        json!({"summary": "Short links", "done": "store", "confidence": "high", "tests": "4 passed, 0 failed"}),
    )
}

#[derive(Default)]
pub(super) struct TestModels {
    provider: Mutex<Option<Arc<Script>>>,
    usage: Mutex<Vec<(UsageRole, String, String, Usage)>>,
}

impl TestModels {
    pub(super) fn with(script: &Arc<Script>) -> Arc<Self> {
        Arc::new(Self { provider: Mutex::new(Some(Arc::clone(script))), usage: Mutex::default() })
    }
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        let p = self.provider.lock().unwrap().clone().ok_or(Unavailable::NotConfigured(role))?;
        let main = ModelRoute {
            provider: p as Arc<dyn Provider>,
            model: "qwen".into(),
            scheduler: Scheduler::new("driftwood", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("driftwood", BreakerConfig::default())),
            accepts_images: true,
            context_window: 50_000,
            max_tokens: 1000,
        };
        Ok(Routes { main, fallback: None, rescue: None, pool: Vec::new() })
    }

    fn usage(&self, role: UsageRole, provider: &str, model: &str, _key: Option<&str>, usage: &Usage) {
        self.usage.lock().unwrap().push((role, provider.into(), model.into(), *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

// ---- a fake worker link -------------------------------------------------------------------------

#[derive(Default)]
pub(super) struct FakeLink {
    online: Vec<String>,
    execs: Mutex<Vec<NewExec>>,
    /// Calls of this tool wait for a permit from the test before answering.
    gate: Mutex<Option<(String, String, Arc<Semaphore>)>>,
    pub(super) arrived: Notify,
}

impl FakeLink {
    pub(super) fn new(online: &[&str]) -> Arc<Self> {
        Arc::new(Self { online: online.iter().map(|s| (*s).to_owned()).collect(), ..Self::default() })
    }

    pub(super) fn gate_tool(&self, tool: &str, needle: &str) -> Arc<Semaphore> {
        let semaphore = Arc::new(Semaphore::new(0));
        *self.gate.lock().unwrap() = Some((tool.to_owned(), needle.to_owned(), Arc::clone(&semaphore)));
        semaphore
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap()).collect()
    }

    pub(super) fn commit_execs(&self) -> Vec<NewExec> {
        self.execs
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.tool == "repo" && e.input["action"] == "commit")
            .cloned()
            .collect()
    }
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        self.online.clone()
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec.clone());
        let gate = self
            .gate
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(tool, needle, _)| tool == &exec.tool && exec.input.to_string().contains(needle.as_str()))
            .map(|(_, _, sem)| Arc::clone(sem));
        if let Some(sem) = gate {
            self.arrived.notify_one();
            tokio::select! {
                permit = sem.acquire() => {
                    if let Ok(permit) = permit {
                        permit.forget();
                    }
                }
                () = cancel.cancelled() => return Err(LinkError::Cancelled),
            }
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let content = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string(),
            ("repo", "commit") => json!({"commit": "abc1234567890", "committed": true, "files": []}).to_string(),
            ("shell", _) => format!("/work/{}\n[exit code 0]", exec.cwd.clone().unwrap_or_default()),
            (tool, _) => format!("{tool} done"),
        };
        Ok(ToolOutput::ok(content))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

// ---- the setup ----------------------------------------------------------------------------------

fn settings(helpers_enabled: bool) -> RunSettings {
    RunSettings {
        project: "linkshort".into(),
        goal: "A link shortener".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: Vec::new(),
        clusters: vec![
            Cluster {
                id: "build".into(),
                role: Role::Builder,
                agents: 2,
                playbook: Playbook { name: "build".into(), text: "Use the standard library.".into() },
                network_profile: "open".into(),
            },
            Cluster {
                id: "study".into(),
                role: Role::Researcher,
                agents: 1,
                playbook: Playbook { name: "study".into(), text: "Read and report.".into() },
                network_profile: "open".into(),
            },
        ],
        exclude_workers: vec![],
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: HelperLimits { enabled: helpers_enabled, ..HelperLimits::default() },
        critic: andaime_controller::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

pub(super) async fn ctx_on(
    dir: &std::path::Path,
    store: Store,
    models: Arc<dyn Models>,
    helpers_enabled: bool,
) -> RunCtx {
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
        settings: Arc::new(settings(helpers_enabled)),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    }
}

pub(super) fn build_task(title: &str) -> NewTask {
    NewTask {
        key: "k".into(),
        cluster: "build".into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Keep the links in a file.".into(),
            done_test: "python3 -m unittest".into(),
            files: vec!["src/**".into()],
            ..TaskData::default()
        },
    }
}

pub(super) fn research_helper(title: &str, parent: &str) -> NewTask {
    NewTask {
        key: String::new(),
        cluster: "build".into(),
        title: title.into(),
        kind: "research".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Find out the limits.".into(),
            created_by: "builder-01".into(),
            parent: Some(parent.to_owned()),
            spawn_depth: 1,
            ..TaskData::default()
        },
    }
}

pub(super) async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

pub(super) fn finish_args(done: &str) -> Value {
    json!({"summary": "Short links", "done": done, "confidence": "high", "tests": "4 passed, 0 failed"})
}
