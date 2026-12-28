//! Helper tasks (W5) end to end inside the controller: a research helper is dispatched in the
//! parent's cluster and merges without a commit; a live parent receives the child's close message
//! in its inbox; defaults off change nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::pool::PoolBalancer;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::{FinishTool, agent_tools};
use andaime_controller::run::{
    Caller, Cluster, ControllerTool, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable,
};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{AgentState, HelperLimits, NewExec, NewTask, Store, TaskData, TaskState};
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
    /// Calls of this tool wait for a permit from the test before answering.
    gate: Mutex<Option<(String, String, Arc<Semaphore>)>>,
    arrived: Notify,
}

impl FakeLink {
    fn new(online: &[&str]) -> Arc<Self> {
        Arc::new(Self { online: online.iter().map(|s| (*s).to_owned()).collect(), ..Self::default() })
    }

    fn gate_tool(&self, tool: &str, needle: &str) -> Arc<Semaphore> {
        let semaphore = Arc::new(Semaphore::new(0));
        *self.gate.lock().unwrap() = Some((tool.to_owned(), needle.to_owned(), Arc::clone(&semaphore)));
        semaphore
    }

    fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap()).collect()
    }

    fn commit_execs(&self) -> Vec<NewExec> {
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
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

async fn ctx_on(dir: &std::path::Path, store: Store, models: Arc<dyn Models>, helpers_enabled: bool) -> RunCtx {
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

fn build_task(title: &str) -> NewTask {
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

fn research_helper(title: &str, parent: &str) -> NewTask {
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

async fn wait_until<F, Fut>(what: &str, mut check: F)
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

fn finish_args(done: &str) -> Value {
    json!({"summary": "Short links", "done": done, "confidence": "high", "tests": "4 passed, 0 failed"})
}

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_finished_helper_messages_the_live_parent() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![
        call("p1", "shell", json!({"command": "sleep 1"})),
        call("p2", "shell", json!({"command": "sleep 1"})),
        finish("p3"),
    ]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, true).await;
    let link = FakeLink::new(&["w-1"]);
    let gateway = link.gate_tool("shell", "sleep 1");
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "builder-02", "research-01"]);
    supervisor.place().await.unwrap();

    let parent = store.add_tasks(ctx.run_id, vec![build_task("Parent")]).await.unwrap().unwrap().remove(0);
    let data = store.task(&parent).await.unwrap().unwrap().data;
    assert!(store.dispatch_task(&parent, "builder-01", "w-1", data).await.unwrap());
    supervisor.start("builder-01", &parent).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();

    // The helper merges while the parent's shell call is in flight.
    let child = store
        .add_tasks(ctx.run_id, vec![research_helper("Check API limits", &parent)])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let child_data = store.task(&child).await.unwrap().unwrap().data;
    assert!(store.claim_task(&child, "builder-02", child_data).await.unwrap());
    let finish_tool = FinishTool::new(Arc::clone(&link_dyn));
    let child_caller =
        Caller { agent: "builder-02".into(), session: 1, role: Role::Builder, task: Some(child.clone()) };
    let r = finish_tool.call(&ctx, &child_caller, "child1", &finish_args("Found the limits: 100/min")).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(store.task(&child).await.unwrap().unwrap().state, TaskState::Merged);

    // A replaced child yields the replaced message too.
    let replaced =
        store.add_tasks(ctx.run_id, vec![research_helper("Old slice", &parent)]).await.unwrap().unwrap().remove(0);
    store.set_task_state(&replaced, TaskState::Replaced, None).await.unwrap();
    ctx.emit(RunEvent::Task { id: replaced.clone() });
    wait_until("both close notifications", || async {
        let events = store.recent_events(50).await.unwrap();
        events.iter().any(|e| e.title == format!("Helper {child} merged"))
            && events.iter().any(|e| e.title == format!("Helper {replaced} replaced"))
    })
    .await;

    // Release the first shell call: at the turn boundary the parent drains the inbox.
    gateway.add_permits(1);
    wait_until("the parent's second request", || async { script.seen.lock().unwrap().len() >= 2 }).await;
    let seen = script.seen.lock().unwrap().clone();
    let req2 = format!("{:?}", seen[1].messages);
    assert!(req2.contains(&format!("[andaime] Helper {child}")) && req2.contains("merged"), "{req2}");
    assert!(req2.contains("Found the limits: 100/min"), "{req2}");
    assert!(req2.contains(&format!("[andaime] Helper {replaced}")) && req2.contains("replaced"), "{req2}");

    // While the parent is in its second shell call, emit the same events again: they are not
    // delivered a second time.
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();
    ctx.emit(RunEvent::Task { id: child.clone() });
    ctx.emit(RunEvent::Task { id: replaced.clone() });
    tokio::time::sleep(Duration::from_millis(100)).await;
    gateway.add_permits(1);
    wait_until("the parent finish", || async {
        store.task(&parent).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    let seen = script.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "three parent requests");
    let req3 = format!("{:?}", seen[2].messages);
    assert_eq!(req3.matches(&format!("[andaime] Helper {child}")).count(), 1, "{req3}");
    assert_eq!(req3.matches(&format!("[andaime] Helper {replaced}")).count(), 1, "{req3}");

    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn a_full_inbox_defers_the_helper_message_until_the_parent_reads() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![
        call("p1", "shell", json!({"command": "sleep 1"})),
        call("p2", "shell", json!({"command": "sleep 1"})),
        finish("p3"),
    ]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, true).await;
    let link = FakeLink::new(&["w-1"]);
    let gateway = link.gate_tool("shell", "sleep 1");
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    let parent = store.add_tasks(ctx.run_id, vec![build_task("Parent")]).await.unwrap().unwrap().remove(0);
    let data = store.task(&parent).await.unwrap().unwrap().data;
    assert!(store.dispatch_task(&parent, "builder-01", "w-1", data).await.unwrap());
    supervisor.start("builder-01", &parent).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();

    // Fill the parent's inbox to capacity.
    let mut filled = 0u32;
    while supervisor.message("builder-01", &format!("filler {filled}")) {
        filled += 1;
        assert!(filled <= 100, "the inbox never filled");
    }
    assert!(filled >= 1, "the inbox accepted no messages");

    // The helper merges while the inbox is full: the message stays pending, not announced.
    let child = store
        .add_tasks(ctx.run_id, vec![research_helper("Check API limits", &parent)])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let child_data = store.task(&child).await.unwrap().unwrap().data;
    assert!(store.claim_task(&child, "builder-02", child_data).await.unwrap());
    let finish_tool = FinishTool::new(Arc::clone(&link_dyn));
    let child_caller =
        Caller { agent: "builder-02".into(), session: 1, role: Role::Builder, task: Some(child.clone()) };
    let r = finish_tool.call(&ctx, &child_caller, "child1", &finish_args("Found the limits")).await;
    assert!(!r.is_error, "{}", r.content);
    // The close event is recorded as soon as the close is discovered, independently of inbox
    // delivery; the notice itself is not queued while the inbox is full.
    let queued_key = format!("helper.notified.{}.{}.{}", ctx.run_id, parent, child);
    wait_until("the helper close event", || async {
        store.recent_events(50).await.unwrap().iter().any(|e| e.title == format!("Helper {child} merged"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(store.meta(&queued_key).await.unwrap(), None, "a full inbox must not mark the notification queued");

    // Release the first shell call: the parent drains the filler messages and blocks in its
    // second shell call, leaving room for the notifier's retry tick.
    gateway.add_permits(1);
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();
    wait_until("the deferred helper notification", || async { store.meta(&queued_key).await.unwrap().is_some() }).await;
    gateway.add_permits(1);
    wait_until("the parent finish", || async { store.task(&parent).await.unwrap().unwrap().state == TaskState::Gate })
        .await;
    let seen = script.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "three parent requests");
    let req3 = format!("{:?}", seen[2].messages);
    assert!(req3.contains(&format!("[andaime] Helper {child}")) && req3.contains("Found the limits"), "{req3}");
    assert_eq!(req3.matches(&format!("[andaime] Helper {child}")).count(), 1, "{req3}");

    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn a_helper_merged_while_the_parent_is_paused_is_announced_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![call("p1", "shell", json!({"command": "sleep 1"})), finish("p2")]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, true).await;
    let link = FakeLink::new(&["w-1"]);
    let gateway = link.gate_tool("shell", "sleep 1");
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    let parent = store.add_tasks(ctx.run_id, vec![build_task("Parent")]).await.unwrap().unwrap().remove(0);
    let data = store.task(&parent).await.unwrap().unwrap().data;
    assert!(store.dispatch_task(&parent, "builder-01", "w-1", data).await.unwrap());
    supervisor.start("builder-01", &parent).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();

    // Pause the parent while its shell call is in flight: its session stops and no notifier is
    // live when the helper merges.
    supervisor.pause("builder-01", "Paused by the owner.").await.unwrap();
    supervisor.session_ended("builder-01").await;
    let child = store
        .add_tasks(ctx.run_id, vec![research_helper("Check API limits", &parent)])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let child_data = store.task(&child).await.unwrap().unwrap().data;
    assert!(store.claim_task(&child, "builder-02", child_data).await.unwrap());
    let finish_tool = FinishTool::new(Arc::clone(&link_dyn));
    let child_caller =
        Caller { agent: "builder-02".into(), session: 1, role: Role::Builder, task: Some(child.clone()) };
    let r = finish_tool.call(&ctx, &child_caller, "child1", &finish_args("Found the limits: 100/min")).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(store.task(&child).await.unwrap().unwrap().state, TaskState::Merged);
    let before = store.recent_events(50).await.unwrap();
    assert!(
        !before.iter().any(|e| e.title == format!("Helper {child} merged")),
        "no live parent session, so the close event waits for its launch: {before:?}"
    );

    // Resume: the parent's open session resumes, the close is recorded and its quoted report is
    // queued before the next turn.
    assert!(supervisor.resume("builder-01").await.unwrap());
    gateway.add_permits(1);
    wait_until("the parent finish after resume", || async {
        store.task(&parent).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    let seen = script.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "the resumed parent made one more request");
    let req2 = format!("{:?}", seen[1].messages);
    assert!(req2.contains(&format!("[andaime] Helper {child}")) && req2.contains("merged"), "{req2}");
    assert!(req2.contains("Found the limits: 100/min"), "{req2}");
    assert_eq!(req2.matches(&format!("[andaime] Helper {child}")).count(), 1, "{req2}");
    let events = store.recent_events(50).await.unwrap();
    assert_eq!(
        events.iter().filter(|e| e.title == format!("Helper {child} merged")).count(),
        1,
        "the close event was recorded once on resume: {events:?}"
    );
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn a_helper_notice_queued_in_an_unconsumed_inbox_is_announced_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![call("p1", "shell", json!({"command": "sleep 1"})), finish("p2")]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, true).await;
    let link = FakeLink::new(&["w-1"]);
    let gateway = link.gate_tool("shell", "sleep 1");
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    let parent = store.add_tasks(ctx.run_id, vec![build_task("Parent")]).await.unwrap().unwrap().remove(0);
    let data = store.task(&parent).await.unwrap().unwrap().data;
    assert!(store.dispatch_task(&parent, "builder-01", "w-1", data).await.unwrap());
    supervisor.start("builder-01", &parent).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), link.arrived.notified()).await.unwrap();

    // The helper merges while the live parent is still blocked in its shell call: the notice is
    // queued in memory, not journaled.
    let child = store
        .add_tasks(ctx.run_id, vec![research_helper("Check API limits", &parent)])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let child_data = store.task(&child).await.unwrap().unwrap().data;
    assert!(store.claim_task(&child, "builder-02", child_data).await.unwrap());
    let finish_tool = FinishTool::new(Arc::clone(&link_dyn));
    let child_caller =
        Caller { agent: "builder-02".into(), session: 1, role: Role::Builder, task: Some(child.clone()) };
    let r = finish_tool.call(&ctx, &child_caller, "child1", &finish_args("Found the limits: 100/min")).await;
    assert!(!r.is_error, "{}", r.content);
    let queued_key = format!("helper.notified.{}.{}.{}", ctx.run_id, parent, child);
    wait_until("the notice to be queued in memory", || async { store.meta(&queued_key).await.unwrap().is_some() })
        .await;
    assert_eq!(script.seen.lock().unwrap().len(), 1, "the parent never reached its next turn");

    // Restart the controller side: stop the old sessions and carry on from the journal with a
    // fresh supervisor. The unconsumed in-memory notice was lost, so it must be queued again.
    supervisor.stop_all().await;
    let supervisor2 = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    let resumed = supervisor2.resume_all().await.unwrap();
    assert!(resumed.contains(&"builder-01".to_owned()), "{resumed:?}");
    gateway.add_permits(1);
    wait_until("the parent finish after the restart", || async {
        store.task(&parent).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    let seen = script.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "one request before the restart and one after");
    let req2 = format!("{:?}", seen[1].messages);
    assert!(req2.contains(&format!("[andaime] Helper {child}")) && req2.contains("merged"), "{req2}");
    assert!(req2.contains("Found the limits: 100/min"), "{req2}");
    assert_eq!(req2.matches(&format!("[andaime] Helper {child}")).count(), 1, "{req2}");
    let events = store.recent_events(50).await.unwrap();
    assert_eq!(
        events.iter().filter(|e| e.title == format!("Helper {child} merged")).count(),
        1,
        "the close event is not duplicated across the restart: {events:?}"
    );
    ctx.shutdown.cancel();
    supervisor2.stop_all().await;
}

#[tokio::test]
async fn a_research_helper_is_dispatched_in_the_parent_cluster_and_merges_without_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("h1"), finish("p1")]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, true).await;
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "builder-02", "research-01"]);
    supervisor.place().await.unwrap();

    let parent = store.add_tasks(ctx.run_id, vec![build_task("Parent")]).await.unwrap().unwrap().remove(0);
    let data = store.task(&parent).await.unwrap().unwrap().data;
    assert!(store.claim_task(&parent, "builder-01", data).await.unwrap());
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    let helper = store
        .add_helper_task(
            ctx.run_id,
            &parent,
            "builder-01",
            research_helper("Research limits", &parent),
            ctx.settings.helpers,
            "exec:spawn",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(helper, "T-002");

    // While ready, the helper counts as runnable demand in the parent's cluster.
    let pool = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let snapshot = pool.snapshot().await.unwrap();
    let build = snapshot.clusters.iter().find(|c| c.cluster == "build").unwrap();
    assert_eq!(build.ready, 1, "{build:?}");
    assert!(build.runnable >= 1, "{build:?}");

    // A dispatcher pass gives the research helper to the other build agent.
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let picks = dispatcher.pass().await.unwrap();
    assert_eq!(picks.len(), 1, "{picks:?}");
    assert_eq!((picks[0].task.as_str(), picks[0].agent.as_str()), (helper.as_str(), "builder-02"));
    wait_until("the helper to merge", || async {
        store.task(&helper).await.unwrap().unwrap().state == TaskState::Merged
            && store.agent("builder-02").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    assert!(link.commit_execs().is_empty(), "a research helper never commits: {:?}", link.ids());

    // The parent then finishes its own work, commits, and enters the gate.
    store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
    store.set_agent_work("builder-01", Some(&parent), None).await.unwrap();
    supervisor.start("builder-01", &parent).await.unwrap();
    wait_until("the parent to enter the gate", || async {
        store.task(&parent).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    let commits = link.commit_execs();
    assert_eq!(commits.len(), 1, "only the parent commits: {:?}", link.ids());
    assert_eq!(commits[0].input["dir"], "agents/builder-01/T-001");
    let records = store.tasks(ctx.run_id).await.unwrap();
    let helper_row = records.iter().find(|t| t.id == helper).unwrap();
    assert_eq!((helper_row.data.parent.as_deref(), helper_row.data.spawn_depth), (Some(parent.as_str()), 1));

    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn defaults_off_change_nothing_in_the_tool_specs() {
    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let script = Script::new(vec![finish("b1"), finish("r1")]);
        let models = TestModels::with(&script);
        let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, enabled).await;
        let link = FakeLink::new(&["w-1"]);
        let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();

        // A builder task finishes as before.
        let build = store.add_tasks(ctx.run_id, vec![build_task("Build it")]).await.unwrap().unwrap().remove(0);
        let data = store.task(&build).await.unwrap().unwrap().data;
        assert!(store.dispatch_task(&build, "builder-01", "w-1", data).await.unwrap());
        supervisor.start("builder-01", &build).await.unwrap();
        wait_until("the builder task to enter the gate", || async {
            store.task(&build).await.unwrap().unwrap().state == TaskState::Gate
        })
        .await;

        // A researcher task finishes as before.
        let study = store
            .add_tasks(
                ctx.run_id,
                vec![NewTask {
                    key: "r".into(),
                    cluster: "study".into(),
                    title: "Survey".into(),
                    kind: "research".into(),
                    priority: "normal".into(),
                    deps: Vec::new(),
                    data: TaskData {
                        description: "Read and report.".into(),
                        created_by: "master-plan".into(),
                        ..TaskData::default()
                    },
                }],
            )
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        let data = store.task(&study).await.unwrap().unwrap().data;
        assert!(store.dispatch_task(&study, "research-01", "w-1", data).await.unwrap());
        supervisor.start("research-01", &study).await.unwrap();
        wait_until("the research task to merge", || async {
            store.task(&study).await.unwrap().unwrap().state == TaskState::Merged
        })
        .await;

        let seen = script.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        for (i, role) in ["builder", "researcher"].into_iter().enumerate() {
            let names: Vec<&str> = seen[i].tools.iter().map(|t| t.name.as_str()).collect();
            assert!(names.contains(&"finish"), "{role}: {names:?}");
            assert_eq!(names.contains(&"spawn_helper"), enabled, "{role} with helpers enabled={enabled}: {names:?}");
        }
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
    }
}
