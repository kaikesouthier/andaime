//! The elastic worker pool inside the controller: idle agents of an exhausted cluster move to a
//! cluster with ready work, never disturbing held or busy agents, respecting sandbox capability
//! and worker placement, keeping the configured total, and cooling down between rebalances.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::pool::{POOL_EVENT_KIND, PoolBalancer, ScaleOutcome};
use andaime_controller::run::scale::PoolSettings;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{
    Capacity, Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, SpendState, Unavailable,
};
use andaime_controller::sandbox::{DEFAULT_IMAGE, NetProfile, SandboxPlan};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_proto::{EgressProfile, Network, Sandbox, SandboxCaps};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{
    AgentOrigin, AgentState, Level, NewExec, NewTask, POOL_RETIRED_REASON, Store, TaskData, TaskState,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

// ---- a scripted provider ------------------------------------------------------------------------

struct Script {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
}

impl Script {
    fn finishes(n: usize) -> Arc<Self> {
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
struct TestModels {
    provider: Mutex<Option<Arc<Script>>>,
    usage: Mutex<Vec<(String, String, Usage)>>,
    capacity: Mutex<Option<Capacity>>,
}

impl TestModels {
    fn with(script: &Arc<Script>) -> Arc<Self> {
        Arc::new(Self {
            provider: Mutex::new(Some(Arc::clone(script))),
            usage: Mutex::default(),
            capacity: Mutex::default(),
        })
    }

    fn set_capacity(&self, capacity: Option<Capacity>) {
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

    fn usage(&self, _role: UsageRole, provider: &str, model: &str, usage: &Usage) {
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

fn caps(ready: bool, egress: bool) -> SandboxCaps {
    SandboxCaps {
        ready,
        image: DEFAULT_IMAGE.into(),
        docker: if ready { "27.0".into() } else { String::new() },
        problem: None,
        egress,
        gate: egress,
        preparing: false,
    }
}

#[derive(Default)]
struct FakeLink {
    workers: Mutex<Vec<(String, SandboxCaps)>>,
    execs: Mutex<Vec<(NewExec, Option<Sandbox>)>>,
    removed: Mutex<Vec<(String, String)>>,
}

impl FakeLink {
    fn new(workers: &[(&str, SandboxCaps)]) -> Arc<Self> {
        let link = Arc::new(Self::default());
        link.set(workers);
        link
    }

    fn set(&self, workers: &[(&str, SandboxCaps)]) {
        *self.workers.lock().unwrap() = workers.iter().map(|(w, c)| ((*w).to_owned(), c.clone())).collect();
    }

    fn execs(&self) -> Vec<(NewExec, Option<Sandbox>)> {
        self.execs.lock().unwrap().clone()
    }

    fn removed(&self) -> Vec<(String, String)> {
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

fn cluster(id: &str, role: Role, agents: u32, profile: &str) -> Cluster {
    Cluster {
        id: id.into(),
        role,
        agents,
        playbook: Playbook { name: id.into(), text: format!("Playbook for {id}.") },
        network_profile: profile.into(),
    }
}

fn settings(clusters: Vec<Cluster>, sandbox: Option<SandboxPlan>) -> RunSettings {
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
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

fn sandbox_plan() -> SandboxPlan {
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

fn settings_pool(clusters: Vec<Cluster>, sandbox: Option<SandboxPlan>, pool: PoolSettings) -> RunSettings {
    RunSettings { pool, flow: andaime_controller::run::FlowSettings::default(), ..settings(clusters, sandbox) }
}

fn autoscale(max_extra: u32, per_cluster: u32, step: u32) -> PoolSettings {
    PoolSettings { autoscale: true, max_extra, max_extra_per_cluster: per_cluster, step, ..PoolSettings::default() }
}

fn autoscale_fast(max_extra: u32, per_cluster: u32, step: u32) -> PoolSettings {
    PoolSettings {
        scale_every: Duration::ZERO,
        scale_down_after: Duration::ZERO,
        ..autoscale(max_extra, per_cluster, step)
    }
}

fn healthy(streams: u32) -> Capacity {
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

fn up_reason(scale: &ScaleOutcome, cluster: &str) -> Option<&'static str> {
    scale.decisions.iter().find(|d| d.cluster == cluster && d.direction == "up").map(|d| d.reason)
}

fn down_reason(scale: &ScaleOutcome, cluster: &str) -> Option<&'static str> {
    scale.decisions.iter().find(|d| d.cluster == cluster && d.direction == "down").map(|d| d.reason)
}

async fn pool_events(store: &Store) -> Vec<(String, String)> {
    store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == POOL_EVENT_KIND)
        .map(|e| (e.title, e.detail))
        .collect()
}

async fn ctx_on(dir: &std::path::Path, store: Store, models: Arc<dyn Models>, settings: RunSettings) -> RunCtx {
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

async fn add_task(ctx: &RunCtx, cluster: &str, title: &str, files: &[&str]) -> String {
    add_task_kind(ctx, cluster, title, "build", files).await
}

async fn add_task_kind(ctx: &RunCtx, cluster: &str, title: &str, kind: &str, files: &[&str]) -> String {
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

async fn until<F, Fut>(events: &mut broadcast::Receiver<RunEvent>, mut check: F)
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

async fn cluster_of(store: &Store, id: &str) -> (String, String) {
    let a = store.agent(id).await.unwrap().unwrap();
    (a.cluster, a.role)
}

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test]
async fn rebalancing_moves_idle_agents_the_total_stays_fixed_and_the_new_cluster_gets_its_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    let ids = supervisor.ensure_agents().await.unwrap();
    assert_eq!(ids.len(), 3, "the configured total");
    supervisor.place().await.unwrap();
    let t1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let t2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let outcome = balancer.pass().await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "one idle researcher moves to build: {:?}", outcome.moves);
    let moved = &outcome.moves[0];
    assert_eq!((moved.from.as_str(), moved.to.as_str()), ("research", "build"));
    assert_eq!(cluster_of(&store, &moved.agent).await, ("build".to_owned(), "builder".to_owned()));
    assert_eq!(cluster_of(&store, "research-02").await.0, "research");
    let all = store.agents(ctx.run_id).await.unwrap();
    assert_eq!(all.len(), 3, "no extra agents were created");
    assert_eq!(outcome.snapshot.total_agents(), 3);
    let events = store.recent_events(20).await.unwrap();
    let pool_event = events.iter().find(|e| e.kind == POOL_EVENT_KIND).expect("a pool event");
    assert_eq!(pool_event.level, Level::Info);
    assert!(pool_event.title.starts_with("Pool rebalanced:"), "{}", pool_event.title);
    assert!(pool_event.detail.contains(&moved.agent), "{}", pool_event.detail);

    // Both build tasks are dispatched, one to the builder and one to the moved researcher.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "both build tasks got agents: {given:?}");
    let given_agents: Vec<&str> = given.iter().map(|p| p.agent.as_str()).collect();
    assert!(given_agents.contains(&"builder-01") && given_agents.contains(&moved.agent.as_str()), "{given_agents:?}");
    until(&mut events, || async {
        let a = store.task(&t1).await.unwrap().unwrap().state == TaskState::Gate;
        let b = store.task(&t2).await.unwrap().unwrap().state == TaskState::Gate;
        a && b
    })
    .await;
    assert_eq!(store.task(&t1).await.unwrap().unwrap().data.actual_files, ["src/a/a.py"]);
    assert_eq!(store.task(&t2).await.unwrap().unwrap().data.actual_files, ["src/b/b.py"]);
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn rebalancing_never_moves_paused_stopped_or_task_pinned_agents() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let settings = settings(
        vec![cluster("research", Role::Researcher, 3, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::new(TestModels::default()), settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    store.set_agent_hold("research-01", AgentState::Paused, "owner").await.unwrap();
    store.set_agent_work("research-02", Some("T-pinned"), Some("w-1")).await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let outcome = balancer.pass().await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "only research-03 is free to move: {:?}", outcome.moves);
    assert_eq!(outcome.moves[0].agent, "research-03");
    assert_eq!(outcome.moves[0].to, "build");
    assert_eq!(cluster_of(&store, "research-01").await.0, "research");
    assert_eq!(store.agent("research-01").await.unwrap().unwrap().state, AgentState::Paused);
    let pinned = store.agent("research-02").await.unwrap().unwrap();
    assert_eq!((pinned.cluster.as_str(), pinned.task_id.as_deref()), ("research", Some("T-pinned")));
    assert_eq!(cluster_of(&store, "research-03").await.0, "build");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 4, "total unchanged");

    // More build work arrives, but no research agent is free: no further moves.
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    let again = balancer.pass_at(Instant::now() + Duration::from_secs(60)).await.unwrap();
    assert!(again.moves.is_empty(), "{:?}", again.moves);
}

#[tokio::test]
async fn rebalancing_respects_worker_sandbox_capability_and_places_the_next_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings(
        vec![cluster("research", Role::Researcher, 1, "research"), cluster("build", Role::Builder, 1, "builders")],
        Some(sandbox_plan()),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-plain", caps(true, false))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    // w-plain has no egress proxy, so it cannot run the builders' allowlisted sandbox: no move.
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let none = balancer.pass().await.unwrap();
    assert!(none.moves.is_empty(), "no worker can take the target cluster's sandbox: {:?}", none.moves);
    assert_eq!(store.agent("research-01").await.unwrap().unwrap().cluster, "research");

    // A worker that can run the builders' sandbox comes: the researcher moves and is placed there.
    link.set(&[("w-plain", caps(true, false)), ("w-good", caps(true, true))]);
    supervisor.place().await.unwrap();
    let old_worker = store.agent("research-01").await.unwrap().unwrap().worker_id.expect("placed before the move");
    let outcome = balancer.pass_at(Instant::now() + Duration::from_secs(40)).await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "{:?}", outcome.moves);
    let a = store.agent("research-01").await.unwrap().unwrap();
    assert_eq!((a.cluster.as_str(), a.role.as_str(), a.worker_id.as_deref()), ("build", "builder", Some("w-good")));
    assert!(link.removed().contains(&(old_worker, "research-01".to_owned())), "{:?}", link.removed());

    // Its next session carries the target cluster's sandbox, on the fitting worker.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        rows.iter().filter(|t| t.cluster == "build").all(|t| t.state == TaskState::Gate)
    })
    .await;
    let expected = ctx.settings.agent_sandbox("research-01", "build").unwrap().unwrap();
    assert_eq!(
        expected.network,
        Network::Proxy,
        "the target cluster's allowlist profile, not the researcher's offline one"
    );
    assert_eq!(expected.egress, Some(EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] }));
    let moved_execs: Vec<_> = link.execs().into_iter().filter(|(e, _)| e.requested_by == "research-01").collect();
    assert!(!moved_execs.is_empty());
    for (exec, sandbox) in moved_execs {
        assert_eq!(exec.worker_id, "w-good");
        assert_eq!(sandbox, Some(expected.clone()), "{} ran without the target cluster's sandbox", exec.tool);
    }
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn rebalancing_cools_down_so_work_does_not_thrash_the_pool() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let settings = settings(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::new(TestModels::default()), settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let b1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let b2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap();
    assert_eq!(first.moves.len(), 1, "{:?}", first.moves);
    assert_eq!(first.moves[0].to, "build");

    // Work flips: build has no ready tasks now, research has two. Inside the cooldown nothing moves.
    store.set_task_state(&b1, TaskState::Paused, None).await.unwrap();
    store.set_task_state(&b2, TaskState::Paused, None).await.unwrap();
    add_task(&ctx, "research", "Research A", &[]).await;
    add_task(&ctx, "research", "Research B", &[]).await;
    let cooling = balancer.pass_at(t0 + Duration::from_secs(5)).await.unwrap();
    assert!(cooling.moves.is_empty(), "inside the cooldown no agent moves back: {:?}", cooling.moves);
    assert_eq!(store.agents(ctx.run_id).await.unwrap().iter().filter(|a| a.cluster == "build").count(), 2);

    // After the cooldown the excess capacity moves back, still within the same total.
    let after = balancer.pass_at(t0 + Duration::from_secs(31)).await.unwrap();
    assert_eq!(after.moves.len(), 1, "{:?}", after.moves);
    assert_eq!(after.moves[0].to, "research");
    let moved = store.agent(&after.moves[0].agent).await.unwrap().unwrap();
    assert_eq!((moved.cluster.as_str(), moved.role.as_str()), ("research", "researcher"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "total stays the configured budget");
}

// ---- dynamic pool: autoscale --------------------------------------------------------------------

#[tokio::test]
async fn autoscaling_creates_extra_agents_places_them_and_dispatches_shortage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(3);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01"]);
    supervisor.place().await.unwrap();
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-1"));
    let t1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let t2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let t3 = add_task(&ctx, "build", "Build C", &["src/c/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap();
    let scale = first.scale.as_ref().expect("a scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!((scale.created[0].agent.as_str(), scale.created[0].cluster.as_str()), ("builder-02", "build"));
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    let extra = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((extra.origin, extra.state), (AgentOrigin::Extra, AgentState::Idle));
    assert!(extra.worker_id.is_some(), "created extra is placed on a worker");
    let events = pool_events(&store).await;
    assert!(
        events.iter().any(|(title, _)| title.starts_with("Pool scaled up:") && title.contains("builder-02")),
        "{events:?}"
    );

    // Inside the scale cooldown no evaluation runs.
    let cooling = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert!(cooling.scale.is_none(), "{:?}", cooling.scale);

    // The next due pass creates the second extra, up to pool_max_extra_per_cluster.
    let second = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    let scale = second.scale.as_ref().expect("a second scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    let placed = store.agent("builder-03").await.unwrap().unwrap();
    assert_eq!(placed.origin, AgentOrigin::Extra);
    assert!(placed.worker_id.is_some(), "the second extra is placed on a worker");

    let all = store.agents(ctx.run_id).await.unwrap();
    assert_eq!(all.len(), 3, "configured floor + two extras");
    let snapshot = balancer.snapshot().await.unwrap();
    assert_eq!((snapshot.total_agents(), snapshot.active_agents(), snapshot.configured_total()), (3, 3, 1));
    let base = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((base.origin, base.state), (AgentOrigin::Configured, AgentState::Idle));

    // All three tasks are dispatched (one per agent) and finish through the gate.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 3, "{given:?}");
    until(&mut events, || async {
        let tasks = store.tasks(ctx.run_id).await.unwrap();
        [&t1, &t2, &t3].iter().all(|id| tasks.iter().any(|t| &t.id == *id && t.state == TaskState::Gate))
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_respects_provider_cap_warn_and_queue_backpressure() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let cases = [
        (Capacity { available: false, spend: SpendState::Capped, ..healthy(4) }, "provider_capped"),
        (Capacity { spend: SpendState::Warn, ..healthy(4) }, "provider_warn"),
        (Capacity { waiting: 4, ..healthy(4) }, "provider_queue"),
        (Capacity { longest_wait_ms: 60_001, ..healthy(4) }, "provider_queue"),
        (Capacity { available: false, ..healthy(4) }, "no_worker_model"),
    ];
    let before_events = pool_events(&store).await.len();
    for (i, (capacity, reason)) in cases.into_iter().enumerate() {
        models.set_capacity(Some(capacity));
        let at = t0 + Duration::from_secs((i as u64 + 1) * 30);
        let outcome = balancer.pass_at(at).await.unwrap();
        let scale = outcome.scale.as_ref().expect("a due scale evaluation");
        assert!(scale.created.is_empty(), "{reason}: {scale:?}");
        assert_eq!(up_reason(scale, "build"), Some(reason));
        assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 1, "{reason}: no row created");
        assert_eq!(pool_events(&store).await.len(), before_events, "{reason}: no event on a held pass");
    }
    // Healthy capacity: the next due pass creates the extra.
    models.set_capacity(Some(healthy(4)));
    let at = t0 + Duration::from_secs(6 * 30);
    let outcome = balancer.pass_at(at).await.unwrap();
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-02");
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_needs_an_online_fitting_worker_with_headroom() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings =
        settings_pool(vec![cluster("build", Role::Builder, 1, "builders")], Some(sandbox_plan()), autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-plain", caps(true, false))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id, None, "no worker fits the sandbox");
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let before_events = pool_events(&store).await.len();
    let held = balancer.pass_at(t0).await.unwrap();
    let scale = held.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("no_worker_headroom"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 1);
    assert_eq!(pool_events(&store).await.len(), before_events);

    // A worker that can run the builders' allowlisted sandbox comes: the next due pass creates and places the extra.
    link.set(&[("w-plain", caps(true, false)), ("w-good", caps(true, true))]);
    let created = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    let scale = created.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-02");
    let extra = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((extra.origin, extra.worker_id.as_deref()), (AgentOrigin::Extra, Some("w-good")));

    // Its session carries the cluster's sandbox on the fitting worker.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        rows.iter().filter(|t| t.cluster == "build").all(|t| t.state == TaskState::Gate)
    })
    .await;
    let expected = ctx.settings.agent_sandbox("builder-02", "build").unwrap().unwrap();
    assert_eq!(expected.network, Network::Proxy);
    assert_eq!(expected.egress, Some(EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] }));
    let extra_execs: Vec<_> = link.execs().into_iter().filter(|(e, _)| e.requested_by == "builder-02").collect();
    assert!(!extra_execs.is_empty());
    for (exec, sandbox) in extra_execs {
        assert_eq!(exec.worker_id, "w-good");
        assert_eq!(sandbox, Some(expected.clone()), "{} ran without the builders' sandbox", exec.tool);
    }
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_hysteresis_retires_only_idle_extras_and_never_configured() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    // scale_every is zero so the fake-time test is not held by the wall-clock updated_at cooldown;
    // scale_down_after still enforces the 180 s quiet hysteresis.
    let pool =
        PoolSettings { scale_every: Duration::ZERO, scale_down_after: Duration::from_secs(180), ..autoscale(2, 2, 1) };
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, pool);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
        add_task(&ctx, "build", "Build C", &["src/c/**"]).await,
    ];

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let up1 = balancer.pass_at(t0).await.unwrap();
    assert_eq!(up1.scale.unwrap().created.len(), 1);
    let up2 = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(up2.scale.unwrap().created.len(), 1);
    assert!(store.agent("builder-02").await.unwrap().unwrap().worker_id.is_some());
    assert!(store.agent("builder-03").await.unwrap().unwrap().worker_id.is_some());

    for id in &tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    // One extra is held by the owner: it is not idle and never retires.
    store.set_agent_hold("builder-03", AgentState::Paused, "The owner paused the agent.").await.unwrap();

    let q0 = t0 + Duration::from_secs(60);
    let start = balancer.pass_at(q0).await.unwrap();
    let scale = start.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.retired.is_empty(), "{scale:?}");
    assert_eq!(down_reason(scale, "build"), Some("quiet_hysteresis"));

    let early = balancer.pass_at(q0 + Duration::from_secs(30)).await.unwrap();
    let scale = early.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.retired.is_empty(), "{scale:?}");
    assert_eq!(down_reason(scale, "build"), Some("quiet_hysteresis"));

    let old_worker = store.agent("builder-02").await.unwrap().unwrap().worker_id.expect("placed before retirement");
    let due = balancer.pass_at(q0 + Duration::from_secs(180)).await.unwrap();
    let scale = due.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.retired.len(), 1, "{scale:?}");
    assert_eq!((scale.retired[0].agent.as_str(), scale.retired[0].cluster.as_str()), ("builder-02", "build"));
    let retired = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (retired.state, retired.paused_reason.as_str(), retired.worker_id.as_deref(), retired.origin),
        (AgentState::Stopped, POOL_RETIRED_REASON, None, AgentOrigin::Extra)
    );
    assert!(
        link.removed().contains(&(old_worker.clone(), "builder-02".to_owned())),
        "old sandbox ({old_worker}) removed: {:?}",
        link.removed()
    );
    let base = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((base.origin, base.state), (AgentOrigin::Configured, AgentState::Idle));
    assert!(base.worker_id.is_some());
    let held = store.agent("builder-03").await.unwrap().unwrap();
    assert_eq!(held.state, AgentState::Paused);
    assert!(held.worker_id.is_some());

    let events = pool_events(&store).await;
    assert!(
        events.iter().any(|(title, detail)| {
            title.starts_with("Pool scaled down:") && detail.contains("builder-02") && detail.contains("headroom")
        }),
        "{events:?}"
    );

    // No held extra retires while it stays paused.
    let still_held = balancer.pass_at(q0 + Duration::from_secs(210)).await.unwrap();
    assert!(still_held.scale.unwrap().retired.is_empty());

    // Once resumed idle, the remaining extra retires after a full quiet period on a due pass.
    store.set_agent_hold("builder-03", AgentState::Idle, "").await.unwrap();
    let resumed = balancer.pass_at(q0 + Duration::from_secs(240)).await.unwrap();
    assert!(resumed.scale.unwrap().retired.is_empty(), "the quiet clock restarted when the held extra resumed");
    let last = balancer.pass_at(q0 + Duration::from_secs(420)).await.unwrap();
    let scale = last.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.retired.len(), 1, "{scale:?}");
    assert_eq!(scale.retired[0].agent, "builder-03");
    assert!(store.agent("builder-03").await.unwrap().unwrap().is_retired());
    let snapshot = balancer.snapshot().await.unwrap();
    assert_eq!(snapshot.active_agents(), snapshot.configured_total());
    assert_eq!((snapshot.active_agents(), snapshot.configured_total(), snapshot.retired_extras), (1, 1, 2));
    let none = balancer.pass_at(q0 + Duration::from_secs(450)).await.unwrap();
    assert!(none.scale.unwrap().retired.is_empty());
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "rows are never deleted");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_reactivates_a_retired_extra_before_creating_a_new_row() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("build", Role::Builder, 1, "direct"), cluster("research", Role::Researcher, 1, "direct")],
        None,
        autoscale_fast(4, 4, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
        ("w-5", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let build_tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
    ];
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let t0 = Instant::now();
    let up = balancer.pass_at(t0).await.unwrap();
    assert_eq!(up.scale.unwrap().created.len(), 1);
    store.set_agent_data("builder-02", "workspaces", &json!({"T-001": "/w/agents/builder-02/T-001"})).await.unwrap();
    for id in &build_tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    let down = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(down.scale.unwrap().retired.len(), 1, "builder-02 retires");
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired());

    // New work arrives much later: the retired extra is re-activated before any new row is created.
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    add_task(&ctx, "build", "Build D", &["src/d/**"]).await;
    let rows_before = store.agents(ctx.run_id).await.unwrap().len();
    let up = balancer.pass_at(t0 + Duration::from_secs(3600)).await.unwrap();
    let scale = up.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.reactivated.len(), 1, "{scale:?}");
    assert_eq!((scale.reactivated[0].agent.as_str(), scale.reactivated[0].cluster.as_str()), ("builder-02", "build"));
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), rows_before, "no new row");
    let revived = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (revived.origin, revived.state, revived.cluster.as_str()),
        (AgentOrigin::Extra, AgentState::Idle, "build")
    );
    assert!(revived.worker_id.is_some(), "placed after re-activation");
    assert!(revived.data.get("workspaces").is_none(), "stale checkouts cleared");
    let events = pool_events(&store).await;
    assert!(
        events
            .iter()
            .any(|(title, detail)| title.starts_with("Pool scaled up:") && detail.contains("re-activated builder-02")),
        "{events:?}"
    );

    // A demand for research creates a new research id, skipping ids held by this and another run.
    let other_run = store.current_run("other").await.unwrap().id;
    let other = store.create_owner_agent(other_run, "research", "researcher", "research").await.unwrap();
    assert_eq!(other, "research-02");
    add_task_kind(&ctx, "research", "Research A", "research", &[]).await;
    add_task_kind(&ctx, "research", "Research B", "research", &[]).await;
    let research = balancer.pass_at(t0 + Duration::from_secs(3660)).await.unwrap();
    let scale = research.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!((scale.created[0].agent.as_str(), scale.created[0].cluster.as_str()), ("research-03", "research"));
    let created = store.agent("research-03").await.unwrap().unwrap();
    assert_eq!((created.origin, created.run_id), (AgentOrigin::Extra, ctx.run_id));
    let untouched = store.agent("research-02").await.unwrap().unwrap();
    assert_eq!((untouched.origin, untouched.run_id), (AgentOrigin::Owner, other_run));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_skips_a_paused_run_and_a_cluster_paused_by_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(3, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    store.set_run_paused(ctx.run_id, true).await.unwrap();
    let paused = balancer.pass_at(t0).await.unwrap();
    assert!(paused.scale.is_none(), "a paused run neither scales up nor down: {:?}", paused.scale);
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 1);
    assert!(pool_events(&store).await.is_empty());

    store.set_run_paused(ctx.run_id, false).await.unwrap();
    let resumed = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(resumed.scale.unwrap().created.len(), 1, "unpausing evaluates at once");
    assert_eq!(store.agent("builder-02").await.unwrap().unwrap().origin, AgentOrigin::Extra);

    // The owner pauses the whole cluster: no scale-up while the hold stands.
    for id in ["builder-01", "builder-02"] {
        store.set_agent_hold(id, AgentState::Paused, "The owner paused the cluster.").await.unwrap();
    }
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    let held = balancer.pass_at(t0 + Duration::from_secs(31)).await.unwrap();
    let scale = held.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("cluster_paused"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 2);

    for id in ["builder-01", "builder-02"] {
        store.set_agent_hold(id, AgentState::Idle, "").await.unwrap();
    }
    let again = balancer.pass_at(t0 + Duration::from_secs(61)).await.unwrap();
    let scale = again.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_reactivates_a_retired_extra_across_clusters_with_the_target_role() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("build", Role::Builder, 1, "direct"), cluster("research", Role::Researcher, 1, "direct")],
        None,
        autoscale_fast(3, 3, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let build_tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
    ];
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let t0 = Instant::now();
    let up = balancer.pass_at(t0).await.unwrap();
    assert_eq!(up.scale.unwrap().created.len(), 1);
    store.set_agent_data("builder-02", "workspaces", &json!({"T-001": "/w/agents/builder-02/T-001"})).await.unwrap();
    for id in &build_tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    let down = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(down.scale.unwrap().retired.len(), 1);
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired());

    // Research work arrives: the retired builder extra is re-homed with the researcher role.
    let r1 = add_task_kind(&ctx, "research", "Research A", "research", &[]).await;
    let r2 = add_task_kind(&ctx, "research", "Research B", "research", &[]).await;
    let up = balancer.pass_at(t0 + Duration::from_secs(2)).await.unwrap();
    let scale = up.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.reactivated.len(), 1, "{scale:?}");
    assert_eq!(
        (scale.reactivated[0].agent.as_str(), scale.reactivated[0].cluster.as_str()),
        ("builder-02", "research")
    );
    assert!(scale.created.is_empty(), "{scale:?}");
    let revived = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (revived.origin, revived.state, revived.cluster.as_str(), revived.role.as_str()),
        (AgentOrigin::Extra, AgentState::Idle, "research", "researcher")
    );
    assert!(revived.worker_id.is_some(), "placed on a worker");
    assert!(revived.data.get("workspaces").is_none(), "workspaces cleared on re-homing");

    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    assert!(given.iter().any(|p| p.agent == "builder-02"), "{given:?}");
    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        [&r1, &r2].iter().all(|id| rows.iter().any(|t| &t.id == *id && t.state == TaskState::Merged))
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn rebalancing_moves_before_scaling_and_scales_only_the_residual() {
    // Three build tasks: one move (the only free researcher) plus one created extra.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
        autoscale(2, 2, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
        ("w-5", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    store.set_agent_hold("research-02", AgentState::Paused, "owner").await.unwrap();
    for (title, files) in [("A", "src/a/**"), ("B", "src/b/**"), ("C", "src/c/**")] {
        add_task(&ctx, "build", &format!("Build {title}"), &[files]).await;
    }
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(60));
    let t0 = Instant::now();
    let outcome = balancer.pass_at(t0).await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "{:?}", outcome.moves);
    assert_eq!((outcome.moves[0].agent.as_str(), outcome.moves[0].to.as_str()), ("research-01", "build"));
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "the residual shortage gets one extra: {scale:?}");
    assert_eq!(scale.created[0].agent, "builder-02");
    let events = pool_events(&store).await;
    assert!(events.iter().any(|(title, _)| title.starts_with("Pool rebalanced:")), "{events:?}");
    assert!(events.iter().any(|(title, _)| title.starts_with("Pool scaled up:")), "{events:?}");

    // Two more build tasks: still inside the move cooldown no move happens, but scaling evaluates.
    add_task(&ctx, "build", "Build D", &["src/d/**"]).await;
    add_task(&ctx, "build", "Build E", &["src/e/**"]).await;
    let cooling = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    assert!(cooling.moves.is_empty(), "inside rebalance_every_secs no move: {:?}", cooling.moves);
    let scale = cooling.scale.as_ref().expect("scale still evaluates on pool_scale_every_secs");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;

    // Two build tasks: one move and no extra.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
        autoscale(2, 2, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
        ("w-5", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    store.set_agent_hold("research-02", AgentState::Paused, "owner").await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(60));
    let outcome = balancer.pass_at(Instant::now()).await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "{:?}", outcome.moves);
    let scale = outcome.scale.as_ref().expect("a scale evaluation");
    assert!(scale.created.is_empty(), "the move covers both tasks: {scale:?}");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "no extra row created");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

/// The owner lowers a cluster's number: the agents beyond it get no new work. An idle one retires
/// at the start, one with a task in the gate once the task is through. Raised again, they are back.
#[tokio::test]
async fn agents_beyond_a_lowered_number_finish_what_they_hold_and_retire() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let with = async |agents: u32| {
        let settings =
            settings_pool(vec![cluster("build", Role::Builder, agents, "direct")], None, PoolSettings::default());
        let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        (ctx, supervisor)
    };
    let row = async |id: &str| store.agent(id).await.unwrap().unwrap();

    let (ctx, _) = with(3).await;
    let task = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    store.set_task_state(&task, TaskState::Gate, Some(Some("builder-03"))).await.unwrap();

    let (ctx, supervisor) = with(1).await;
    assert_eq!(row("builder-01").await.origin, AgentOrigin::Configured);
    assert!(row("builder-02").await.is_retired(), "idle: it goes at once");
    assert_eq!(link.removed(), [("w-1".to_owned(), "builder-02".to_owned())]);
    let holder = row("builder-03").await;
    assert_eq!(
        (holder.origin, holder.state),
        (AgentOrigin::Extra, AgentState::Idle),
        "the gate may send its task back"
    );

    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    dispatcher.pass().await.unwrap();
    assert!(!row("builder-03").await.is_retired());
    store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
    dispatcher.pass().await.unwrap();
    assert!(row("builder-03").await.is_retired(), "its task is through");

    with(3).await;
    for id in ["builder-02", "builder-03"] {
        let back = row(id).await;
        assert_eq!((back.origin, back.state), (AgentOrigin::Configured, AgentState::Idle), "{id}");
        assert!(back.worker_id.is_some(), "{id} has a worker again");
    }
}

/// An idle researcher was lent to the builders. A restart in the middle of its work leaves it there,
/// with its sandbox and a builder's role: its session goes on with that role's tools. Once the task is
/// through, the next start has it back in its own cluster.
#[tokio::test]
async fn a_lent_agent_stays_with_its_task_over_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let start = async || {
        let clusters =
            vec![cluster("build", Role::Builder, 1, "direct"), cluster("research", Role::Researcher, 1, "direct")];
        let settings = settings_pool(clusters, None, PoolSettings::default());
        let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "research-01"]);
        supervisor.place().await.unwrap();
        let row = store.agent("research-01").await.unwrap().unwrap();
        (ctx, (row.cluster, row.role, row.task_id))
    };
    let builder = ("build".to_owned(), "builder".to_owned());
    let researcher = ("research".to_owned(), "researcher".to_owned());

    let (ctx, (cluster, role, _)) = start().await;
    assert_eq!((cluster, role), researcher);
    assert!(store.reassign_idle_agent("research-01", "build", "builder").await.unwrap());
    let task = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let data = store.task(&task).await.unwrap().unwrap().data;
    assert!(store.dispatch_task(&task, "research-01", "w-1", data).await.unwrap());

    let (_, (cluster, role, holds)) = start().await;
    assert_eq!(((cluster, role), holds.as_deref()), (builder, Some(task.as_str())));
    assert_eq!(link.removed(), [], "it goes on in the sandbox it has");

    store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
    store.set_agent_work("research-01", None, None).await.unwrap();
    let (_, (cluster, role, _)) = start().await;
    assert_eq!((cluster, role), researcher);
    assert_eq!(link.removed(), [("w-1".to_owned(), "research-01".to_owned())]);
}

#[tokio::test]
async fn autoscaling_keeps_extra_rows_across_a_restart_and_over_a_shrunken_cap() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let clusters = || vec![cluster("build", Role::Builder, 1, "direct")];
    let settings = settings_pool(clusters(), None, autoscale_fast(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
        add_task(&ctx, "build", "Build C", &["src/c/**"]).await,
    ];
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap();
    assert_eq!(first.scale.unwrap().created.len(), 1);
    let second = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(second.scale.unwrap().created.len(), 1);
    for id in &tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    let retire_one = balancer.pass_at(t0 + Duration::from_secs(2)).await.unwrap();
    assert_eq!(retire_one.scale.unwrap().retired.len(), 1);
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired());
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().state, AgentState::Idle);
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3);

    // Simulated restart on the same store with a shrunken cap: rows survive, no new row is created,
    // and the active extra's sandbox is not removed by ensure_agents.
    let removed_before = link.removed().len();
    let settings2 = settings_pool(clusters(), None, autoscale_fast(1, 2, 1));
    let ctx2 = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings2).await;
    let supervisor2 = Supervisor::new(ctx2.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor2.ensure_agents().await.unwrap(), ["builder-01"]);
    assert_eq!(link.removed().len(), removed_before, "ensure_agents keeps active and retired extras' sandboxes");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "no row deleted or created");
    let retired = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (retired.origin, retired.state, retired.paused_reason.as_str()),
        (AgentOrigin::Extra, AgentState::Stopped, POOL_RETIRED_REASON)
    );
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().origin, AgentOrigin::Extra);
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().origin, AgentOrigin::Configured);

    supervisor2.place().await.unwrap();
    let live_extra = store.agent("builder-03").await.unwrap().unwrap();
    assert!(live_extra.worker_id.is_some(), "active extras are re-placed after a restart");
    assert_eq!(
        store.agent("builder-02").await.unwrap().unwrap().worker_id,
        None,
        "retired extras stay stopped and unplaced"
    );

    let balancer2 = PoolBalancer::new(ctx2.clone(), supervisor2.clone(), Duration::from_secs(30));
    let down = balancer2.pass_at(t0 + Duration::from_secs(3)).await.unwrap();
    let scale = down.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.retired.len(), 1, "{scale:?}");
    assert_eq!(scale.retired[0].agent, "builder-03");
    assert!(store.agent("builder-03").await.unwrap().unwrap().is_retired());
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired(), "the retired extra stays retired");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "rows are never deleted");
    let snapshot = balancer2.snapshot().await.unwrap();
    assert_eq!((snapshot.active_agents(), snapshot.configured_total()), (1, 1));
    let none = balancer2.pass_at(t0 + Duration::from_secs(4)).await.unwrap();
    assert!(none.scale.unwrap().retired.is_empty());
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3);
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    ctx2.shutdown.cancel();
    supervisor2.stop_all().await;
}

#[tokio::test]
async fn api_created_agents_are_owner_origin_and_get_placed_by_a_dispatch_pass() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings(vec![cluster("build", Role::Builder, 1, "direct")], None);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    let id = store.create_owner_agent(ctx.run_id, "build", "builder", "builder").await.unwrap();
    assert_eq!(id, "builder-02");
    let row = store.agent(&id).await.unwrap().unwrap();
    assert_eq!((row.origin, row.worker_id, row.state), (AgentOrigin::Owner, None, AgentState::Idle));
    assert!(!store.retire_extra_agent(&id).await.unwrap(), "the pool never retires owner rows");

    let t1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let t2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    assert!(given.iter().any(|p| p.agent == id), "the dispatch pass placed and used the owner agent: {given:?}");
    let placed = store.agent(&id).await.unwrap().unwrap();
    assert!(placed.worker_id.is_some(), "the dispatch pass placed the owner agent");

    let snapshot =
        PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).snapshot().await.unwrap();
    assert_eq!((snapshot.extras, snapshot.retired_extras, snapshot.owner_agents), (0, 0, 1));

    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        [&t1, &t2].iter().all(|id| rows.iter().any(|t| &t.id == *id && t.state == TaskState::Gate))
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_accounts_for_another_runs_worker_and_provider_load() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    // Another run's agent fills w-2's only worker slot.
    let other_run = store.current_run("other").await.unwrap().id;
    let other = store.create_owner_agent(other_run, "build", "builder", "builder").await.unwrap();
    assert_eq!(other, "builder-02");
    store.set_agent_work(&other, None, Some("w-2")).await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    models.set_capacity(Some(healthy(100)));

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let t0 = Instant::now();
    let held = balancer.pass_at(t0).await.unwrap();
    let scale = held.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("no_worker_headroom"), "another run's agent occupies w-2");

    // Freeing w-2 lets the next due pass create the next global id, skipping the other run's builder-02.
    assert!(store.unplace_agent(&other).await.unwrap());
    let created = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    let scale = created.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03", "ids stay unique across runs");
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().run_id, ctx.run_id);

    // Another owner row in the other run brings all runs to the provider ceiling (2 streams x 2 agents).
    let second_other = store.create_owner_agent(other_run, "build", "builder", "builder").await.unwrap();
    assert_eq!(second_other, "builder-04");
    models.set_capacity(Some(healthy(2)));
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    let capped = balancer.pass_at(t0 + Duration::from_secs(60)).await.unwrap();
    let scale = capped.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("provider_streams"), "cross-run active agents reach the ceiling");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 2, "no row created past the provider ceiling");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn projects_growing_at_once_stay_under_one_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    // Two agents per stream: ten in all, of which the three projects have three from the start.
    models.set_capacity(Some(healthy(5)));
    let workers: Vec<String> = (1..=20).map(|n| format!("w-{n}")).collect();
    let link = FakeLink::new(&workers.iter().map(|w| (w.as_str(), caps(true, true))).collect::<Vec<_>>());
    let link = link as Arc<dyn WorkerLink>;
    let mut shared: Option<Arc<Hub>> = None;
    let mut pools = Vec::new();
    for project in ["one", "two", "three"] {
        let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale_fast(8, 8, 2));
        let mut ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        ctx.hub = Arc::clone(shared.get_or_insert_with(|| Arc::clone(&ctx.hub)));
        ctx.run_id = store.current_run(project).await.unwrap().id;
        ctx.names = andaime_controller::run::names::Names::new(format!("{project}_"));
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
        ctx.hub.attach_supervisor(supervisor.clone());
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        for n in 0..8 {
            add_task(&ctx, "build", &format!("Build {n}"), &[&format!("src/{n}/**")]).await;
        }
        let balancer =
            PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
        pools.push((ctx, supervisor, Arc::new(balancer)));
    }
    let runs: Vec<i64> = pools.iter().map(|(ctx, ..)| ctx.run_id).collect();
    for round in 0..4 {
        let passes: Vec<_> = pools
            .iter()
            .map(|(_, _, balancer)| {
                let balancer = Arc::clone(balancer);
                tokio::spawn(async move { balancer.pass().await.unwrap() })
            })
            .collect();
        for pass in passes {
            pass.await.unwrap();
        }
        let agents = store.active_worker_agents(&runs).await.unwrap();
        assert!(agents <= 10, "{agents} agents after round {round}");
    }
    assert_eq!(store.active_worker_agents(&runs).await.unwrap(), 10, "the whole room is used");
    for (ctx, supervisor, _) in pools {
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
    }
}

#[tokio::test]
async fn autoscaling_does_not_double_spend_a_shared_worker_slot_across_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("build", Role::Builder, 1, "direct"), cluster("site", Role::Builder, 1, "direct")],
        None,
        autoscale(2, 2, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    // Three one-slot workers and two configured agents leave exactly one shared free slot.
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 2);
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    add_task(&ctx, "site", "Site A", &["site/a/**"]).await;
    add_task(&ctx, "site", "Site B", &["site/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let outcome = balancer.pass_at(Instant::now()).await.unwrap();
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "both clusters share one free slot, so only one addition: {scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    assert_eq!(up_reason(scale, "site"), Some("no_worker_headroom"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "one extra row, not two");

    // The returned snapshot and the event report the post-action counts, not the pre-action view.
    assert_eq!((outcome.snapshot.active_agents(), outcome.snapshot.extras), (3, 1));
    let build = outcome.snapshot.clusters.iter().find(|c| c.cluster == "build").unwrap();
    assert_eq!((build.agents, build.extras), (2, 1));
    let events = pool_events(&store).await;
    let (_, detail) = events.iter().find(|(title, _)| title.starts_with("Pool scaled up:")).expect("a scale event");
    assert!(detail.contains("builder-03") && detail.contains("3 active agents"), "{detail}");
    assert!(detail.contains("1 active, 0 retired"), "{detail}");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn ensure_agents_keeps_owner_rows_in_configured_clusters_and_removes_unconfigured_ones() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let build_clusters = || vec![cluster("build", Role::Builder, 1, "direct")];
    let settings1 = settings(build_clusters(), None);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings1).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let owner = store.create_owner_agent(ctx.run_id, "build", "builder", "builder").await.unwrap();
    assert_eq!(owner, "builder-02");
    store.set_agent_work(&owner, None, Some("w-1")).await.unwrap();
    let before = link.removed().len();

    // A restart with the cluster still configured leaves the owner row and its sandbox alone.
    let ctx2 =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings(build_clusters(), None))
            .await;
    let supervisor2 = Supervisor::new(ctx2.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor2.ensure_agents().await.unwrap();
    assert_eq!(link.removed().len(), before, "an owner row in a configured cluster keeps its sandbox");
    let kept = store.agent(&owner).await.unwrap().unwrap();
    assert_eq!((kept.origin, kept.run_id, kept.worker_id.as_deref()), (AgentOrigin::Owner, ctx.run_id, Some("w-1")));

    // With its cluster removed from the configuration, the sandbox goes but the owner row stays.
    let ctx3 =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings(Vec::new(), None)).await;
    let supervisor3 = Supervisor::new(ctx3.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor3.ensure_agents().await.unwrap();
    assert!(
        link.removed().contains(&("w-1".to_owned(), owner.clone())),
        "an owner row of a removed cluster loses its sandbox: {:?}",
        link.removed()
    );
    let kept = store.agent(&owner).await.unwrap().unwrap();
    assert_eq!(kept.origin, AgentOrigin::Owner, "a removed cluster's owner row is neither deleted nor retired");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    ctx2.shutdown.cancel();
    supervisor2.stop_all().await;
    ctx3.shutdown.cancel();
    supervisor3.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forty_light_tasks_get_their_agents_at_once_and_only_those_that_were_added_go_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    models.set_capacity(Some(healthy(100)));
    let pool = PoolSettings { scale_down_after: Duration::from_secs(300), ..autoscale_fast(126, 126, 32) };
    let clusters = vec![
        cluster("build", Role::Builder, 1, "direct"),
        cluster("study", Role::Researcher, 1, "direct"),
        cluster("plan", Role::Researcher, 0, "direct"),
    ];
    let ctx =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings_pool(clusters, None, pool))
            .await;
    let workers: Vec<String> = (1..=12).map(|n| format!("w-{n}")).collect();
    let link = FakeLink::new(&workers.iter().map(|w| (w.as_str(), caps(true, true))).collect::<Vec<_>>());
    let link = link as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));

    // Agents of another project that wait for work are on every worker, and four of these the owner made.
    let other = store.current_run("other").await.unwrap().id;
    for worker in &workers {
        let id = store.create_owner_agent(other, "build", "builder", "builder").await.unwrap();
        store.set_agent_work(&id, None, Some(worker)).await.unwrap();
    }
    supervisor.ensure_agents().await.unwrap();
    for _ in 0..4 {
        store.create_owner_agent(ctx.run_id, "study", "researcher", "researcher").await.unwrap();
    }
    supervisor.place().await.unwrap();
    let mut tasks = Vec::new();
    for n in 0..40 {
        let file = format!("docs/research/{n}.md");
        tasks.push(add_task_kind(&ctx, "study", &format!("Find out {n}"), "research", &[&file]).await);
    }

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(5)).with_rebalance(false);
    let of = async |origin: AgentOrigin| {
        let agents = store.agents(ctx.run_id).await.unwrap();
        agents.into_iter().filter(|a| a.origin == origin && !a.is_retired()).collect::<Vec<_>>()
    };
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap().scale.unwrap();
    assert_eq!((first.created.len(), up_reason(&first, "study")), (32, Some("shortage")), "{first:?}");
    let second = balancer.pass_at(t0 + Duration::from_secs(5)).await.unwrap().scale.unwrap();
    assert_eq!(second.created.len(), 3, "one agent for each of the forty: {second:?}");
    let added = of(AgentOrigin::Extra).await;
    assert_eq!(added.len(), 35);
    assert!(added.iter().all(|a| a.worker_id.is_some()), "each has a worker");

    // The work is done. They stay for a quiet while, and then only they go.
    for id in &tasks {
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    let q0 = t0 + Duration::from_secs(60);
    for (after, stay) in [(0, 35), (299, 35), (300, 3), (305, 0), (900, 0)] {
        balancer.pass_at(q0 + Duration::from_secs(after)).await.unwrap();
        assert_eq!(of(AgentOrigin::Extra).await.len(), stay, "after {after} seconds");
    }
    assert_eq!((of(AgentOrigin::Owner).await.len(), of(AgentOrigin::Configured).await.len()), (4, 2));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}
