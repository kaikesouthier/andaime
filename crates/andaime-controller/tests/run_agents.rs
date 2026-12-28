//! Agents on tasks, end to end inside the controller: the dispatcher hands a task to an idle
//! agent, the supervisor runs its session against a scripted provider and a fake worker link,
//! `finish` commits and enters the gate, and a session stopped by a restart carries on from the
//! journal with the same exec ids.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

use andaime_agent::{
    Activity, Bad, BadKind, Breaker, BreakerConfig, HostCall, Journal, LadderConfig, ModelRoute, PathRules, Playbook,
    Resolution, Role, Routes, Scheduler, ToolHost,
};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{AgentHost, LinkError, Place, WorkerLink};
use andaime_controller::run::journal::{StoreJournal, encode_packet, load_session};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Caller, Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, ToolCall, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{
    AgentState, EnrollOutcome, Enrollment, Level, NewExec, NewNote, NewTask, NewToken, Store, TaskData, TaskState,
};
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
    usage: Mutex<Vec<(UsageRole, String, String, Usage)>>,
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

    fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        self.usage.lock().unwrap().push((role, provider.into(), model.into(), *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

// ---- a fake worker link -------------------------------------------------------------------------

#[derive(Default)]
struct FakeLink {
    online: Vec<String>,
    execs: Mutex<Vec<NewExec>>,
    /// The first exec of this tool waits for its cancellation.
    hold: Mutex<Option<String>>,
    arrived: Notify,
}

impl FakeLink {
    fn new(online: &[&str]) -> Arc<Self> {
        Arc::new(Self { online: online.iter().map(|s| (*s).to_owned()).collect(), ..Self::default() })
    }

    fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap()).collect()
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

fn settings() -> RunSettings {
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
            agents: 1,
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
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

async fn ctx_on(dir: &std::path::Path, store: Store, models: Arc<dyn Models>) -> RunCtx {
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
        settings: Arc::new(settings()),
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

async fn ask(host: &AgentHost, n: u32, name: &str, args: Value) -> andaime_agent::HostResult {
    let cancel = CancellationToken::new();
    host.call(HostCall { exec_id: format!("builder-01.1.1.{n}"), name, args: &args, cancel: &cancel }).await
}

fn tool_results(req: &ChatRequest) -> Vec<String> {
    req.messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn first_text(req: &ChatRequest) -> String {
    match &req.messages[0] {
        ChatMessage::User { content } => format!("{content:?}"),
        other => panic!("the first message is {other:?}"),
    }
}

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test]
async fn an_agent_writes_finishes_and_its_task_reaches_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![
        call("c1", "write", json!({"path": "src/links.py", "content": "LINKS = {}\n"})),
        finish("c2"),
    ]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>).await;
    let link = FakeLink::new(&["w-ctl", "w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01"]);
    store
        .add_note(NewNote {
            run_id: ctx.run_id,
            agent_id: "research-01".into(),
            task_id: None,
            title: "Links storage".into(),
            body: "Keep links in src/links.json.".into(),
        })
        .await
        .unwrap();

    // The dispatcher places the agent, then wakes on the new plan.
    let mut events = ctx.events.subscribe();
    let running = tokio::spawn(Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone()).run());
    until(&mut events, || async {
        store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref() == Some("w-1")
    })
    .await;
    let task = add_task(&ctx).await;
    ctx.emit(RunEvent::Plan);

    until(&mut events, || async {
        let a = store.agent("builder-01").await.unwrap().unwrap();
        let t = store.task(&task).await.unwrap().unwrap();
        t.state == TaskState::Gate && a.task_id.is_none() && a.state == AgentState::Idle
    })
    .await;
    ctx.shutdown.cancel();
    running.await.unwrap();

    assert_eq!(
        link.ids(),
        ["builder-01.T-001.c1.checkout", "builder-01.T-001.c1.pwd", "builder-01.1.1.0", "builder-01.1.3.0.commit"],
        "checkout, the workspace's path, the write, the commit"
    );
    let execs = link.execs.lock().unwrap().clone();
    assert_eq!(execs[0].input["branch"], "task/T-001");
    assert_eq!(execs[0].input["dir"], "agents/builder-01/T-001");
    assert_eq!(execs[2].cwd.as_deref(), Some("agents/builder-01/T-001"));
    assert_eq!((execs[2].worker_id.as_str(), execs[2].tool.as_str()), ("w-1", "write"));
    assert_eq!(execs[3].input["action"], "commit");

    let seen = script.seen.lock().unwrap().clone();
    let packet = first_text(&seen[0]);
    assert!(packet.contains("Store short links") && packet.contains("Links storage"), "{packet}");
    assert!(packet.contains("/work/agents/builder-01/T-001"), "the workspace's absolute path: {packet}");
    assert!(seen[0].tools.iter().any(|t| t.name == "write") && seen[0].tools.iter().any(|t| t.name == "finish"));

    let t = store.task(&task).await.unwrap().unwrap();
    assert_eq!(t.owner.as_deref(), Some("builder-01"));
    assert_eq!(t.data.tests.map(|c| c.passed), Some(4));
    assert_eq!(t.data.base_sha, "c0ffee", "the checkout head is recorded as base_sha");
    let gate = store.gate_next(ctx.run_id).await.unwrap().unwrap();
    assert_eq!(gate.task_id, task);
    let rows = store.agent_session("builder-01", 1).await.unwrap().unwrap();
    assert_eq!(rows.ended, "finished");
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().turns, 2);
    let roles: Vec<UsageRole> = models.usage.lock().unwrap().iter().map(|(role, ..)| *role).collect();
    assert_eq!(roles, [UsageRole::Worker; 2], "usage goes to the models, as a worker's");
}

#[tokio::test]
async fn a_session_stopped_by_a_restart_carries_on_from_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    *link.hold.lock().unwrap() = Some("write".into());

    // The first life: the write is sent, then the controller stops.
    let first = Script::new(vec![call("c1", "write", json!({"path": "src/links.py", "content": "x"}))]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&first)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert!(supervisor.running().is_empty());
    let rows = store.agent_session("builder-01", 1).await.unwrap().unwrap();
    assert_eq!(rows.ended, "", "the session stays open");
    assert_eq!(store.task(&task).await.unwrap().unwrap().state, TaskState::Running);

    // The second life: the unanswered write is asked again with the same id, then it finishes.
    let second = Script::new(vec![finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&second)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    let mut events = ctx.events.subscribe();
    assert_eq!(supervisor.resume_all().await.unwrap(), ["builder-01"]);
    until(&mut events, || async {
        store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;

    let ids = link.ids();
    assert_eq!(ids.len(), 6, "checkout, pwd, the write, the workspace's probe, the write again, the commit: {ids:?}");
    assert_eq!(
        &ids[..3],
        ["builder-01.T-001.c1.checkout", "builder-01.T-001.c1.pwd", "builder-01.1.1.0"],
        "no second checkout"
    );
    assert!(
        ids[3].starts_with("builder-01.T-001.c1.s1.r") && ids[3].ends_with(".probe.pwd"),
        "the resumed session checks its workspace: {ids:?}"
    );
    assert_eq!(&ids[4..], ["builder-01.1.1.0", "builder-01.1.3.0.commit"], "the write is asked again with its own id");
    let seen = second.seen.lock().unwrap().clone();
    assert_eq!(tool_results(&seen[0]), ["write done"], "the resumed request carries the write's result");
    assert_eq!(store.agent_session("builder-01", 1).await.unwrap().unwrap().ended, "finished");
}

/// Enrolls a worker in `store`, which then takes the calls the store keeps for it: its id.
async fn enrolled(store: &Store) -> String {
    let new = NewToken { id: "t-1", secret: "s3cret", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
    store.create_token(new).await.unwrap();
    let req =
        Enrollment { token_id: "t-1".into(), secret: "s3cret".into(), name: "w-1".into(), capabilities: json!({}) };
    let outcome = store.enroll_worker(req, |id| Ok(("cert".into(), format!("fp-{id}")))).await.unwrap();
    let EnrollOutcome::Enrolled { worker_id, .. } = outcome else { panic!("enrolled") };
    worker_id
}

/// A call that goes on on the worker over a restart has the agent's checkout to itself. A look at
/// the checkout would wait behind it, for as long as a whole test run takes.
#[tokio::test]
async fn a_session_whose_call_went_on_over_a_restart_does_not_look_at_its_checkout_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let worker = enrolled(&store).await;
    let link = FakeLink::new(&[&worker]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    *link.hold.lock().unwrap() = Some("write".into());

    let first = Script::new(vec![call("c1", "write", json!({"path": "src/links.py", "content": "x"}))]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&first)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();
    let write = link.execs.lock().unwrap().last().cloned().unwrap();
    assert_eq!(write.requested_by, "builder-01");
    store.create_exec(write).await.unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;

    let second = Script::new(vec![finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&second)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    let mut events = ctx.events.subscribe();
    assert_eq!(supervisor.resume_all().await.unwrap(), ["builder-01"]);
    until(&mut events, || async { store.task(&task).await.unwrap().unwrap().state == TaskState::Gate }).await;
    assert_eq!(
        link.ids()[2..],
        ["builder-01.1.1.0", "builder-01.1.1.0", "builder-01.1.3.0.commit"],
        "the write is asked for again at once, and nothing before it"
    );
}

#[tokio::test]
async fn the_host_refuses_paths_outside_the_workspace_and_the_lease_without_an_exec() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store, Arc::new(TestModels::default())).await;
    let link = FakeLink::new(&["w-1"]);
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let host = |workspace: Option<&str>| {
        let rules = PathRules::new(workspace.map(str::to_owned), &["src/**".to_owned()]).unwrap();
        let place = Place::new("w-1", "builder-01", "T-001");
        AgentHost::new(ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, place, rules, caller.clone(), &[])
    };

    let ws = "/work/agents/builder-01/T-001";
    let known = host(Some(ws));
    let r = ask(&known, 0, "write", json!({"path": "/home/user/linkshort/src/a.py", "content": "x"})).await;
    assert!(r.is_error && r.content.contains(ws), "{}", r.content);
    let r = ask(&known, 1, "edit", json!({"path": "README.md", "old": "a", "new": "b"})).await;
    assert!(r.is_error && r.content.contains("lease"), "{}", r.content);
    let unknown = host(None);
    let r = ask(&unknown, 2, "read", json!({"path": "/etc/passwd"})).await;
    assert!(r.is_error && r.content.contains("agents/builder-01/T-001"), "{}", r.content);
    let r = ask(&unknown, 3, "list", json!({"path": "../builder-02"})).await;
    assert!(r.is_error, "{}", r.content);
    assert!(link.ids().is_empty(), "nothing was sent");

    let r = ask(&known, 4, "read", json!({"path": "src/a.py"})).await;
    assert_eq!((r.is_error, r.content.as_str()), (false, "read done"));
    let r = ask(&known, 5, "nope", json!({})).await;
    assert!(r.is_error);
    let execs = link.execs.lock().unwrap().clone();
    assert_eq!(execs.len(), 1);
    assert_eq!(
        (execs[0].id.as_deref(), execs[0].cwd.as_deref(), execs[0].requested_by.as_str()),
        (Some("builder-01.1.1.4"), Some("agents/builder-01/T-001"), "builder-01")
    );
}

#[tokio::test]
async fn an_orphaned_working_agent_carries_on_when_the_run_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    *link.hold.lock().unwrap() = Some("write".into());

    // The first life: the agent is left holding its task and an open session, in `tool` state.
    let first = Script::new(vec![call("c1", "write", json!({"path": "src/links.py", "content": "x"}))]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&first)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert_eq!(store.agent_session("builder-01", 1).await.unwrap().unwrap().ended, "");
    store.set_agent_activity("builder-01", AgentState::Tool, "shell: cd /work && test").await.unwrap();
    store.set_run_paused(ctx.run_id, true).await.unwrap();

    // The second life starts while the run is paused: nothing starts. Resuming the run carries
    // the orphaned session on, even though the agent is not `idle`.
    let second = Script::new(vec![finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&second)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    assert!(supervisor.resume_waiting().await.unwrap().is_empty(), "a paused run launches nothing");
    store.set_run_paused(ctx.run_id, false).await.unwrap();
    assert_eq!(supervisor.resume_waiting().await.unwrap(), ["builder-01"]);
    let recorded = store.recent_events(20).await.unwrap();
    let recovery: Vec<_> =
        recorded.iter().filter(|e| e.title == "Resumed builder-01: its session had no live process").collect();
    assert_eq!(recovery.len(), 1, "one recovery event, not one per sweep: {recorded:?}");
    let e = recovery[0];
    assert_eq!(
        (e.kind.as_str(), e.subject.as_str(), e.link.as_str(), e.level),
        ("agent", "builder-01", "agents", Level::Info)
    );
    assert!(
        e.detail.contains("task T-001")
            && e.detail.contains("prior state tool")
            && e.detail.contains("doing shell: cd /work && test"),
        "{}",
        e.detail
    );
    let mut events = ctx.events.subscribe();
    until(&mut events, || async {
        store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    assert_eq!(store.agent_session("builder-01", 1).await.unwrap().unwrap().ended, "finished");
}

#[tokio::test]
async fn a_normal_idle_wait_is_carried_without_a_recovery_event() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let script = Script::new(vec![finish("c1")]);
    let ctx = ctx_on(dir.path(), store.clone(), TestModels::with(&script)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let data = store.task(&task).await.unwrap().unwrap().data;
    assert!(store.claim_task(&task, "builder-01", data).await.unwrap());
    store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Idle);

    let mut events = ctx.events.subscribe();
    assert_eq!(supervisor.resume_waiting().await.unwrap(), ["builder-01"]);
    until(&mut events, || async {
        store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    let recorded = store.recent_events(20).await.unwrap();
    assert!(
        !recorded.iter().any(|e| e.title.contains("no live process")),
        "an idle agent carried after a wait is not a lost session: {recorded:?}"
    );
}

#[tokio::test]
async fn the_journal_round_trips_a_session_through_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = Arc::new(TestModels::default());
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>).await;
    let supervisor = Supervisor::new(ctx.clone(), FakeLink::new(&[]), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    let n = store
        .start_agent_session("builder-01", "task", Some("T-001"), &encode_packet("Do it.").unwrap())
        .await
        .unwrap();
    let journal = StoreJournal::new(ctx.clone(), "builder-01", n);
    let assistant = ChatMessage::Assistant {
        reasoning: None,
        text: Some("Reading.".into()),
        tool_calls: vec![ToolCall { id: "c1".into(), name: "read".into(), arguments: "{\"path\":\"a\"}".into() }],
    };
    let result = ChatMessage::tool_text("c1", "text");
    journal.message(1, &assistant, Some("qwen")).await.unwrap();
    journal.message(2, &result, None).await.unwrap();
    journal.message(3, &ChatMessage::user_text("[andaime] hurry"), None).await.unwrap();
    journal.checkpoint(2, "Read a.").await.unwrap();
    let bad = Bad { kind: BadKind::Lazy, detail: "asked".into(), retry_after: None, usage: None };
    journal.bad_turns(&[bad], Resolution::Retry).await;
    journal.usage(UsageRole::Summary, "driftwood", "qwen", &Usage { input_tokens: 5, ..Usage::default() }).await;
    let mut events = ctx.events.subscribe();
    journal.activity(Activity::Tool { name: "shell", detail: "shell: pytest" }).await;
    assert_eq!(events.recv().await.unwrap(), RunEvent::Agent { id: "builder-01".into() });

    let (rows, saved) = load_session(&store, "builder-01", n).await.unwrap().unwrap();
    assert_eq!(rows.task_id.as_deref(), Some("T-001"));
    let seqs: Vec<u64> = saved.messages.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, [0, 2, 3], "the packet, then the live turns from the checkpoint on");
    assert_eq!(saved.messages[0].1, ChatMessage::user_text("Do it."));
    assert_eq!(saved.messages[1].1, result);
    assert_eq!((saved.checkpoint, saved.compactions), (Some((2, "Read a.".into())), 1));
    let a = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.state, a.doing.as_str(), a.turns), (AgentState::Tool, "shell: pytest", 1));
    assert_eq!(store.bad_turn_counts("builder-01", 0).await.unwrap()[0].kind, "lazy");
    assert_eq!(models.usage.lock().unwrap()[0].0, UsageRole::Summary, "the role goes along");
    assert!(load_session(&store, "builder-01", 9).await.unwrap().is_none());
}
