//! Whoever works on a task that the gate sent back hears why.

use crate::link::FakeLink;
use crate::rig::{Script, add_task, all_text, call, ctx_on, finish, models, settings, wait_arrival, wait_for};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_store::{NewTask, Store, TaskData, TaskState};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
