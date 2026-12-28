//! Agent sessions and task dispatch when something goes wrong around them: a setup that
//! fails or is paused, work the merge gate sends back (also after its agent did other tasks,
//! and across a restart before the first turn), a task taken from its agent while its session
//! still runs, a call that gets no answer, and a workspace whose path is not known. Each test
//! is a regression test for a review finding.
//!
//! Sessions run against a scripted provider and a fake worker link that, like the store and
//! the worker's journal, answers a repeated exec id with its first result. No real provider or
//! worker is called.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value, clippy::too_many_lines)]

use andaime_agent::{
    Breaker, BreakerConfig, HostCall, LadderConfig, ModelRoute, PathRules, Playbook, Role, Routes, Scheduler, ToolHost,
};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{AgentHost, HubLink, LinkError, Place, WorkerLink};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Caller, Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_proto::SandboxCaps;
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{AgentState, EnrollOutcome, Enrollment, NewExec, NewTask, NewToken, Store, TaskData, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

fn models(script: &Arc<Script>) -> Arc<dyn Models> {
    Arc::new(TestModels { provider: Arc::clone(script) })
}

// ---- a fake worker link -------------------------------------------------------------------------

/// A worker link that, like the real store and worker journal, answers a repeated exec id with
/// the first result instead of running it again.
#[derive(Default)]
struct FakeLink {
    online: Vec<String>,
    execs: Mutex<Vec<NewExec>>,
    /// Results by exec id: a repeat gets the stored result (the real `create_exec` and the
    /// worker's journal do the same).
    done: Mutex<HashMap<String, ToolOutput>>,
    /// The first exec of this tool waits for its cancellation.
    hold_tool: Mutex<Option<String>>,
    /// Execs with these ids wait until their token fires (or they are cancelled).
    hold_ids: Mutex<HashMap<String, CancellationToken>>,
    /// How many checkouts fail (a transient git failure on the worker).
    fail_checkouts: Mutex<u32>,
    /// Checkouts find a branch the worker kept from before.
    kept_branch: AtomicBool,
    /// ... with changes in it that no commit has.
    left_open: AtomicBool,
    /// How often the dispatcher asked what the workers can run, which it does once a pass.
    looks: AtomicUsize,
    arrived: Notify,
    arrivals: Mutex<Vec<String>>,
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

    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.looks.fetch_add(1, Ordering::SeqCst);
        self.online.iter().map(|w| (w.clone(), SandboxCaps::default())).collect()
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec.clone());
        let id = exec.id.clone().unwrap();
        if let Some(out) = self.done.lock().unwrap().get(&id).cloned() {
            return Ok(out);
        }
        let held_tool = {
            let mut hold = self.hold_tool.lock().unwrap();
            if hold.as_deref() == Some(exec.tool.as_str()) { hold.take() } else { None }
        };
        if held_tool.is_some() {
            self.arrivals.lock().unwrap().push(id.clone());
            self.arrived.notify_one();
            cancel.cancelled().await;
            return Err(LinkError::Cancelled);
        }
        let held_id = self.hold_ids.lock().unwrap().get(&id).cloned();
        if let Some(release) = held_id {
            self.arrivals.lock().unwrap().push(id.clone());
            self.arrived.notify_one();
            tokio::select! {
                () = release.cancelled() => {}
                () = cancel.cancelled() => return Err(LinkError::Cancelled),
            }
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => {
                let mut fail = self.fail_checkouts.lock().unwrap();
                if *fail > 0 {
                    *fail -= 1;
                    ToolOutput::error("fatal: unable to access the controller's repository (connection reset)")
                } else {
                    let from = if self.kept_branch.load(Ordering::SeqCst) { "local" } else { "base" };
                    let clean = !self.left_open.load(Ordering::SeqCst);
                    let dir = &exec.input["dir"];
                    ToolOutput::ok(json!({"dir": dir, "head": "c0ffee", "from": from, "clean": clean}).to_string())
                }
            }
            ("repo", "commit") => {
                ToolOutput::ok(json!({"commit": "abc1234567890", "committed": true, "files": []}).to_string())
            }
            ("repo", "sync") => ToolOutput::ok(json!({"conflicts": []}).to_string()),
            ("shell", _) => ToolOutput::ok(format!("/work/{}\n[exit code 0]", exec.cwd.clone().unwrap_or_default())),
            (tool, _) => ToolOutput::ok(format!("{tool} done")),
        };
        self.done.lock().unwrap().insert(id, out.clone());
        Ok(out)
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

// ---- the setup ----------------------------------------------------------------------------------

fn settings(agents: u32, max_turns: u32) -> RunSettings {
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
        review_every: Duration::from_secs(900),
        max_turns,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

async fn ctx_on(dir: &std::path::Path, store: Store, models: Arc<dyn Models>, s: RunSettings) -> RunCtx {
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

/// How long a wait may take before the test fails.
const PATIENCE: Duration = Duration::from_secs(30);

/// Waits, on run events, until `check` holds.
async fn wait_for<F, Fut>(ctx: &RunCtx, what: &str, mut check: F)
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
async fn wait_arrival(link: &FakeLink, id: &str) {
    tokio::time::timeout(PATIENCE, async {
        while !link.arrivals.lock().unwrap().iter().any(|a| a == id) {
            link.arrived.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {id}"));
}

fn all_text(req: &ChatRequest) -> String {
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

// ---- the tests ----------------------------------------------------------------------------------

/// When the worker never said where the checkout is (`pwd` failed, timed out or was
/// cancelled), the file lease still holds: a write outside it never reaches the worker.
#[tokio::test]
async fn the_lease_is_enforced_even_when_the_workspace_path_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store, models(&Script::new(Vec::new())), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let rules = PathRules::new(None, &["src/**".to_owned()]).unwrap();
    let place = Place::new("w-1", "builder-01", "T-001");
    let host = AgentHost::new(ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, place, rules, caller, &[]);

    let cancel = CancellationToken::new();
    let args = json!({"path": "README.md", "content": "owned"});
    let r =
        host.call(HostCall { exec_id: "builder-01.1.1.0".into(), name: "write", args: &args, cancel: &cancel }).await;
    assert!(
        r.is_error && link.ids().is_empty(),
        "a write outside the lease `src/**` reached the worker (result: {:?}, execs: {:?})",
        r.content,
        link.ids()
    );
}

/// What a task declares binds its agent's writes under a serial lease only. Under an optimistic
/// one `finish` takes the file and the gate settles overlaps, so refusing the write first left an
/// agent unable to do what its task needed.
#[tokio::test]
async fn a_write_beyond_the_declared_files_is_refused_only_under_a_serial_lease() {
    for (policy, reaches) in
        [(andaime_store::LeasePolicy::Legacy, false), (andaime_store::LeasePolicy::Optimistic, true)]
    {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let write = call("c1", "write", json!({"path": "README.md", "content": "How to run it"}));
        let script = Script::new(vec![write, finish("c2")]);
        let of_run = RunSettings { lease_policy: policy, ..settings(1, 50) };
        let ctx = ctx_on(dir.path(), store.clone(), models(&script), of_run).await;
        let link = FakeLink::new(&["w-1"]);
        let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        let task = add_task(&ctx).await;
        let mut data = store.task(&task).await.unwrap().unwrap().data;
        data.files = vec!["src/**".into()];
        data.lease_mode = andaime_store::LeaseMode::Optimistic;
        store.set_task_data(&task, &data).await.unwrap();
        let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
        assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
        wait_for(&ctx, "the agent to finish", || async {
            store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
        })
        .await;
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
        let wrote = link.execs.lock().unwrap().iter().any(|e| e.tool == "write");
        assert_eq!(wrote, reaches, "{policy:?}: {:?}", link.ids());
    }
}

/// A checkout that fails once pauses the agent and requeues the task; once resumed, the agent's
/// next try runs a new checkout (its setup execs are named by task and claim) instead of being
/// answered with the first try's failure under a repeated exec id.
#[tokio::test]
async fn a_transient_checkout_failure_does_not_brick_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("c1")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    *link.fail_checkouts.lock().unwrap() = 1;
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());

    // The first try: the checkout fails once, the agent is paused, the task goes back.
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_for(&ctx, "the agent to be paused", || async {
        supervisor.running().is_empty() && store.agent("builder-01").await.unwrap().unwrap().state == AgentState::Paused
    })
    .await;
    assert_eq!(store.task(&task).await.unwrap().unwrap().state, TaskState::Ready);

    // The failure is over. The owner resumes the agent and it gets the task again.
    assert!(supervisor.resume("builder-01").await.unwrap());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_for(&ctx, "the second try to end", || async {
        let a = store.agent("builder-01").await.unwrap().unwrap();
        let t = store.task(&task).await.unwrap().unwrap();
        t.state == TaskState::Gate || (supervisor.running().is_empty() && a.state == AgentState::Paused)
    })
    .await;
    let a = store.agent("builder-01").await.unwrap().unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert_eq!(
        store.task(&task).await.unwrap().unwrap().state,
        TaskState::Gate,
        "the second try never ran a checkout: it got the first one's cached failure under the same id. \
         execs: {:?}; agent paused: {:?}",
        link.ids(),
        a.paused_reason
    );
}

/// A pause while a session is being set up sticks: the session's own activity rows never
/// overwrite it, so `resume()` takes the agent back.
#[tokio::test]
async fn a_pause_during_session_setup_sticks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("c1")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    *link.hold_tool.lock().unwrap() = Some("shell".into()); // the workspace's `pwd`
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_arrival(&link, "builder-01.T-001.c1.pwd").await;

    supervisor.pause("builder-01", "the owner pauses it").await.unwrap();
    wait_for(&ctx, "the session to stop", || async { supervisor.running().is_empty() }).await;
    let a = store.agent("builder-01").await.unwrap().unwrap();
    let resumed = supervisor.resume("builder-01").await.unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert_eq!(
        (a.state, resumed),
        (AgentState::Paused, true),
        "the paused agent ended {:?} (paused_reason {:?}) and resume() said {resumed}",
        a.state,
        a.paused_reason
    );
}

/// Work the gate sent back that is stopped before its first turn (here, by a shutdown while main
/// is being merged in) is set up again from the start after the restart, so the next life still
/// hears why it came back.
#[tokio::test]
async fn a_send_back_reason_survives_a_restart_before_the_first_turn() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;

    // Life 1: the agent finishes; the gate sends the work back.
    let first = Script::new(vec![finish("c1")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&first), settings(1, 50)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_for(&ctx, "the task to reach the gate", || async {
        supervisor.running().is_empty() && store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
    })
    .await;
    let entry = store.gate_next(ctx.run_id).await.unwrap().unwrap();
    let mut data = store.task(&task).await.unwrap().unwrap().data;
    data.send_backs += 1;
    let reason = "Check `Unit` failed: test_expiry expected 404, got 200.";
    store.gate_sent_back(entry.id, &task, &[], reason, &data).await.unwrap();

    // The owner gets it back; the controller stops while main is being merged in.
    *link.hold_tool.lock().unwrap() = Some("repo".into());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_arrival(&link, "builder-01.1.sync1").await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;

    // Life 2: the session carries on.
    let second = Script::new(vec![finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&second), settings(1, 50)).await;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    assert_eq!(supervisor.resume_all().await.unwrap(), ["builder-01"]);
    wait_for(&ctx, "the second finish", || async {
        supervisor.running().is_empty() && store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    let seen = second.seen.lock().unwrap().clone();
    let text = all_text(&seen[0]);
    assert!(
        text.contains("test_expiry"),
        "the agent finished again without ever hearing why its work came back; execs: {:?}",
        link.ids()
    );
}

/// Work the gate sends back goes on from its agent's last session on that task, with the gate's
/// reason, even when the agent finished another task while the gate ran.
#[tokio::test]
async fn a_sent_back_task_hears_why_even_after_its_owner_did_another_task() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("c1"), finish("c2"), finish("c3")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let new = |key: &str, lease: &str| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { files: vec![lease.into()], ..TaskData::default() },
    };
    let ids = store.add_tasks(ctx.run_id, vec![new("a", "src/a/**"), new("b", "src/b/**")]).await.unwrap().unwrap();
    let (t1, t2) = (ids[0].clone(), ids[1].clone());
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let in_gate = |t: String| {
        let (store, supervisor) = (store.clone(), supervisor.clone());
        async move { supervisor.running().is_empty() && store.task(&t).await.unwrap().unwrap().state == TaskState::Gate }
    };

    // T-001 is finished; while the gate works on it, the idle agent takes and finishes T-002.
    assert_eq!(dispatcher.pass().await.unwrap()[0].task, t1);
    wait_for(&ctx, "T-001 in the gate", || in_gate(t1.clone())).await;
    assert_eq!(dispatcher.pass().await.unwrap()[0].task, t2);
    wait_for(&ctx, "T-002 in the gate", || in_gate(t2.clone())).await;

    // The gate sends T-001 back; its owner takes it again.
    let entry = store.gate_next(ctx.run_id).await.unwrap().unwrap();
    assert_eq!(entry.task_id, t1);
    let mut data = store.task(&t1).await.unwrap().unwrap().data;
    data.send_backs += 1;
    store.gate_sent_back(entry.id, &t1, &[], "Check `Unit` failed: test_expiry expected 404.", &data).await.unwrap();
    assert_eq!(dispatcher.pass().await.unwrap()[0].task, t1);
    wait_for(&ctx, "T-001 back in the gate", || in_gate(t1.clone())).await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;

    let seen = script.seen.lock().unwrap().clone();
    let third = all_text(&seen[2]);
    assert!(
        third.contains("test_expiry"),
        "the sent-back task restarted as a fresh session (session {}) without the gate's reason:\n{third}",
        store.agent("builder-01").await.unwrap().unwrap().session
    );
}

/// A task taken from its agent by its rows alone (the old session still runs) is not handed
/// out again until that session has ended; and when that session is then out of turns, it never takes
/// the task from the agent that has it now.
#[tokio::test]
async fn a_reassigned_task_is_never_worked_on_by_two_agents() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![call("c1", "write", json!({"path": "src/links.py", "content": "A"}))]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(2, 1)).await;
    let link = FakeLink::new(&["w-1"]);
    let release_01 = CancellationToken::new();
    link.hold_ids.lock().unwrap().insert("builder-01.1.1.0".into(), release_01.clone());
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "builder-02"]);
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());

    assert_eq!(dispatcher.pass().await.unwrap()[0].agent, "builder-01");
    wait_arrival(&link, "builder-01.1.1.0").await;

    // The task's rows are rewritten under the live session: no owner, ready, the agent free.
    store.set_task_state(&task, TaskState::Ready, Some(None)).await.unwrap();
    store.set_agent_work("builder-01", None, None).await.unwrap();
    ctx.emit(RunEvent::Task { id: task.clone() });
    let picks = dispatcher.pass().await.unwrap();
    assert!(picks.is_empty(), "the task went to a second agent while builder-01 still works on it: {picks:?}");

    // builder-02 claims it all the same; then builder-01's write comes back, it is out of
    // turns.
    let data = store.task(&task).await.unwrap().unwrap().data;
    assert!(store.claim_task(&task, "builder-02", data).await.unwrap());
    release_01.cancel();
    wait_for(&ctx, "builder-01 to end", || async {
        supervisor.running().is_empty() && store.agent("builder-01").await.unwrap().unwrap().state == AgentState::Idle
    })
    .await;
    let t = store.task(&task).await.unwrap().unwrap();
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert_eq!(
        (t.state, t.owner.as_deref()),
        (TaskState::Running, Some("builder-02")),
        "builder-01's end took {task} from builder-02"
    );
}

/// A worker call that gets no answer in time is given up: one still queued for its offline
/// worker is withdrawn, so it never runs later, and the agent is told it did not run.
#[tokio::test(start_paused = true)]
async fn a_call_reported_as_not_run_does_not_run_later() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    // An enrolled worker that is offline right now.
    let new = NewToken { id: "t1", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(600) };
    store.create_token(new).await.unwrap();
    let req = Enrollment { token_id: "t1".into(), secret: "s".into(), name: "vm".into(), capabilities: json!({}) };
    let EnrollOutcome::Enrolled { worker_id, .. } =
        store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap()
    else {
        panic!("not enrolled")
    };
    let ctx = ctx_on(dir.path(), store.clone(), models(&Script::new(Vec::new())), settings(1, 50)).await;
    let link: Arc<dyn WorkerLink> = Arc::new(HubLink::new(Arc::clone(&ctx.hub)));
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let rules = PathRules::new(Some("/work/agents/builder-01/T-001".into()), &["src/**".to_owned()]).unwrap();
    let host = AgentHost::new(ctx.clone(), link, Place::new(&worker_id, "builder-01", "T-001"), rules, caller, &[]);

    let cancel = CancellationToken::new();
    let args = json!({"path": "src/links.py", "content": "OLD"});
    let r =
        host.call(HostCall { exec_id: "builder-01.1.1.0".into(), name: "write", args: &args, cancel: &cancel }).await;
    assert!(r.is_error && r.content.contains("did not run"), "{}", r.content);
    let row = store.exec("builder-01.1.1.0").await.unwrap().unwrap();
    assert!(
        !row.is_open(),
        "the agent was told the write did not run, yet it is still {:?} and goes to the worker when it reconnects",
        row.state
    );
}

/// Puts a commit on `branch`, on top of a new `main`, in the controller's repository, as an agent
/// on another worker does.
async fn push_branch(ctx: &RunCtx, dir: &std::path::Path, branch: &str) {
    let bare = ctx.repos.init("linkshort").await.unwrap();
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    let push = format!("HEAD:refs/heads/{branch}");
    let git = |at: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git").current_dir(at).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let commit = |message: &str| {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        git(&work, &[&who[..], &["commit", "--quiet", "--allow-empty", "-m", message]].concat());
    };
    git(&work, &["init", "--quiet"]);
    commit("start");
    // Nobody pushes main: the repository takes it over itself.
    git(&bare, &["fetch", "--quiet", work.to_str().unwrap(), "HEAD:refs/heads/main"]);
    git(&work, &["add", "--all"]);
    commit("a");
    git(&work, &["push", "--quiet", bare.to_str().unwrap(), &push]);
}

fn synced(link: &FakeLink, branch: &str) -> Vec<String> {
    let execs = link.execs.lock().unwrap();
    let of_branch = |e: &&NewExec| e.input["action"] == "sync" && e.input["base"] == branch;
    execs.iter().filter(of_branch).map(|e| e.id.clone().unwrap()).collect()
}

/// A task that is taken away while its checkout is made starts no session: the model is not
/// called, and the agent is free again, not paused for a failure of its own.
#[tokio::test]
async fn a_task_taken_during_its_setup_starts_no_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("c1")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let release = CancellationToken::new();
    let pwd = "builder-01.T-001.c1.pwd";
    link.hold_ids.lock().unwrap().insert(pwd.into(), release.clone());
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_arrival(&link, pwd).await;

    store.set_task_state(&task, TaskState::Paused, Some(None)).await.unwrap();
    release.cancel();
    wait_for(&ctx, "the setup to end", || async { supervisor.running().is_empty() }).await;
    let a = store.agent("builder-01").await.unwrap().unwrap();
    let open = store.agent_session("builder-01", 1).await.unwrap().map(|s| s.ended);
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert!(script.seen.lock().unwrap().is_empty(), "no model was called");
    assert_eq!((a.state, a.task_id), (AgentState::Idle, None), "{}", a.paused_reason);
    assert_ne!(open.as_deref(), Some(""), "no session is left open to go on later");
    assert_eq!(store.task(&task).await.unwrap().unwrap().state, TaskState::Paused);
}

/// A `finish` on a task that is not the agent's any more ends the session, which is not one that
/// delivered: whoever gets the task next, also the same agent, starts afresh.
#[tokio::test]
async fn a_finish_on_a_task_that_moved_on_ends_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![call("c1", "shell", json!({"command": "true"})), finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let release = CancellationToken::new();
    link.hold_ids.lock().unwrap().insert("builder-01.1.1.0".into(), release.clone());
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_arrival(&link, "builder-01.1.1.0").await;
    store.set_task_state(&task, TaskState::Ready, Some(None)).await.unwrap();
    release.cancel();
    wait_for(&ctx, "the session to end", || async { supervisor.running().is_empty() }).await;
    let a = store.agent("builder-01").await.unwrap().unwrap();
    let ended = store.agent_session("builder-01", 1).await.unwrap().unwrap().ended;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert_eq!(script.seen.lock().unwrap().len(), 2, "it did not try again");
    assert_eq!((a.state, a.task_id, ended.as_str()), (AgentState::Idle, None, "moved_on"), "{}", a.paused_reason);
}

/// An agent back on a worker it worked on before finds its old checkout there: what was pushed
/// from another worker meanwhile is brought in before its first turn, for a new session and for
/// one that goes on. What it left open there is committed first (it would keep the branch out),
/// and it is told of the work that is there already.
#[tokio::test]
async fn an_old_checkout_catches_up_with_the_pushed_branch() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![call("c1", "shell", json!({"command": "true"})), finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    push_branch(&ctx, dir.path(), "task/T-001").await;
    let link = FakeLink::new(&["w-1"]);
    link.kept_branch.store(true, Ordering::SeqCst);
    link.left_open.store(true, Ordering::SeqCst);
    *link.hold_tool.lock().unwrap() = None;
    let release = CancellationToken::new();
    link.hold_ids.lock().unwrap().insert("builder-01.1.1.0".into(), release.clone());
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_arrival(&link, "builder-01.1.1.0").await;
    assert_eq!(synced(&link, "task/T-001").len(), 1, "{:?}", link.ids());
    let steps: Vec<String> =
        link.execs.lock().unwrap().iter().filter_map(|e| e.input["action"].as_str().map(str::to_owned)).collect();
    assert_eq!(steps, ["checkout", "commit", "sync"]);
    let told = all_text(&script.seen.lock().unwrap()[0]);
    assert!(told.contains("work on this task from an earlier session") && told.contains("`a.txt`"), "{told}");

    supervisor.pause("builder-01", "the owner pauses it").await.unwrap();
    wait_for(&ctx, "the session to stop", || async { supervisor.running().is_empty() }).await;
    release.cancel();
    assert!(supervisor.resume("builder-01").await.unwrap());
    wait_for(&ctx, "the session to end", || async { supervisor.running().is_empty() }).await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    let ids = synced(&link, "task/T-001");
    assert_eq!(ids.len(), 2, "{:?}", link.ids());
    assert_ne!(ids[0], ids[1], "a repeated id would get the first answer again");
}

/// Sent-back work whose owner does not come for it goes to another builder, which hears why it
/// came back and starts from the pushed branch.
#[tokio::test]
async fn another_builder_takes_sent_back_work_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("c1"), finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(2, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let pick = dispatcher.pass().await.unwrap().remove(0);
    let in_gate = || async {
        supervisor.running().is_empty() && store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
    };
    wait_for(&ctx, "the task to reach the gate", in_gate).await;
    let entry = store.gate_next(ctx.run_id).await.unwrap().unwrap();
    let mut data = store.task(&task).await.unwrap().unwrap().data;
    data.send_backs += 1;
    store.gate_sent_back(entry.id, &task, &[], "test_expiry expected 404", &data).await.unwrap();
    supervisor.pause(&pick.agent, "the owner pauses it").await.unwrap();
    assert!(dispatcher.pass().await.unwrap().is_empty(), "its owner may come back soon");

    // What the dispatcher does once the wait is over (its rule has a test of its own).
    let other = if pick.agent == "builder-01" { "builder-02" } else { "builder-01" };
    let row = store.task(&task).await.unwrap().unwrap();
    assert!(store.dispatch_task(&task, other, "w-1", row.data).await.unwrap());
    supervisor.start(other, &task).await.unwrap();
    wait_for(&ctx, "the second finish", in_gate).await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    let seen = script.seen.lock().unwrap();
    let packet = all_text(&seen[1]);
    assert!(packet.contains("Sent back") && packet.contains("test_expiry expected 404"), "{packet}");
    let checkout = link.execs.lock().unwrap().iter().filter(|e| e.input["action"] == "checkout").count();
    assert_eq!(checkout, 2, "it checks the pushed branch out for itself");
}

/// Work that came back and builds on other work in the gate is given that as it is now: it may have
/// been mended meanwhile, and the gate checks the one on top of the other.
#[tokio::test]
async fn work_that_came_back_gets_the_waiting_work_it_builds_on() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("c1"), finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let lower = add_task(&ctx).await;
    let branch = format!("task/{lower}");
    push_branch(&ctx, dir.path(), &branch).await;
    store.set_task_state(&lower, TaskState::Gate, None).await.unwrap();
    let upper = NewTask {
        key: "expiry".into(),
        cluster: "build".into(),
        title: "Let links expire".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "After a day.".into(),
            files: vec!["docs/**".into()],
            builds_on: Some(lower),
            ..TaskData::default()
        },
    };
    let upper = store.add_tasks(ctx.run_id, vec![upper]).await.unwrap().unwrap().remove(0);
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    let in_gate = || async {
        supervisor.running().is_empty() && store.task(&upper).await.unwrap().unwrap().state == TaskState::Gate
    };
    wait_for(&ctx, "the task to reach the gate", in_gate).await;
    assert!(synced(&link, &branch).is_empty(), "its branch started from there");
    let entry = store.gate_next(ctx.run_id).await.unwrap().unwrap();
    assert_eq!(entry.task_id, upper);
    let mut data = store.task(&upper).await.unwrap().unwrap().data;
    data.send_backs += 1;
    store.gate_sent_back(entry.id, &upper, &[], "it conflicts with the work below", &data).await.unwrap();
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_for(&ctx, "the second finish", in_gate).await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    assert_eq!(synced(&link, &branch).len(), 1, "{:?}", link.ids());
}

/// What a check of the gate finds after the work came back reaches the agent that is at work on it
/// again, before its next turn. Nobody else hears of it.
#[tokio::test]
async fn what_the_gate_finds_late_reaches_the_agent_at_work_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![call("c1", "shell", json!({"command": "true"})), finish("c2")]);
    let ctx = ctx_on(dir.path(), store.clone(), models(&script), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    *link.hold_tool.lock().unwrap() = None;
    let release = CancellationToken::new();
    link.hold_ids.lock().unwrap().insert("builder-01.1.1.0".into(), release.clone());
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = add_task(&ctx).await;
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
    wait_arrival(&link, "builder-01.1.1.0").await;
    supervisor.found_late("T-999", "`build` failed: of another task");
    supervisor.found_late(&task, "`lint` failed: unused import");
    release.cancel();
    wait_for(&ctx, "the session to end", || async { supervisor.running().is_empty() }).await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    let seen = script.seen.lock().unwrap();
    let next = all_text(&seen[1]);
    assert!(next.contains("one failed too") && next.contains("`lint` failed: unused import"), "{next}");
    assert!(!next.contains("of another task"), "{next}");
}

/// Events that arrive together make one pass, not one each; the first after a quiet time is
/// acted on at once.
#[tokio::test]
async fn a_burst_of_events_makes_few_passes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store, models(&Script::new(Vec::new())), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let running = tokio::spawn(Dispatcher::new(ctx.clone(), link_dyn, supervisor.clone()).run());
    tokio::time::sleep(Duration::from_millis(700)).await;
    let looks = || link.looks.load(Ordering::SeqCst);

    let quiet = looks();
    ctx.emit(RunEvent::Task { id: "T-001".into() });
    // Far sooner than the pass that comes by itself, however busy the machine is.
    for _ in 0..200 {
        if looks() > quiet {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(looks(), quiet + 1, "a pass at once");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let before = looks();
    for n in 0..60 {
        ctx.emit(RunEvent::Task { id: format!("T-{n:03}") });
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    let passes = looks() - before;
    assert!((2..=12).contains(&passes), "{passes} passes for 60 events");

    // A paused run hands out nothing, and what happens meanwhile does not pile up before its
    // resume.
    ctx.store.set_run_paused(ctx.run_id, true).await.unwrap();
    for n in 0..60 {
        ctx.emit(RunEvent::Task { id: format!("T-{n:03}") });
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    let paused = looks();
    ctx.store.set_run_paused(ctx.run_id, false).await.unwrap();
    ctx.emit(RunEvent::Run);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(looks(), paused + 1, "one pass, for the resume");
    ctx.shutdown.cancel();
    running.await.unwrap();
}
