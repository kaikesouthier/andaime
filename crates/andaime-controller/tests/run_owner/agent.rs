//! The owner pauses one agent, lets it go on, and writes to it.

use crate::provider::{call, finish, text, write};
use crate::rig::{Rig, until};
use andaime_core::ChatRequest;
use andaime_store::{AgentState, NewTask, TaskData, TaskState};
use serde_json::json;
use std::sync::atomic::Ordering;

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
