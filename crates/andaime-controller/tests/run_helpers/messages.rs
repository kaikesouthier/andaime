//! A parent hears of its helper's end: while it works, when its inbox has room, and after a pause or a restart.

use crate::rig::{
    FakeLink, Script, TestModels, build_task, call, ctx_on, finish, finish_args, research_helper, wait_until,
};
use andaime_agent::Role;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::{FinishTool, agent_tools};
use andaime_controller::run::{Caller, ControllerTool, Models, RunEvent};
use andaime_store::{Store, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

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
