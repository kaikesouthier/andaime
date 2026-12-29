//! A session's setup that fails or is paused, and what its checkout has to catch up with.

use crate::link::{FakeLink, push_branch, synced};
use crate::rig::{Script, add_task, all_text, call, ctx_on, finish, models, settings, wait_arrival, wait_for};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_store::{AgentState, NewTask, Store, TaskData, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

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
