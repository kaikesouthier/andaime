//! The owner takes a task away from its agent, or takes it out of the plan.

use crate::provider::{finish, write};
use crate::rig::{PATIENCE, Rig, until};
use andaime_controller::run::RunEvent;
use andaime_store::{AgentState, NewTask, TaskData, TaskState};
use serde_json::json;
use std::time::Duration;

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
