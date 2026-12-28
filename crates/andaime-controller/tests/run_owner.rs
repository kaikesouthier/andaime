//! The owner's actions on live agents, through the panel and the run's supervisor: a pause
//! stops a session at its next turn boundary and a resume carries it on, a reassign ends the
//! owner's session before another agent takes the task, a message reaches the session, and
//! pausing the center holds the plan master's and the overseer's sessions.
//!
//! Sessions run against a scripted provider and a fake worker link whose writes wait for the
//! test. Nothing sleeps to wait: waits follow events and requests, under a generous timeout
//! that only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

use andaime_agent::{
    Breaker, BreakerConfig, HostCall, HostResult, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler, ToolHost,
};
use andaime_controller::config::Config;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::panel::{self, PanelState};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::overseer::{AgentControl, OVERSEER, Overseer, Told, run_overseer};
use andaime_controller::run::plan::{CONTROL_CLUSTER, PLANNER, REPLAN_QUEUE, ReadTools, run_plan_master};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_controller::serve::{self, ServeLimits};
use andaime_core::{
    ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, ToolOutput, ToolSpec, Usage, UsageRole,
};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{AgentState, NewAgent, NewExec, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);

// ---- a scripted provider ------------------------------------------------------------------------

type Answer = Vec<Result<StreamEvent, ProviderError>>;

/// Who asks, by the tools a request offers: the plan master, the overseer or a builder.
fn asker(req: &ChatRequest) -> &'static str {
    let offers = |name: &str| req.tools.iter().any(|t| t.name == name);
    if offers("add_tasks") {
        "planner"
    } else if offers("finish_review") {
        "overseer"
    } else {
        "builder"
    }
}

/// Answers each asker's requests in order. A request with no answer scripted hangs until its
/// session is cancelled, so a turn that should not happen shows in `seen` and goes no further.
#[derive(Default)]
struct Script {
    answers: Mutex<HashMap<&'static str, VecDeque<Answer>>>,
    seen: Mutex<Vec<(&'static str, ChatRequest)>>,
    asked: Notify,
}

impl Script {
    fn push(&self, who: &'static str, answer: Answer) {
        self.answers.lock().unwrap().entry(who).or_default().push_back(answer);
    }

    fn seen(&self, who: &str) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().iter().filter(|(w, _)| *w == who).map(|(_, r)| r.clone()).collect()
    }

    /// Waits until `who` has asked `n` times.
    async fn asked(&self, who: &str, n: usize) {
        tokio::time::timeout(PATIENCE, async {
            loop {
                let next = self.asked.notified();
                if self.seen(who).len() >= n {
                    return;
                }
                next.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{who} never asked {n} times"));
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "driftwood"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let who = asker(&req);
        self.seen.lock().unwrap().push((who, req));
        self.asked.notify_waiters();
        let answer = self.answers.lock().unwrap().get_mut(who).and_then(VecDeque::pop_front);
        Ok(match answer {
            Some(events) => Box::pin(futures::stream::iter(events)),
            None => Box::pin(futures::stream::pending()),
        })
    }
}

fn call(id: &str, name: &str, args: Value) -> Answer {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

fn write(id: &str) -> Answer {
    call(id, "write", json!({"path": "src/links.py", "content": "LINKS = {}\n"}))
}

fn finish(id: &str) -> Answer {
    call(
        id,
        "finish",
        json!({"summary": "Short links", "done": "store", "confidence": "high", "tests": "4 passed, 0 failed"}),
    )
}

/// The text of a message, whatever its kind.
fn text(m: &ChatMessage) -> String {
    match m {
        ChatMessage::User { content } => content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::Image { .. } | ContentPart::Picture(_) => None,
            })
            .collect(),
        ChatMessage::Assistant { text, .. } => text.clone().unwrap_or_default(),
        ChatMessage::Tool { content, .. } => content.clone(),
    }
}

struct TestModels(Arc<Script>);

impl Models for TestModels {
    fn routes(&self, _role: ModelRole) -> Result<Routes, Unavailable> {
        let main = ModelRoute {
            provider: Arc::clone(&self.0) as Arc<dyn Provider>,
            model: "qwen".into(),
            scheduler: Scheduler::new("driftwood", 8, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("driftwood", BreakerConfig::default())),
            accepts_images: true,
            context_window: 50_000,
            max_tokens: 1000,
        };
        Ok(Routes { main, fallback: None, rescue: None, pool: Vec::new() })
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

// ---- tools that wait for the test ---------------------------------------------------------------

/// Calls that wait until the test lets one through (or their session is cancelled).
struct Valve {
    arrived: tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>,
    tx: mpsc::UnboundedSender<String>,
    open: Semaphore,
}

impl Default for Valve {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { arrived: tokio::sync::Mutex::new(rx), tx, open: Semaphore::new(0) }
    }
}

impl Valve {
    /// Holds a call until it is let through: true, or cancelled: false.
    async fn hold(&self, id: &str, cancel: &CancellationToken) -> bool {
        let _ = self.tx.send(id.to_owned());
        tokio::select! {
            permit = self.open.acquire() => {
                permit.unwrap().forget();
                true
            }
            () = cancel.cancelled() => false,
        }
    }

    /// Waits for the next held call; returns its exec id.
    async fn arrived(&self) -> String {
        let next = async { self.arrived.lock().await.recv().await.unwrap() };
        tokio::time::timeout(PATIENCE, next).await.expect("no call arrived")
    }

    fn let_one_through(&self) {
        self.open.add_permits(1);
    }
}

/// One online worker; its writes wait at the valve.
#[derive(Default)]
struct FakeLink {
    execs: Mutex<Vec<NewExec>>,
    writes: Valve,
    /// Paths the fake's write/edit calls changed, reported by `repo commit` like a real diff.
    changed: Mutex<Vec<String>>,
    /// When set, the agent's checkout is gone until a repo checkout makes it again.
    missing: AtomicBool,
}

impl FakeLink {
    fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap()).collect()
    }
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec.clone());
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let content = match (exec.tool.as_str(), action) {
            ("write", _) => {
                if !self.writes.hold(exec.id.as_deref().unwrap_or_default(), cancel).await {
                    return Err(LinkError::Cancelled);
                }
                let path = exec.input.get("path").and_then(Value::as_str).unwrap_or_default().to_owned();
                if !path.is_empty() {
                    let mut changed = self.changed.lock().unwrap();
                    if !changed.contains(&path) {
                        changed.push(path);
                    }
                }
                "write done".to_owned()
            }
            ("repo", "checkout") => {
                self.missing.store(false, Ordering::SeqCst);
                json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string()
            }
            ("repo", "commit") => {
                let files = self.changed.lock().unwrap().clone();
                json!({"commit": "abc1234567890", "committed": true, "files": files}).to_string()
            }
            ("shell", _) if self.missing.load(Ordering::SeqCst) => {
                return Ok(ToolOutput::error("Error: No such file or directory (os error 2)"));
            }
            ("shell", _) => format!("/work/{}\n[exit code 0]", exec.cwd.clone().unwrap_or_default()),
            (tool, _) => format!("{tool} done"),
        };
        Ok(ToolOutput::ok(content))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

/// The plan master's read tool; reads wait at the valve.
#[derive(Default)]
struct Reader {
    reads: Valve,
}

#[async_trait]
impl ToolHost for Reader {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if !self.reads.hold(&call.exec_id, call.cancel).await {
            return HostResult::error("cancelled");
        }
        HostResult::ok("# Linkshort\nA link shortener.")
    }
}

/// The overseer's hands; these tests do not use them.
struct NoControl;

#[async_trait]
impl AgentControl for NoControl {
    async fn pause(&self, _agent: &str, _reason: &str) {}
    async fn resume(&self, _agent: &str) -> Result<(), String> {
        Ok(())
    }
    async fn message(&self, _agent: &str, _text: &str) -> Told {
        Told::Now
    }
    async fn release(&self, _agent: &str, _task: &str) {}
}

// ---- the rig ------------------------------------------------------------------------------------

/// A run with two builders and a supervisor, and its panel on loopback.
struct Rig {
    http: reqwest::Client,
    base: String,
    token: String,
    ctx: RunCtx,
    script: Arc<Script>,
    link: Arc<FakeLink>,
    supervisor: Supervisor,
    dispatcher: Dispatcher,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shutdown = CancellationToken::new();
        let mut cfg = Config::default();
        cfg.controller.data_dir = dir.path().join("data");
        let cfg = Arc::new(cfg.validated().unwrap());
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
        let repos = Arc::new(Repos::new(dir.path()).unwrap());
        let run_id = store.current_run(&cfg.project.name).await.unwrap().id;
        let (events, _) = broadcast::channel(1024);
        let script = Arc::new(Script::default());
        let settings = RunSettings {
            project: cfg.project.name.clone(),
            goal: "A link shortener".into(),
            standards: None,
            pages: andaime_controller::run::pages::Pages::default(),
            done_test: None,
            checks: Vec::new(),
            clusters: vec![Cluster {
                id: "build".into(),
                role: Role::Builder,
                agents: 2,
                playbook: Playbook { name: "build".into(), text: "Use the standard library.".into() },
                network_profile: "open".into(),
            }],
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
            review_every: Duration::from_secs(3600),
            max_turns: 50,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            flow: andaime_controller::run::FlowSettings::default(),
        };
        let ctx = RunCtx {
            store: store.clone(),
            hub: Arc::clone(&hub),
            repos: Arc::clone(&repos),
            models: Arc::new(TestModels(Arc::clone(&script))),
            settings: Arc::new(settings),
            run_id,
            names: andaime_controller::run::names::Names::default(),
            events,
            shutdown: shutdown.clone(),
            live: Arc::default(),
            known: Arc::default(),
        };
        let link = Arc::new(FakeLink::default());
        let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "builder-02"]);
        supervisor.place().await.unwrap();
        // The center's agents exist from the start, as `run::start` makes them.
        for (id, role) in [(OVERSEER, "overseer"), (PLANNER, "planner")] {
            let agent = NewAgent { id: id.into(), run_id, cluster: CONTROL_CLUSTER.into(), role: role.into() };
            store.upsert_agent(agent).await.unwrap();
        }
        let dispatcher = Dispatcher::new(ctx.clone(), link_dyn, supervisor.clone());

        let token = "andaime-owner-test-token-0123456789abcdef".to_owned();
        let projects = Arc::new(
            andaime_controller::project::ProjectRegistry::new(
                Arc::clone(&cfg),
                Arc::new(andaime_controller::config::Env::default()),
                store.clone(),
                Arc::clone(&hub),
                Arc::clone(&repos),
                andaime_controller::run::model_hub::ModelHub::in_memory(
                    &cfg,
                    &andaime_controller::config::Env::default(),
                )
                .unwrap(),
                shutdown.clone(),
            )
            .unwrap(),
        );
        projects.install_runtime(
            &cfg.project.name,
            andaime_controller::project::ProjectRuntime::new(
                ctx.clone(),
                Arc::new(andaime_controller::run::gate::GateControl::new()),
                None,
                Some(supervisor.clone()),
                shutdown.clone(),
                None,
            ),
        );
        let state = PanelState {
            store: store.clone(),
            hub: Arc::clone(&hub),
            overview: Arc::new(OverviewSource::new(Arc::clone(&cfg), store, hub, vec![])),
            repos,
            owner_token: Arc::from(token.as_str()),
            ca_fingerprint: Arc::from("test"),
            secure_cookie: false,
            login_gate: Arc::default(),
            live_every: Duration::from_secs(3600),
            shutdown: shutdown.clone(),
            projects,
            pages: andaime_controller::pages::Pages::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve::serve(listener, None, panel::router(state), ServeLimits::default(), shutdown));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            http,
            base: format!("http://127.0.0.1:{port}"),
            token,
            ctx,
            script,
            link,
            supervisor,
            dispatcher,
            server,
            _dir: dir,
        }
    }

    async fn post(&self, path: &str, body: Value) -> u16 {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        r.status().as_u16()
    }

    async fn add_task(&self) -> String {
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
        self.ctx.store.add_tasks(self.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
    }

    /// One dispatch pass; returns the agents that got a task.
    async fn dispatch(&self) -> Vec<String> {
        self.dispatcher.pass().await.unwrap().into_iter().map(|p| p.agent).collect()
    }

    async fn agent(&self, id: &str) -> andaime_store::AgentRow {
        self.ctx.store.agent(id).await.unwrap().unwrap()
    }

    async fn task(&self, id: &str) -> andaime_store::TaskRow {
        self.ctx.store.task(id).await.unwrap().unwrap()
    }

    /// The agents that hold `task`, by the store.
    async fn holders(&self, task: &str) -> Vec<String> {
        let agents = self.ctx.store.agents(self.ctx.run_id).await.unwrap();
        agents.into_iter().filter(|a| a.task_id.as_deref() == Some(task)).map(|a| a.id).collect()
    }

    async fn stop(self) {
        self.ctx.shutdown.cancel();
        self.supervisor.stop_all().await;
        tokio::time::timeout(PATIENCE, self.server).await.unwrap().unwrap();
    }
}

/// Waits, on run events, until `check` holds.
async fn until<F, Fut>(events: &mut broadcast::Receiver<RunEvent>, what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(PATIENCE, async {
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
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Waits until `check` holds, yielding between reads (for a store change that emits no event).
async fn until_store<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(PATIENCE, async {
        loop {
            if check().await {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_paused_agent_takes_no_further_turn_and_a_resume_carries_it_on() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    rig.link.writes.arrived().await;

    // Paused during its turn: the turn's write completes, then the session stops.
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    let a = rig.agent("builder-01").await;
    assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "Paused by the owner."));
    rig.link.writes.let_one_through();
    rig.supervisor.session_ended("builder-01").await;
    assert_eq!(rig.script.seen("builder").len(), 1, "no turn after the pause");
    let a = rig.agent("builder-01").await;
    assert_eq!(a.state, AgentState::Paused, "what the session did while winding down keeps the hold");
    assert_eq!(a.task_id.as_deref(), Some(task.as_str()), "the task stays its own");
    assert_eq!(rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap().ended, "", "it can resume");

    // Resumed: a session carries on from the journal and finishes.
    let mut events = rig.ctx.events.subscribe();
    assert_eq!(rig.post("/api/agents/builder-01/resume", json!(null)).await, 200);
    until(&mut events, "the task to reach the gate", || async {
        rig.task(&task).await.state == TaskState::Gate && rig.agent("builder-01").await.task_id.is_none()
    })
    .await;
    assert_eq!(rig.task(&task).await.data.actual_files, ["src/links.py"], "the commit's changed files are recorded");
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].messages.iter().filter(|m| text(m) == "write done").count(), 1, "the write's result is kept");
    assert_eq!(rig.link.ids().iter().filter(|id| id.as_str() == "builder-01.1.1.0").count(), 1, "one write");
    assert_eq!(rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap().ended, "finished");
    rig.stop().await;
}

#[tokio::test]
async fn a_paused_owners_task_does_not_block_another_lease_and_resume_waits_for_it() {
    let rig = Rig::start().await;
    let new = |key: &str, priority: &str, lease: &str| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: priority.into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Work.".into(),
            done_test: "python3 -m unittest".into(),
            files: vec![lease.into()],
            ..TaskData::default()
        },
    };
    let ids = rig
        .ctx
        .store
        .add_tasks(
            rig.ctx.run_id,
            vec![
                new("chrome", "path", "site/app/chrome/**"),
                new("chrome-init", "normal", "site/app/chrome/__init__.py"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    let (stuck, blocked) = (ids[0].clone(), ids[1].clone());
    let write_chrome =
        |id: &str| call(id, "write", json!({"path": "site/app/chrome/__init__.py", "content": "CHROME = True\n"}));
    rig.script.push("builder", write_chrome("c1"));
    rig.script.push("builder", finish("c2"));
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");

    // Paused mid-task: the turn's write completes, then no session runs; its task stays its own.
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    rig.link.writes.let_one_through();
    rig.supervisor.session_ended("builder-01").await;
    let a = rig.agent("builder-01").await;
    assert_eq!((a.state, a.task_id.as_deref()), (AgentState::Paused, Some(stuck.as_str())));
    assert_eq!(rig.task(&stuck).await.state, TaskState::Running);

    // While its owner is paused, the running task holds no lease: the overlapping task runs.
    let mut events = rig.ctx.events.subscribe();
    assert_eq!(rig.dispatch().await, ["builder-02"]);
    until(&mut events, "the overlapping task to reach the gate", || async {
        rig.task(&blocked).await.state == TaskState::Gate
    })
    .await;
    until(&mut events, "builder-02's session to end", || async { !rig.supervisor.running().contains("builder-02") })
        .await;

    // Its lease is held again by that task's work: the paused agent cannot resume onto it yet.
    assert_eq!(rig.post("/api/agents/builder-01/resume", json!(null)).await, 409);
    let a = rig.agent("builder-01").await;
    assert_eq!((a.state, a.task_id.as_deref()), (AgentState::Paused, Some(stuck.as_str())));
    assert!(!rig.supervisor.running().contains("builder-01"));

    // Once the overlapping work is merged, resuming carries the task on from its journal.
    rig.ctx.store.set_task_state(&blocked, TaskState::Merged, None).await.unwrap();
    rig.script.push("builder", finish("c3"));
    assert_eq!(rig.post("/api/agents/builder-01/resume", json!(null)).await, 200);
    until(&mut events, "the paused task to reach the gate", || async {
        rig.task(&stuck).await.state == TaskState::Gate && rig.agent("builder-01").await.task_id.is_none()
    })
    .await;
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 3);
    assert!(seen[2].messages.iter().any(|m| text(m) == "write done"), "the write's result is kept");
    assert_eq!(rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap().ended, "finished");
    rig.stop().await;
}

#[tokio::test]
async fn a_resumed_session_checks_its_missing_checkout_out_again() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    rig.link.writes.arrived().await;
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    rig.link.writes.let_one_through();
    rig.supervisor.session_ended("builder-01").await;
    let checkouts = || {
        rig.link.execs.lock().unwrap().iter().filter(|e| e.tool == "repo" && e.input["action"] == "checkout").count()
    };
    assert_eq!(checkouts(), 1, "the first checkout was made when the task was claimed");

    // The checkout vanished while the agent was paused (a hold cut by a restart, a worker restart).
    rig.link.missing.store(true, Ordering::SeqCst);
    let mut events = rig.ctx.events.subscribe();
    assert_eq!(rig.post("/api/agents/builder-01/resume", json!(null)).await, 200);
    until(&mut events, "the resumed task to reach the gate", || async {
        rig.task(&task).await.state == TaskState::Gate
    })
    .await;
    assert_eq!(checkouts(), 2, "the resumed session checked its workspace out again before running");
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 2);
    assert!(seen[1].messages.iter().any(|m| text(m) == "write done"), "the journal carries on");
    let told =
        |r: &ChatRequest| r.messages.iter().any(|m| text(m).starts_with("[andaime] Your checkout was made again"));
    assert!(!told(&seen[0]) && told(&seen[1]), "it hears that what it installed is gone");
    rig.stop().await;
}

#[tokio::test]
async fn a_task_taken_off_a_paused_agent_ends_its_session_and_leaves_the_agent_held() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    rig.link.writes.arrived().await;
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    rig.link.writes.let_one_through();
    rig.supervisor.session_ended("builder-01").await;

    // Splitting a task off its paused owner: its session ends and never resumes; its hold stays.
    assert!(rig.supervisor.take_task("builder-01", &task, "split").await.unwrap());
    let a = rig.agent("builder-01").await;
    assert_eq!((a.state, a.task_id.is_none()), (AgentState::Paused, true));
    let s = rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap();
    assert_eq!(s.ended, "split");

    // Resumed, the agent starts nothing on the split task: it is free for other work.
    assert!(rig.supervisor.resume("builder-01").await.unwrap());
    assert!(rig.supervisor.running().is_empty());
    assert_eq!(rig.agent("builder-01").await.state, AgentState::Idle);
    rig.stop().await;
}

#[tokio::test]
async fn a_reassigned_task_has_one_live_owner_at_a_time() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", write("c2"));
    rig.script.push("builder", finish("c3"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");

    // The owner's session has ended when the reassign answers; then the task is free.
    assert_eq!(rig.post(&format!("/api/tasks/{task}/reassign"), json!({"agent": ""})).await, 200);
    assert!(rig.supervisor.running().is_empty(), "{:?}", rig.supervisor.running());
    let t = rig.task(&task).await;
    assert_eq!((t.state, t.owner), (TaskState::Ready, None));
    assert!(rig.holders(&task).await.is_empty());
    assert_eq!(rig.agent("builder-01").await.state, AgentState::Idle);
    let old = rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap();
    assert_eq!(old.ended, "reassigned", "the old session never resumes");

    // With builder-01 paused, builder-02 takes the task: the only live owner.
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    assert_eq!(rig.dispatch().await, ["builder-02"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-02.1.1.0");
    assert_eq!(rig.supervisor.running().into_iter().collect::<Vec<_>>(), ["builder-02"]);
    assert_eq!(rig.holders(&task).await, ["builder-02"]);
    assert_eq!(rig.task(&task).await.owner.as_deref(), Some("builder-02"));

    let mut events = rig.ctx.events.subscribe();
    rig.link.writes.let_one_through();
    until(&mut events, "the task to reach the gate", || async { rig.task(&task).await.state == TaskState::Gate }).await;
    assert_eq!(rig.task(&task).await.owner.as_deref(), Some("builder-02"));
    assert_eq!(rig.script.seen("builder").len(), 3, "builder-01's session asked once, builder-02's twice");
    rig.stop().await;
}

/// Sends an owner's action on a task nobody has while a dispatch pass is about to give it to
/// builder-01: the pass waits for the lease gate first, the action after it. Returns the status.
async fn act_behind_a_dispatch(rig: &Rig, path: &str) -> u16 {
    let gate = rig.supervisor.lease_gate();
    let held = gate.lock().await;
    let (placed, status, ()) = tokio::join!(
        rig.dispatch(),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            rig.post(path, json!({})).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(held);
        },
    );
    assert_eq!(placed, ["builder-01"], "the dispatch pass came first");
    status
}

/// Live, four retired tasks kept a session each: the retirement had read the task before the
/// dispatcher claimed it, saw no owner, and the session's `finish` then failed for 15 minutes.
#[tokio::test]
async fn retiring_a_task_the_dispatcher_just_gave_out_ends_the_new_session() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    let task = rig.add_task().await;
    assert_eq!(act_behind_a_dispatch(&rig, &format!("/api/tasks/{task}/retire")).await, 200);
    assert!(rig.supervisor.running().is_empty(), "{:?}", rig.supervisor.running());
    assert_eq!(rig.task(&task).await.state, TaskState::Replaced);
    assert!(rig.holders(&task).await.is_empty());
    assert_eq!(rig.agent("builder-01").await.state, AgentState::Idle);
    rig.stop().await;
}

#[tokio::test]
async fn reassigning_a_task_the_dispatcher_just_gave_out_ends_the_new_session() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    let task = rig.add_task().await;
    assert_eq!(act_behind_a_dispatch(&rig, &format!("/api/tasks/{task}/reassign")).await, 200);
    assert!(rig.supervisor.running().is_empty(), "{:?}", rig.supervisor.running());
    let t = rig.task(&task).await;
    assert_eq!((t.state, t.owner), (TaskState::Ready, None));
    assert!(rig.holders(&task).await.is_empty());
    assert_eq!(rig.agent("builder-01").await.state, AgentState::Idle);
    rig.stop().await;
}

#[tokio::test]
async fn retiring_a_running_task_ends_its_owners_session_and_announces_the_plan() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");
    let mut events = rig.ctx.events.subscribe();

    assert_eq!(rig.post(&format!("/api/tasks/{task}/retire"), json!({"reason": "superseded"})).await, 200);
    assert!(rig.supervisor.running().is_empty(), "{:?}", rig.supervisor.running());
    let t = rig.task(&task).await;
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    assert!(rig.holders(&task).await.is_empty());
    assert_eq!(rig.agent("builder-01").await.state, AgentState::Idle);
    let old = rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap();
    assert_eq!(old.ended, "retired", "the old session never resumes");

    let mut seen = Vec::new();
    tokio::time::timeout(PATIENCE, async {
        while !(seen.contains(&RunEvent::Task { id: task.clone() }) && seen.contains(&RunEvent::Plan)) {
            seen.push(events.recv().await.unwrap());
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the retirement events never came: {seen:?}"));
    let recent = rig.ctx.store.recent_events(20).await.unwrap();
    assert!(
        recent
            .iter()
            .any(|e| e.kind == "task" && e.title == format!("The owner retired {task}") && e.detail == "superseded"),
        "{recent:?}"
    );
    rig.stop().await;
}

#[tokio::test]
async fn retiring_a_task_the_gate_is_checking_refuses_before_stopping_its_owner_session() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");

    // The live task moves into the gate with an active attempt while its owner session still runs.
    let gate = rig.ctx.store.gate_enter(rig.ctx.run_id, &task).await.unwrap();
    let no = rig.ctx.store.gate_attempt_next_no(gate).await.unwrap();
    let attempt = rig
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            no,
            0,
            "w-1",
            "gate-attempts/retire",
            "gate/retire",
            "fp",
            "",
            andaime_store::AttemptCarry::default(),
        )
        .await
        .unwrap()
        .expect("the gate attempt is claimed");
    assert_eq!(rig.agent("builder-01").await.task_id.as_deref(), Some(task.as_str()));

    assert_eq!(rig.post(&format!("/api/tasks/{task}/retire"), json!({"reason": "stale"})).await, 409);
    assert_eq!(
        rig.supervisor.running().into_iter().collect::<Vec<_>>(),
        ["builder-01"],
        "the refused retirement leaves the owner session running"
    );
    assert_eq!(rig.agent("builder-01").await.task_id.as_deref(), Some(task.as_str()));
    assert_eq!(
        rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap().ended,
        "",
        "the refused retirement does not end the session"
    );
    let t = rig.task(&task).await;
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Gate, Some("builder-01")));
    assert_eq!(
        rig.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap().state,
        andaime_store::AttemptState::Running
    );
    assert_eq!(rig.ctx.store.gate_row(gate).await.unwrap().unwrap().state, andaime_store::GateState::Checking);
    rig.stop().await;
}

#[tokio::test]
async fn an_owner_message_reaches_the_session() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    rig.link.writes.arrived().await;

    let message = json!({"text": "  Keep the links in SQLite.  "});
    assert_eq!(rig.post("/api/agents/builder-01/message", message.clone()).await, 200);
    assert_eq!(rig.post("/api/agents/builder-02/message", message).await, 400, "builder-02 runs no session");

    let mut events = rig.ctx.events.subscribe();
    rig.link.writes.let_one_through();
    until(&mut events, "the task to reach the gate", || async { rig.task(&task).await.state == TaskState::Gate }).await;
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 2);
    let wanted = "[andaime] The owner writes: Keep the links in SQLite.";
    assert!(!seen[0].messages.iter().any(|m| text(m).contains(wanted)));
    assert!(seen[1].messages.iter().any(|m| text(m).contains(wanted)), "the next turn reads it: {:?}", seen[1]);
    rig.stop().await;
}

#[tokio::test]
async fn pausing_the_center_holds_the_control_sessions() {
    let rig = Rig::start().await;
    let ctx = rig.ctx.clone();
    rig.script.push("planner", call("p1", "read", json!({"path": "README.md"})));
    let reader = Arc::new(Reader::default());
    let read =
        ToolSpec { name: "read".into(), description: "Read a file.".into(), parameters: json!({"type": "object"}) };
    let tools = ReadTools { specs: vec![read], host: Arc::clone(&reader) as Arc<dyn ToolHost>, workspace: None };
    let (replan, requests) = mpsc::channel(REPLAN_QUEUE);
    let control: Arc<dyn AgentControl> = Arc::new(NoControl);
    let phases = vec!["discover".to_owned(), "build".to_owned()];
    let overseer = tokio::spawn(run_overseer(
        ctx.clone(),
        Overseer { control, replan: replan.clone(), phases, live: andaime_controller::run::LiveSessions::none() },
    ));
    // The run has no tasks: the plan master plans at once.
    let master =
        tokio::spawn(run_plan_master(ctx.clone(), tools, andaime_controller::run::LiveSessions::none(), requests));
    reader.reads.arrived().await;

    // The panel's center is the control agents' cluster.
    let mut events = ctx.events.subscribe();
    assert_eq!(rig.post("/api/clusters/center/pause", json!({"paused": true})).await, 200);
    for id in [PLANNER, OVERSEER] {
        let a = rig.agent(id).await;
        assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "The owner paused the cluster."));
    }

    // The plan master's turn ends with its read; then its session waits.
    reader.reads.let_one_through();
    until(&mut events, "the plan master to keep its read", || async {
        let a = rig.agent(PLANNER).await;
        let rows = ctx.store.agent_session(PLANNER, a.session).await.unwrap();
        rows.is_some_and(|r| r.messages.iter().any(|(_, m)| m.contains("A link shortener.")))
    })
    .await;
    // An escalation starts a review whose session waits too.
    ctx.emit(RunEvent::Escalation { agent: "builder-01".into(), reason: "stuck on the tests".into() });
    until(&mut events, "the overseer's review to begin", || async { rig.agent(OVERSEER).await.session == 1 }).await;
    assert_eq!(rig.script.seen("planner").len(), 1, "no plan turn while the center is paused");
    assert!(rig.script.seen("overseer").is_empty(), "no review turn while the center is paused");
    assert_eq!(rig.agent(PLANNER).await.state, AgentState::Paused);

    // Resumed, both carry on: the plan from its journal, the review from its start.
    rig.script.push("planner", call("p2", "finish", json!({"summary": "nothing to add"})));
    rig.script.push("overseer", call("o1", "finish_review", json!({"summary": "all well"})));
    assert_eq!(rig.post("/api/clusters/center/pause", json!({"paused": false})).await, 200);
    rig.script.asked("overseer", 1).await;
    rig.script.asked("planner", 2).await;
    let plan = rig.script.seen("planner");
    assert!(plan[1].messages.iter().any(|m| text(m).contains("A link shortener.")), "the read's result is kept");
    until(&mut events, "the plan to finish", || async {
        let a = rig.agent(PLANNER).await;
        ctx.store.agent_session(PLANNER, a.session).await.unwrap().is_some_and(|r| r.ended == "finished")
    })
    .await;

    drop(replan);
    let shutdown = ctx.shutdown.clone();
    rig.stop().await;
    assert!(shutdown.is_cancelled());
    tokio::time::timeout(PATIENCE, master).await.unwrap().unwrap();
    tokio::time::timeout(PATIENCE, overseer).await.unwrap().unwrap();
}

#[tokio::test]
async fn pausing_the_run_holds_a_running_session_before_its_next_model_call() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");

    // Pause the run while the write is in flight.
    assert_eq!(rig.post("/api/run/pause", json!({"paused": true})).await, 200);
    rig.link.writes.let_one_through();
    // The write's result is stored at the turn boundary; the session then holds before its
    // next model call.
    until_store("the write result to be stored", || async {
        rig.ctx
            .store
            .agent_session("builder-01", 1)
            .await
            .unwrap()
            .is_some_and(|s| s.messages.iter().any(|(_, m)| m.contains("write done")))
    })
    .await;
    assert_eq!(rig.script.seen("builder").len(), 1, "no model call while the run is paused");
    assert!(rig.supervisor.running().contains("builder-01"), "the session is held, not ended");
    assert_eq!(rig.task(&task).await.state, TaskState::Running);

    // Resuming the run lets the session carry on from its journal and finish.
    let mut events = rig.ctx.events.subscribe();
    assert_eq!(rig.post("/api/run/pause", json!({"paused": false})).await, 200);
    until(&mut events, "the task to reach the gate", || async { rig.task(&task).await.state == TaskState::Gate }).await;
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].messages.iter().filter(|m| text(m) == "write done").count(), 1, "the write's result is kept");
    rig.stop().await;
}

#[tokio::test]
async fn a_paused_run_holds_the_control_loops_and_unpausing_continues_them() {
    let rig = Rig::start().await;
    let ctx = rig.ctx.clone();
    assert_eq!(rig.post("/api/run/pause", json!({"paused": true})).await, 200);
    rig.script.push("planner", call("p1", "finish", json!({"summary": "nothing to add"})));
    rig.script.push("overseer", call("o1", "finish_review", json!({"summary": "all well"})));
    let reader = Arc::new(Reader::default());
    let tools = ReadTools { specs: vec![], host: Arc::clone(&reader) as Arc<dyn ToolHost>, workspace: None };
    let (replan, requests) = mpsc::channel(REPLAN_QUEUE);
    let control: Arc<dyn AgentControl> = Arc::new(NoControl);
    let phases = vec!["discover".to_owned(), "build".to_owned()];
    let overseer = tokio::spawn(run_overseer(
        ctx.clone(),
        Overseer { control, replan: replan.clone(), phases, live: andaime_controller::run::LiveSessions::none() },
    ));
    // The run has no tasks, so the plan master would plan at once; the run is paused.
    let master =
        tokio::spawn(run_plan_master(ctx.clone(), tools, andaime_controller::run::LiveSessions::none(), requests));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(rig.script.seen("planner").is_empty(), "the plan master called no model while paused");
    ctx.emit(RunEvent::Escalation { agent: "builder-01".into(), reason: "stuck on the tests".into() });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(rig.script.seen("overseer").is_empty(), "the overseer called no model while paused");
    assert_eq!(rig.agent(PLANNER).await.state, AgentState::Idle, "no plan session started while paused");

    // Unpaused, both run and finish normally.
    assert_eq!(rig.post("/api/run/pause", json!({"paused": false})).await, 200);
    rig.script.asked("planner", 1).await;
    rig.script.asked("overseer", 1).await;
    // Both sessions record their end in the store; no event may follow the last one.
    until_store("the plan and the review to finish", || async {
        let ended = async |agent: &str| {
            let Some(a) = ctx.store.agent(agent).await.unwrap() else { return false };
            a.session > 0
                && ctx.store.agent_session(agent, a.session).await.unwrap().is_some_and(|r| r.ended == "finished")
        };
        ended(PLANNER).await && ended(OVERSEER).await
    })
    .await;
    drop(replan);
    let shutdown = ctx.shutdown.clone();
    rig.stop().await;
    assert!(shutdown.is_cancelled());
    tokio::time::timeout(PATIENCE, master).await.unwrap().unwrap();
    tokio::time::timeout(PATIENCE, overseer).await.unwrap().unwrap();
}

#[tokio::test]
async fn resuming_an_agent_while_the_run_is_paused_holds_its_session_until_the_resume() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    rig.link.writes.arrived().await;

    // Pause the agent mid-turn; its session ends at the turn boundary and its task stays its own.
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    rig.link.writes.let_one_through();
    rig.supervisor.session_ended("builder-01").await;

    // Pause the run, then resume the agent from the panel: no session starts.
    assert_eq!(rig.post("/api/run/pause", json!({"paused": true})).await, 200);
    assert_eq!(rig.post("/api/agents/builder-01/resume", json!(null)).await, 200);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let a = rig.agent("builder-01").await;
    assert_eq!(a.state, AgentState::Idle, "its own hold is lifted");
    assert_eq!(a.task_id.as_deref(), Some(task.as_str()), "its task stays its own");
    assert!(rig.supervisor.running().is_empty(), "no live session while the run is paused");
    assert_eq!(rig.script.seen("builder").len(), 1, "no model call while the run is paused");

    // Resuming the run carries it on from its journal.
    let mut events = rig.ctx.events.subscribe();
    assert_eq!(rig.post("/api/run/pause", json!({"paused": false})).await, 200);
    until(&mut events, "the task to reach the gate", || async {
        rig.task(&task).await.state == TaskState::Gate && rig.agent("builder-01").await.task_id.is_none()
    })
    .await;
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].messages.iter().filter(|m| text(m) == "write done").count(), 1, "the write's result is kept");
    rig.stop().await;
}

#[tokio::test]
async fn a_dispatch_pass_never_starts_a_held_agent_and_start_refuses_it() {
    let rig = Rig::start().await;
    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, 200);
    assert_eq!(rig.post("/api/agents/builder-02/pause", json!(null)).await, 200);
    let task = rig.add_task().await;
    assert!(rig.dispatch().await.is_empty(), "two held agents get no work");
    assert_eq!(rig.task(&task).await.state, TaskState::Ready);
    assert!(rig.supervisor.running().is_empty());
    // Even a direct start refuses an agent that is not idle (a pause landing after the claim).
    assert!(rig.supervisor.start("builder-01", &task).await.is_err());
    assert!(rig.supervisor.running().is_empty(), "no session started for a held agent");
    rig.stop().await;
}

#[tokio::test]
async fn reassigning_a_stale_task_does_not_stop_the_former_owners_other_session() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");

    // Another task keeps a stale owner builder-01, though builder-01 now holds only `task`.
    let old = NewTask {
        key: "old".into(),
        cluster: "build".into(),
        title: "Old work".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Old work.".into(),
            done_test: "python3 -m unittest".into(),
            files: vec!["src/old/**".into()],
            ..TaskData::default()
        },
    };
    let stale = rig.ctx.store.add_tasks(rig.ctx.run_id, vec![old]).await.unwrap().unwrap().remove(0);
    rig.ctx.store.set_task_state(&stale, TaskState::SentBack, Some(Some("builder-01"))).await.unwrap();

    // Reassigning the stale task leaves builder-01's live session on `task` alone.
    assert_eq!(rig.post(&format!("/api/tasks/{stale}/reassign"), json!({"agent": ""})).await, 200);
    assert!(rig.supervisor.running().contains("builder-01"), "the session on the other task is untouched");
    let a = rig.agent("builder-01").await;
    assert_eq!(a.task_id.as_deref(), Some(task.as_str()));
    assert_eq!(rig.task(&task).await.owner.as_deref(), Some("builder-01"));
    let stale_row = rig.task(&stale).await;
    assert_eq!((stale_row.state, stale_row.owner), (TaskState::Ready, None));
    assert_eq!(
        rig.ctx.store.agent_session("builder-01", 1).await.unwrap().unwrap().ended,
        "",
        "the session on the other task stays open"
    );

    let mut events = rig.ctx.events.subscribe();
    rig.link.writes.let_one_through();
    until(&mut events, "the task to reach the gate", || async { rig.task(&task).await.state == TaskState::Gate }).await;
    assert_eq!(rig.script.seen("builder").len(), 2);
    rig.stop().await;
}
