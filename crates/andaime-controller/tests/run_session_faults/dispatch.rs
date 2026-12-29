//! A task that is taken from its agent, and how often the dispatcher looks.

use crate::link::FakeLink;
use crate::rig::{Script, add_task, call, ctx_on, finish, models, settings, wait_arrival, wait_for};
use andaime_controller::run::RunEvent;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_store::{AgentState, Store, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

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
