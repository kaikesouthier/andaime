//! A run with agents to move and to add: a scripted provider, a fake worker link, and its settings.

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::pool::{POOL_EVENT_KIND, ScaleOutcome};
use andaime_controller::run::scale::PoolSettings;
use andaime_controller::run::{
    Capacity, Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, SpendState, Unavailable,
};
use andaime_controller::sandbox::{DEFAULT_IMAGE, NetProfile, SandboxPlan};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_proto::{Sandbox, SandboxCaps};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{NewExec, NewTask, Store, TaskData};
use async_trait::async_trait;
use futures::stream::BoxStream;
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
}

impl Script {
    pub(super) fn finishes(n: usize) -> Arc<Self> {
        let mut answers = VecDeque::new();
        for i in 0..n {
            answers.push_back(call(
                &format!("c{i}"),
                "finish",
                json!({"summary": "Done", "done": "work", "confidence": "high", "tests": "1 passed, 0 failed"}),
            ));
        }
        Arc::new(Self { answers: Mutex::new(answers) })
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "driftwood"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let events = self.answers.lock().unwrap().pop_front().expect("the script ran out");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn call(id: &str, name: &str, args: Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

#[derive(Default)]
pub(super) struct TestModels {
    provider: Mutex<Option<Arc<Script>>>,
    usage: Mutex<Vec<(String, String, Usage)>>,
    capacity: Mutex<Option<Capacity>>,
}

impl TestModels {
    pub(super) fn with(script: &Arc<Script>) -> Arc<Self> {
        Arc::new(Self {
            provider: Mutex::new(Some(Arc::clone(script))),
            usage: Mutex::default(),
            capacity: Mutex::default(),
        })
    }

    pub(super) fn set_capacity(&self, capacity: Option<Capacity>) {
        *self.capacity.lock().unwrap() = capacity;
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

    fn usage(&self, _role: UsageRole, provider: &str, model: &str, _key: Option<&str>, usage: &Usage) {
        self.usage.lock().unwrap().push((provider.into(), model.into(), *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }

    fn capacity(&self, _role: ModelRole) -> Capacity {
        if let Some(capacity) = self.capacity.lock().unwrap().clone() {
            return capacity;
        }
        Capacity {
            available: self.provider.lock().unwrap().is_some(),
            spend: SpendState::Normal,
            streams: 4,
            ..Capacity::default()
        }
    }
}

// ---- a fake worker link with sandboxes ----------------------------------------------------------

pub(super) fn caps(ready: bool, egress: bool) -> SandboxCaps {
    SandboxCaps {
        ready,
        image: DEFAULT_IMAGE.into(),
        docker: if ready { "27.0".into() } else { String::new() },
        problem: None,
        egress,
        gate: egress,
        sealed: egress,
        preparing: false,
    }
}

#[derive(Default)]
pub(super) struct FakeLink {
    workers: Mutex<Vec<(String, SandboxCaps)>>,
    execs: Mutex<Vec<(NewExec, Option<Sandbox>)>>,
    removed: Mutex<Vec<(String, String)>>,
}

impl FakeLink {
    pub(super) fn new(workers: &[(&str, SandboxCaps)]) -> Arc<Self> {
        let link = Arc::new(Self::default());
        link.set(workers);
        link
    }

    pub(super) fn set(&self, workers: &[(&str, SandboxCaps)]) {
        *self.workers.lock().unwrap() = workers.iter().map(|(w, c)| ((*w).to_owned(), c.clone())).collect();
    }

    pub(super) fn execs(&self) -> Vec<(NewExec, Option<Sandbox>)> {
        self.execs.lock().unwrap().clone()
    }

    pub(super) fn removed(&self) -> Vec<(String, String)> {
        self.removed.lock().unwrap().clone()
    }
}

/// The files each fixture task branch reports as changed, matching the leases the pool tests
/// give those tasks (`T-001` -> `src/a/**`, `T-002` -> `src/b/**`, ...).
fn commit_files(branch: &str) -> Vec<&'static str> {
    match branch {
        "task/T-001" => vec!["src/a/a.py"],
        "task/T-002" => vec!["src/b/b.py"],
        "task/T-003" => vec!["src/c/c.py"],
        "task/T-004" => vec!["src/d/d.py"],
        "task/T-005" => vec!["src/e/e.py"],
        _ => Vec::new(),
    }
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        self.workers.lock().unwrap().iter().map(|(w, _)| w.clone()).collect()
    }

    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.workers.lock().unwrap().clone()
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push((exec.clone(), sandbox));
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let content = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string(),
            ("repo", "commit") => {
                // Each task branch reports the file its lease covers, so the finish check and
                // `actual_files` recording are exercised by the pool integration tests too.
                let branch = exec.input.get("branch").and_then(Value::as_str).unwrap_or_default();
                json!({"commit": "abc1234567890", "committed": true, "files": commit_files(branch)}).to_string()
            }
            ("shell", _) => "/work/T-001\n[exit code 0]".to_owned(),
            (tool, _) => format!("{tool} done"),
        };
        Ok(ToolOutput::ok(content))
    }

    async fn remove_sandbox(&self, worker: &str, agent: &str) {
        self.removed.lock().unwrap().push((worker.to_owned(), agent.to_owned()));
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

// ---- the setup ----------------------------------------------------------------------------------

pub(super) fn cluster(id: &str, role: Role, agents: u32, profile: &str) -> Cluster {
    Cluster {
        id: id.into(),
        role,
        agents,
        playbook: Playbook { name: id.into(), text: format!("Playbook for {id}.") },
        network_profile: profile.into(),
    }
}

pub(super) fn settings(clusters: Vec<Cluster>, sandbox: Option<SandboxPlan>) -> RunSettings {
    RunSettings {
        project: "linkshort".into(),
        goal: "A link shortener".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: Vec::new(),
        clusters,
        exclude_workers: Vec::new(),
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
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

pub(super) fn sandbox_plan() -> SandboxPlan {
    let mut profiles = NetProfile::built_in();
    profiles.insert("builders".into(), NetProfile::Allowlist { hosts: vec!["pypi.org".into()], web_search: false });
    profiles.insert("research".into(), NetProfile::Offline);
    SandboxPlan {
        image: DEFAULT_IMAGE.into(),
        cpus: 1.5,
        memory_mb: 2048,
        pids: 256,
        profiles,
        gate: andaime_controller::sandbox::GateSandbox::default(),
    }
}

pub(super) fn settings_pool(clusters: Vec<Cluster>, sandbox: Option<SandboxPlan>, pool: PoolSettings) -> RunSettings {
    RunSettings { pool, flow: andaime_controller::run::FlowSettings::default(), ..settings(clusters, sandbox) }
}

pub(super) fn autoscale(max_extra: u32, per_cluster: u32, step: u32) -> PoolSettings {
    PoolSettings { autoscale: true, max_extra, max_extra_per_cluster: per_cluster, step, ..PoolSettings::default() }
}

pub(super) fn autoscale_fast(max_extra: u32, per_cluster: u32, step: u32) -> PoolSettings {
    PoolSettings {
        scale_every: Duration::ZERO,
        scale_down_after: Duration::ZERO,
        ..autoscale(max_extra, per_cluster, step)
    }
}

pub(super) fn healthy(streams: u32) -> Capacity {
    Capacity {
        available: true,
        spend: SpendState::Normal,
        budgeted: false,
        streams,
        in_use: 0,
        waiting: 0,
        longest_wait_ms: 0,
    }
}

pub(super) fn up_reason(scale: &ScaleOutcome, cluster: &str) -> Option<&'static str> {
    scale.decisions.iter().find(|d| d.cluster == cluster && d.direction == "up").map(|d| d.reason)
}

pub(super) fn down_reason(scale: &ScaleOutcome, cluster: &str) -> Option<&'static str> {
    scale.decisions.iter().find(|d| d.cluster == cluster && d.direction == "down").map(|d| d.reason)
}

pub(super) async fn pool_events(store: &Store) -> Vec<(String, String)> {
    store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == POOL_EVENT_KIND)
        .map(|e| (e.title, e.detail))
        .collect()
}

pub(super) async fn ctx_on(
    dir: &std::path::Path,
    store: Store,
    models: Arc<dyn Models>,
    settings: RunSettings,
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
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    }
}

pub(super) async fn add_task(ctx: &RunCtx, cluster: &str, title: &str, files: &[&str]) -> String {
    add_task_kind(ctx, cluster, title, "build", files).await
}

pub(super) async fn add_task_kind(ctx: &RunCtx, cluster: &str, title: &str, kind: &str, files: &[&str]) -> String {
    let task = NewTask {
        key: "k".into(),
        cluster: cluster.into(),
        title: title.into(),
        kind: kind.into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: title.into(),
            done_test: "true".into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    };
    ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
}

pub(super) async fn until<F, Fut>(events: &mut broadcast::Receiver<RunEvent>, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if check().await {
                return;
            }
            if let Err(broadcast::error::RecvError::Closed) = events.recv().await {
                panic!("the events ended");
            }
        }
    })
    .await
    .expect("timed out waiting");
}

pub(super) async fn cluster_of(store: &Store, id: &str) -> (String, String) {
    let a = store.agent(id).await.unwrap().unwrap();
    (a.cluster, a.role)
}
