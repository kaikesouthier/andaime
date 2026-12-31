//! Sessions that a restart stopped carry on from the journal.

use crate::rig::{FakeLink, Script, TestModels, add_task, call, ctx_on, finish, tool_results, until};
use andaime_agent::{Activity, Bad, BadKind, Journal, Resolution};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::journal::{StoreJournal, encode_packet, load_session};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Models, RunEvent};
use andaime_core::{ChatMessage, ToolCall, Usage, UsageRole};
use andaime_store::{AgentState, EnrollOutcome, Enrollment, Level, NewToken, Store, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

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
    journal.usage(UsageRole::Summary, "driftwood", "qwen", None, &Usage { input_tokens: 5, ..Usage::default() }).await;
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
