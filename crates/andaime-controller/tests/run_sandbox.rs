//! Agents in sandboxes, inside the controller: with sandboxes on, every call of an agent's
//! session (checkout, workspace path, tools, commit) carries that agent's sandbox, agents are
//! placed only on workers that can run it, an agent no worker can take is reported and runs
//! nothing, and a sandbox an agent leaves behind is removed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_controller::sandbox::{DEFAULT_IMAGE, NetProfile, SandboxPlan};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_proto::{EgressProfile, Network, Sandbox, SandboxCaps};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{AgentState, Level, NewExec, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

// ---- a scripted provider ------------------------------------------------------------------------

struct Script {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
    seen: Mutex<Vec<ChatRequest>>,
}

impl Script {
    fn new(answers: Vec<Vec<Result<StreamEvent, ProviderError>>>) -> Arc<Self> {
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

fn call(id: &str, name: &str, args: Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

fn finish(id: &str) -> Vec<Result<StreamEvent, ProviderError>> {
    call(
        id,
        "finish",
        json!({"summary": "Short links", "done": "store", "confidence": "high", "tests": "4 passed, 0 failed"}),
    )
}

#[derive(Default)]
struct TestModels {
    provider: Mutex<Option<Arc<Script>>>,
    usage: Mutex<Vec<(String, String, Usage)>>,
}

impl TestModels {
    fn with(script: &Arc<Script>) -> Arc<Self> {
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

    fn usage(&self, _role: UsageRole, provider: &str, model: &str, _key: Option<&str>, usage: &Usage) {
        self.usage.lock().unwrap().push((provider.into(), model.into(), *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

// ---- a fake worker link with sandboxes ----------------------------------------------------------

/// What a worker can do: run sandboxes (`ready`), and filter their network (`egress`).
fn caps(ready: bool, egress: bool) -> SandboxCaps {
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
struct FakeLink {
    workers: Mutex<Vec<(String, SandboxCaps)>>,
    execs: Mutex<Vec<(NewExec, Option<Sandbox>)>>,
    removed: Mutex<Vec<(String, String)>>,
    /// The first exec of this tool waits for its cancellation.
    hold: Mutex<Option<String>>,
    arrived: Notify,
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
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push((exec.clone(), sandbox));
        let held = {
            let mut hold = self.hold.lock().unwrap();
            if hold.as_deref() == Some(exec.tool.as_str()) { hold.take() } else { None }
        };
        if held.is_some() {
            self.arrived.notify_one();
            cancel.cancelled().await;
            return Err(LinkError::Cancelled);
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let content = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string(),
            ("repo", "commit") => json!({"commit": "abc1234567890", "committed": true, "files": []}).to_string(),
            // In its sandbox the agent's folder is /work.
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

/// Sandboxes on; the build cluster's network is an allowlist, through the worker's proxy.
fn settings(cluster: &str, profile: &str) -> RunSettings {
    let mut profiles = NetProfile::built_in();
    profiles.insert("builders".into(), NetProfile::Allowlist { hosts: vec!["pypi.org".into()], web_search: false });
    RunSettings {
        project: "linkshort".into(),
        goal: "A link shortener".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: Vec::new(),
        clusters: vec![Cluster {
            id: cluster.into(),
            role: Role::Builder,
            agents: 1,
            playbook: Playbook { name: "build".into(), text: "Use the standard library.".into() },
            network_profile: profile.into(),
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
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: Some(SandboxPlan {
            image: DEFAULT_IMAGE.into(),
            cpus: 1.5,
            memory_mb: 2048,
            pids: 256,
            profiles,
            gate: andaime_controller::sandbox::GateSandbox::default(),
        }),
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

/// The sandbox builder-01 must carry.
fn builders_sandbox() -> Sandbox {
    Sandbox {
        name: "builder-01".into(),
        dir: "agents/builder-01".into(),
        image: DEFAULT_IMAGE.into(),
        cpus: 1.5,
        memory_mb: 2048,
        pids: 256,
        network: Network::Proxy,
        egress: Some(EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] }),
    }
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

async fn add_task(ctx: &RunCtx) -> String {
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

/// Waits, on run events, until `check` holds.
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

/// The warnings that no worker can take `agent`.
async fn no_worker_events(store: &Store, agent: &str) -> usize {
    let events = store.recent_events(100).await.unwrap();
    events.iter().filter(|e| e.kind == "agent" && e.subject == agent && e.level == Level::Warn).count()
}

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test]
async fn every_call_of_a_sandboxed_agent_carries_its_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![
        call("c1", "write", json!({"path": "src/links.py", "content": "LINKS = {}\n"})),
        call("c2", "shell", json!({"command": "pip install requests && python3 -m unittest"})),
        finish("c3"),
    ]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&script), settings("build", "builders")).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    assert_eq!(supervisor.place().await.unwrap(), ["builder-01"]);
    let task = add_task(&ctx).await;
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    until(&mut events, || async { store.task(&task).await.unwrap().unwrap().state == TaskState::Gate }).await;

    let execs = link.execs();
    let tools: Vec<(&str, &str)> = execs
        .iter()
        .map(|(e, _)| (e.tool.as_str(), e.input.get("action").and_then(Value::as_str).unwrap_or_default()))
        .collect();
    assert_eq!(
        tools,
        [("repo", "checkout"), ("shell", ""), ("write", ""), ("shell", ""), ("repo", "commit")],
        "checkout, the workspace's path, the write, the shell, the commit"
    );
    for (exec, sandbox) in &execs {
        assert_eq!(sandbox.as_ref(), Some(&builders_sandbox()), "{} runs in the agent's sandbox", exec.tool);
        assert_eq!(exec.worker_id, "w-1");
        if exec.tool == "repo" {
            // The worker's own tool, confined to the agent's folder: from the workspace, no cwd.
            assert_eq!(exec.cwd, None, "{exec:?}");
            assert_eq!(exec.input["dir"], "agents/builder-01/T-001");
        } else {
            assert_eq!(exec.cwd.as_deref(), Some("agents/builder-01/T-001"), "{exec:?}");
        }
    }
    let seen = script.seen.lock().unwrap().clone();
    let packet = format!("{:?}", seen[0].messages[0]);
    assert!(packet.contains("/work/T-001"), "the workspace as the sandbox sees it: {packet}");
}

#[tokio::test]
async fn agents_are_placed_only_on_workers_that_can_run_their_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store.clone(), Arc::new(TestModels::default()), settings("build", "builders")).await;
    // An older worker, one without the egress proxy, one with no Docker, one with somebody else's image,
    // and one that can.
    let unready = SandboxCaps { problem: Some("docker is not installed".into()), ..caps(false, false) };
    let other_image = SandboxCaps { image: "python:3.13".into(), ..caps(true, true) };
    let link = FakeLink::new(&[
        ("w-old", SandboxCaps::default()),
        ("w-plain", caps(true, false)),
        ("w-nodocker", unready.clone()),
        ("w-other", other_image.clone()),
        ("w-good", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    assert_eq!(supervisor.place().await.unwrap(), ["builder-01"]);
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-good"));

    // The only worker that could goes away: the agent waits, off any worker, and says why.
    link.set(&[("w-plain", caps(true, false)), ("w-nodocker", unready), ("w-other", other_image)]);
    assert!(supervisor.place().await.unwrap().is_empty());
    let a = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(a.worker_id, None);
    assert!(a.doing.starts_with("waiting for a worker that can run its sandbox"), "{}", a.doing);
    for why in ["w-plain", "egress proxy", "docker is not installed", "python:3.13"] {
        assert!(a.doing.contains(why), "{why} in {}", a.doing);
    }
    assert_eq!(link.removed(), [("w-good".to_owned(), "builder-01".to_owned())]);
    // Reported once, not on every pass.
    supervisor.place().await.unwrap();
    assert_eq!(no_worker_events(&store, "builder-01").await, 1);

    // A ready task finds no agent to run it: nothing runs, so nothing runs unsandboxed.
    add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert!(dispatcher.pass().await.unwrap().is_empty());
    assert!(link.execs().is_empty());

    // A worker that can comes: the agent is placed there and no longer waits.
    link.set(&[("w-plain", caps(true, false)), ("w-good", caps(true, true))]);
    assert_eq!(supervisor.place().await.unwrap(), ["builder-01"]);
    let a = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.worker_id.as_deref(), a.doing.as_str()), (Some("w-good"), ""));
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn an_offline_agent_needs_no_egress_proxy_and_its_network_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store.clone(), Arc::new(TestModels::default()), settings("build", "offline")).await;
    let link = FakeLink::new(&[("w-old", SandboxCaps::default()), ("w-plain", caps(true, false))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-plain"));
    let sandbox = ctx.settings.agent_sandbox("builder-01", "build").unwrap().unwrap();
    assert_eq!((sandbox.network, sandbox.egress), (Network::Disabled, None));

    // Its worker stops running sandboxes but stays online: before the agent is placed again,
    // the dispatcher gives it nothing.
    link.set(&[("w-old", SandboxCaps::default()), ("w-plain", caps(false, false))]);
    add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert!(dispatcher.pass().await.unwrap().is_empty());
    assert!(link.execs().is_empty());
}

#[tokio::test]
async fn a_worker_that_stops_running_sandboxes_gets_no_work_and_no_session_resumes_there() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    *link.hold.lock().unwrap() = Some("write".into());

    // The first life: the write is sent, then the controller stops.
    let first = Script::new(vec![call("c1", "write", json!({"path": "src/links.py", "content": "x"}))]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&first), settings("build", "builders")).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    let sent = link.execs().len();

    // The worker comes back without its sandboxes: the session does not resume as the worker.
    link.set(&[("w-1", caps(false, false))]);
    let second = Script::new(vec![finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&second), settings("build", "builders")).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    let mut events = ctx.events.subscribe();
    supervisor.resume_all().await.unwrap();
    until(&mut events, || async { store.agent("builder-01").await.unwrap().unwrap().state == AgentState::Paused })
        .await;
    let a = store.agent("builder-01").await.unwrap().unwrap();
    assert!(a.paused_reason.contains("cannot run the agent's sandbox"), "{}", a.paused_reason);
    assert_eq!(link.execs().len(), sent, "nothing was sent");
    assert_eq!(store.task(&task).await.unwrap().unwrap().state, TaskState::Running, "the task stays the agent's");
    assert!(second.seen.lock().unwrap().is_empty(), "no turn was taken");
}

#[tokio::test]
async fn an_agent_that_changes_cluster_or_is_gone_has_its_sandbox_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let models = || Arc::new(TestModels::default()) as Arc<dyn Models>;
    let ctx = ctx_on(dir.path(), store.clone(), models(), settings("build", "builders")).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    supervisor.ensure_agents().await.unwrap();
    assert!(link.removed().is_empty(), "same cluster: its sandbox stays");

    // Restarted with the cluster renamed: builder-01 now belongs to another cluster.
    let ctx = ctx_on(dir.path(), store.clone(), models(), settings("core", "offline")).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    assert_eq!(link.removed(), [("w-1".to_owned(), "builder-01".to_owned())]);

    // Restarted with no builders at all: the agent is gone, and so is its sandbox.
    let mut none = settings("core", "offline");
    none.clusters[0].agents = 0;
    let ctx = ctx_on(dir.path(), store.clone(), models(), none).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    assert!(supervisor.ensure_agents().await.unwrap().is_empty());
    assert_eq!(link.removed().len(), 2);
}
