//! Flow control inside the controller: the shared snapshot counts gate/sent-back/waiting work,
//! the feeder stays silent while a cluster's work sits in the gate and records one throttle
//! event instead of sending a planner request, the dispatcher defers build work past the gate
//! WIP cap while research still runs, and the pool does not strip agents from a gate-backed
//! cluster.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::{Dispatcher, analyze_blockers_with_limits};
use andaime_controller::run::feed::run_feeder;
use andaime_controller::run::flow::FlowLimits;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::plan::REPLAN_QUEUE;
use andaime_controller::run::pool::{ClusterDemand, PoolBalancer};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{
    Capacity, Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, SpendState, Unavailable,
};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_proto::{Sandbox, SandboxCaps};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{LeasePolicy, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

// ---- scripted provider / models ----------------------------------------------------------------

struct Script {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
}

impl Script {
    fn finishes(n: usize) -> Arc<Self> {
        let mut answers = VecDeque::new();
        for i in 0..n {
            answers.push_back(vec![
                Ok(StreamEvent::ToolCallStart { index: 0, id: format!("c{i}"), name: "finish".into() }),
                Ok(StreamEvent::ToolCallArgsDelta {
                    index: 0,
                    delta:
                        json!({"summary": "Done", "done": "work", "confidence": "high", "tests": "1 passed, 0 failed"})
                            .to_string(),
                }),
                Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
                Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
            ]);
        }
        Arc::new(Self { answers: Mutex::new(answers) })
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let events = self.answers.lock().unwrap().pop_front().expect("the script ran out");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct TestModels {
    provider: Mutex<Option<Arc<Script>>>,
}

impl TestModels {
    fn with(script: &Arc<Script>) -> Arc<Self> {
        Arc::new(Self { provider: Mutex::new(Some(Arc::clone(script))) })
    }
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        let p = self.provider.lock().unwrap().clone().ok_or(Unavailable::NotConfigured(role))?;
        let main = ModelRoute {
            provider: p as Arc<dyn Provider>,
            model: "qwen".into(),
            scheduler: Scheduler::new("scripted", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("scripted", BreakerConfig::default())),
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

    fn capacity(&self, _role: ModelRole) -> Capacity {
        Capacity { available: true, spend: SpendState::Normal, streams: 4, ..Capacity::default() }
    }
}

// ---- fake worker link ---------------------------------------------------------------------------

fn caps() -> SandboxCaps {
    SandboxCaps {
        ready: true,
        image: "img".into(),
        docker: "27.0".into(),
        problem: None,
        egress: true,
        gate: true,
        sealed: true,
        preparing: false,
    }
}

#[derive(Default)]
struct FakeLink {
    workers: Mutex<Vec<(String, SandboxCaps)>>,
}

impl FakeLink {
    fn new(workers: &[&str]) -> Arc<Self> {
        Arc::new(Self { workers: Mutex::new(workers.iter().map(|w| ((*w).to_owned(), caps())).collect()) })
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
        exec: andaime_store::NewExec,
        _sandbox: Option<Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let content = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string(),
            ("repo", "commit") => {
                json!({"commit": "abc1234567890", "committed": true, "files": ["src/a.py"]}).to_string()
            }
            _ => "/work/T-001\n[exit code 0]".to_owned(),
        };
        Ok(ToolOutput::ok(content))
    }

    async fn remove_sandbox(&self, _worker: &str, _agent: &str) {}

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

// ---- setup --------------------------------------------------------------------------------------

fn cluster(id: &str, role: Role, agents: u32) -> Cluster {
    Cluster {
        id: id.into(),
        role,
        agents,
        playbook: Playbook { name: id.into(), text: format!("Playbook for {id}.") },
        network_profile: "direct".into(),
    }
}

fn settings(clusters: Vec<Cluster>) -> RunSettings {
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
        lease_policy: LeasePolicy::Legacy,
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
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

async fn ctx_on(
    dir: &Path,
    store: Store,
    script: &Arc<Script>,
    settings: RunSettings,
) -> (RunCtx, Arc<dyn WorkerLink>, Supervisor) {
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let run_id = store.current_run("linkshort").await.unwrap().id;
    let (events, _) = broadcast::channel(1024);
    let models = TestModels::with(script) as Arc<dyn Models>;
    let ctx = RunCtx {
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
    };
    let link: Arc<dyn WorkerLink> = FakeLink::new(&["w-1"]);
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    (ctx, link, supervisor)
}

async fn add_task(ctx: &RunCtx, cluster: &str, title: &str, kind: &str, files: &[&str]) -> String {
    let task = NewTask {
        key: "k".into(),
        cluster: cluster.into(),
        title: title.into(),
        kind: kind.into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: title.into(),
            done_test: if kind == "build" { "true".into() } else { String::new() },
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    };
    ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
}

async fn until_event<F>(store: &Store, what: &str, mut found: F)
where
    F: FnMut(&andaime_store::EventRow) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store.recent_events(50).await.unwrap().iter().any(&mut found) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn demand_of(snapshot: &[ClusterDemand], cluster: &str) -> ClusterDemand {
    snapshot.iter().find(|d| d.cluster == cluster).unwrap_or_else(|| panic!("no demand for {cluster}")).clone()
}

// ---- tests --------------------------------------------------------------------------------------

#[tokio::test]
async fn feeder_is_silent_on_gate_work_throttles_once_and_dispatch_resumes_after_drain() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(6);
    let cfg = settings(vec![cluster("build", Role::Builder, 20), cluster("idle", Role::Builder, 2)]);
    let (ctx, link, supervisor) = ctx_on(dir.path(), store.clone(), &script, cfg).await;

    // Twenty build tasks finished into the gate: build has no runnable work but real in-flight
    // work, and the gate queue is saturated (20 >= queue limit 2).
    let mut gated = Vec::new();
    for i in 0..20 {
        let id = add_task(&ctx, "build", &format!("Gated {i}"), "build", &[&format!("src/g{i}.rs")]).await;
        store.set_task_state(&id, TaskState::Gate, None).await.unwrap();
        gated.push(id);
    }

    // Drive the feeder: it must not send a planner request, while the empty `idle` cluster gets
    // one `Planning paused` note because the gate is saturated.
    let (tx, mut rx) = mpsc::channel(REPLAN_QUEUE);
    let feeder = tokio::spawn(run_feeder(ctx.clone(), supervisor.clone(), tx));
    until_event(&store, "the feeder throttle note", |e| e.title.contains("Planning paused for idle")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rx.try_recv().is_err(), "no planner request while build's work is in the gate");
    let paused: Vec<_> = store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.title.contains("Planning paused for idle"))
        .collect();
    assert_eq!(paused.len(), 1, "one throttle event for the episode: {paused:?}");
    assert!(
        paused[0].detail.contains("gate queue 20/2") || paused[0].detail.contains("gate WIP 20/3"),
        "{}",
        paused[0].detail
    );

    // Dispatch has nothing to hand out while the gate holds the WIP; agents stay idle.
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link), supervisor.clone());
    assert!(dispatcher.pass().await.unwrap().is_empty(), "gate WIP is full");

    // Drain the gate and add ready work: dispatch resumes without a second planner ask.
    for id in &gated {
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    let a = add_task(&ctx, "build", "Ready A", "build", &["src/a.rs"]).await;
    let b = add_task(&ctx, "build", "Ready B", "build", &["src/b.rs"]).await;
    let given = dispatcher.pass().await.unwrap();
    let tasks: HashSet<&str> = given.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(tasks, HashSet::from([a.as_str(), b.as_str()]), "dispatch resumed: {given:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rx.try_recv().is_err(), "no extra planner ask after the drain");

    ctx.shutdown.cancel();
    feeder.await.unwrap();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn dispatch_defers_build_tasks_past_gate_wip_limit_and_runs_research() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(6);
    let mut cfg = settings(vec![cluster("build", Role::Builder, 6), cluster("research", Role::Researcher, 1)]);
    cfg.flow.gate_wip_limit = 3;
    let (ctx, link, supervisor) = ctx_on(dir.path(), store.clone(), &script, cfg).await;

    let mut builds = Vec::new();
    for i in 0..5 {
        builds.push(add_task(&ctx, "build", &format!("Build {i}"), "build", &[&format!("src/b{i}.rs")]).await);
    }
    let research = add_task(&ctx, "research", "Research 0", "research", &[]).await;

    // The limit is 3 build tasks in Running+Gate+SentBack; 5 ready build tasks give
    // 3 runnable + 2 deferred, while research is never deferred.
    let tasks = store.tasks(ctx.run_id).await.unwrap();
    let agents = store.agents(ctx.run_id).await.unwrap();
    let online: HashSet<String> = ["w-1".to_owned()].into_iter().collect();
    let summary = analyze_blockers_with_limits(
        &tasks,
        &agents,
        &online,
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &FlowLimits::default(),
    );
    assert_eq!(summary.runnable, 4, "3 builds + research: {}", summary.compact());
    assert_eq!(summary.gate_wip, 2, "{}", summary.compact());
    assert_eq!(summary.queue, 6);

    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 4, "three build tasks and the research task: {given:?}");
    let given_ids: HashSet<&str> = given.iter().map(|p| p.task.as_str()).collect();
    assert!(given_ids.contains(research.as_str()), "research is exempt from the gate WIP cap");
    let picked_builds = builds.iter().filter(|id| given_ids.contains(id.as_str())).count();
    assert_eq!(picked_builds, 3, "exactly the gate WIP limit of build tasks was dispatched: {given:?}");
    let left: Vec<&String> = builds.iter().filter(|id| !given_ids.contains(id.as_str())).collect();
    assert_eq!(left.len(), 2);
    for id in left {
        assert_eq!(
            store.task(id).await.unwrap().unwrap().state,
            TaskState::Ready,
            "{id} stays ready, holding no lease"
        );
    }

    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn pool_snapshot_counts_gate_work_and_does_not_strip_a_gate_backed_cluster() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(4);
    let cfg = settings(vec![cluster("build", Role::Builder, 2), cluster("research", Role::Researcher, 2)]);
    let (ctx, _link, supervisor) = ctx_on(dir.path(), store.clone(), &script, cfg).await;

    // Build: one task in the gate, one sent back to builder-01 (pinning its idle agent), one
    // waiting on the gated task and one ready task blocked by the gate holder's lease.
    let gated = add_task(&ctx, "build", "Gated", "build", &["src/a.rs"]).await;
    store.set_task_state(&gated, TaskState::Gate, None).await.unwrap();
    let back = add_task(&ctx, "build", "Sent back", "build", &["src/back.rs"]).await;
    store.set_task_state(&back, TaskState::SentBack, Some(Some("builder-01"))).await.unwrap();
    let waiting = NewTask {
        key: "w".into(),
        cluster: "build".into(),
        title: "Waits on gate".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: vec![gated.clone()],
        data: TaskData {
            description: "Waits on gate".into(),
            done_test: "true".into(),
            files: vec!["src/wait.rs".into()],
            ..TaskData::default()
        },
    };
    store.add_tasks(ctx.run_id, vec![waiting]).await.unwrap().unwrap();
    add_task(&ctx, "build", "Blocked by gate lease", "build", &["src/a.rs"]).await;
    // Research: three ready tasks with two idle researchers, so research looks short one agent.
    for i in 0..3 {
        add_task(&ctx, "research", &format!("Research {i}"), "research", &[]).await;
    }

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let snapshot = balancer.snapshot().await.unwrap();
    let build = demand_of(&snapshot.clusters, "build");
    assert_eq!(build.gate, 1);
    assert_eq!(build.sent_back, 1);
    assert_eq!(build.waiting, 1);
    assert_eq!(build.waiting_soon, 1, "its unfinished dependency is in the gate");
    assert_eq!(build.ready, 1);
    assert_eq!(build.blocked, 1, "the ready task overlaps the gate holder's lease");
    assert_eq!(build.runnable, 0);
    assert_eq!(build.idle, 2);
    assert_eq!(build.idle_pinned, 1, "builder-01 owns the sent-back task");
    assert_eq!(build.movable, 1);
    assert_eq!(build.gate_bound, 4, "all four open build tasks are gate-bound");
    let research = demand_of(&snapshot.clusters, "research");
    assert_eq!((research.runnable, research.idle), (3, 2));

    // The old formula would move builder-02 to research (build had 0 runnable); the gate-aware
    // reservation keeps it because the cluster has gate, sent-back and waiting work.
    let outcome = balancer.pass().await.unwrap();
    assert!(outcome.moves.is_empty(), "a gate-backed cluster is not stripped: {:?}", outcome.moves);
    let pooled = demand_of(&outcome.snapshot.clusters, "build");
    assert_eq!((pooled.idle, pooled.movable), (2, 1));

    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}
