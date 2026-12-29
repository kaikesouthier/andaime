//! Where a checkout starts, and that no work in it is lost.

use super::*;
use crate::run::supervisor::setup::testkit::{SetupLink, session_on, setup_world};
use crate::run::supervisor::{RETIRED, aside};
use andaime_core::{ChatMessage, ContentPart};
use andaime_store::{AgentState, NewTask, TaskData, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn a_failed_setup_checkout_is_retried_with_a_fresh_exec_id() {
    let link = SetupLink::new();
    link.fail_checkout_once.store(true, Ordering::SeqCst);
    let w = setup_world(Arc::clone(&link)).await;
    let ctl = Ctl::default();
    match w.sup.begin(&w.agent, &w.task, &w.place, &ctl).await {
        Err(SupervisorError::Checkout { .. }) => {}
        Err(e) => panic!("unexpected error: {e}"),
        Ok(_) => panic!("the interrupted checkout must fail the first setup"),
    }
    let c = w.task.data.claims;
    let first_checkout = format!("builder-01.T-001.c{c}.checkout");
    assert_eq!(
        link.ids().first().map(String::as_str),
        Some(first_checkout.as_str()),
        "the first try uses the stable per-claim id"
    );
    let (_, _, ws, _) =
        w.sup.begin(&w.agent, &w.task, &w.place, &ctl).await.expect("the same claim's retry uses fresh ids");
    assert_eq!(ws.as_deref(), Some("/work/agents/builder-01/T-001"));
    let ids = link.ids();
    let retry_checkout = format!("builder-01.T-001.c{c}.r1.checkout");
    let retry_pwd = format!("builder-01.T-001.c{c}.r1.pwd");
    assert!(ids.iter().any(|i| i == &retry_checkout), "{ids:?}");
    assert!(ids.iter().any(|i| i == &retry_pwd), "{ids:?}");
    assert_eq!(ids.iter().filter(|i| *i == &first_checkout).count(), 1, "{ids:?}");
}

/// The next step of an outcome starts from the work on the last one while that is in the gate.
#[tokio::test]
async fn work_that_builds_on_other_work_starts_from_its_branch() {
    let link = SetupLink::new();
    let w = setup_world(Arc::clone(&link)).await;
    w.ctx.repos.init("demo").await.unwrap();
    w.ctx.repos.put_file("demo", None, ("a.md", "a"), "first").await.unwrap().unwrap();
    let repo = w.ctx.repos.path("demo").unwrap();
    let made = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["update-ref", "refs/heads/task/T-002", "refs/heads/main"])
        .status();
    assert!(made.unwrap().success());
    let below = NewTask {
        key: "b".into(),
        cluster: "build".into(),
        title: "task b".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    w.store.add_tasks(w.ctx.run_id, vec![below]).await.unwrap().unwrap();
    let mut task = w.task.clone();
    task.data.builds_on = Some("T-002".into());
    for (state, base) in [(TaskState::Gate, "task/T-002"), (TaskState::Merged, "main")] {
        w.store.set_task_state("T-002", state, None).await.unwrap();
        link.calls.lock().unwrap().clear();
        w.sup.begin(&w.agent, &task, &w.place, &Ctl::default()).await.unwrap();
        let calls = link.calls.lock().unwrap();
        let checkout = calls.iter().find(|c| c.input["action"] == "checkout").unwrap();
        assert_eq!((&checkout.input["branch"], &checkout.input["base"]), (&json!("task/T-001"), &json!(base)));
    }
}

/// What was left out of a packet lies beside the work, again after the checkout was made anew;
/// where it could not be laid, the packet names no file.
#[tokio::test]
async fn what_a_packet_leaves_out_is_laid_beside_the_work() {
    for refused in [false, true] {
        let link = SetupLink::new();
        link.fail_aside.store(refused, Ordering::SeqCst);
        let w = setup_world(Arc::clone(&link)).await;
        let long = "The clock counts in seconds. ".repeat(200);
        let note = andaime_store::NewNote {
            run_id: w.ctx.run_id,
            agent_id: "research-01".into(),
            task_id: Some("T-001".into()),
            title: "Clocks".into(),
            body: long.clone(),
        };
        assert!(w.store.add_note(note).await.unwrap());
        let gate = w.store.gate_enter(w.ctx.run_id, "T-001").await.unwrap();
        w.store.gate_sent_back(gate, "T-001", &[], &long, &w.task.data).await.unwrap();
        let ctl = Ctl::default();
        let (_, saved, _, _) = w.sup.begin(&w.agent, &w.task, &w.place, &ctl).await.expect("the session begins");
        let Some((_, ChatMessage::User { content })) = saved.messages.first() else { panic!("no packet") };
        let Some(ContentPart::Text { text }) = content.first() else { panic!("no text") };
        assert!(text.contains("## Sent back") && text.contains("- **Clocks** (research-01, T-001)"), "{text}");
        for file in [aside::BACK, aside::NOTES] {
            assert_eq!(text.contains(file), !refused, "{file}\n---\n{text}");
        }
        link.pwd_missing_once.store(true, Ordering::SeqCst);
        w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("checked out again");
        let calls = link.calls.lock().unwrap().clone();
        let laid = calls.iter().filter(|c| c.id.as_deref().is_some_and(|id| id.ends_with(".aside")));
        let laid: Vec<&str> = laid.filter_map(|c| c.input["command"].as_str()).collect();
        assert_eq!(laid.len(), 2, "{laid:?}");
        assert!(laid.iter().all(|c| c.contains("sent-back.md") && c.contains("notes.md")), "{laid:?}");
    }
}

#[tokio::test]
async fn a_session_that_gives_up_pushes_its_work_before_the_task_goes_back() {
    for refused in [false, true] {
        let link = SetupLink::new();
        link.fail_commit.store(refused, Ordering::SeqCst);
        let w = setup_world(Arc::clone(&link)).await;
        let n = session_on(&w, "w-1").await;
        w.sup.park("builder-01", "T-001", n, "parked", "it answered without a tool call").await.unwrap();
        assert_eq!(link.committed(), ["running builder-01 | task/T-001 | T-001: work so far (parked)"]);
        let task = w.store.task("T-001").await.unwrap().unwrap();
        assert_eq!((task.state, task.owner), (TaskState::Ready, None), "a refused commit holds nobody up");
        assert_eq!(w.store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
    }
}

#[tokio::test]
async fn an_agent_out_of_turns_pushes_its_work_and_is_free() {
    let link = SetupLink::new();
    let w = setup_world(Arc::clone(&link)).await;
    let n = session_on(&w, "w-1").await;
    w.sup.out_of_turns("builder-01", "T-001", n).await.unwrap();
    assert_eq!(link.committed(), ["running builder-01 | task/T-001 | T-001: work so far (out_of_turns)"]);
    let task = w.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.owner), (TaskState::Ready, None));
    let agent = w.store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((agent.state, agent.task_id, agent.paused_reason), (AgentState::Idle, None, String::new()));
}

#[tokio::test]
async fn a_task_taken_from_its_agent_keeps_the_work_unless_it_is_retired() {
    for (how, kept) in [("reassigned", true), ("split", true), (RETIRED, false)] {
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        session_on(&w, "w-1").await;
        assert!(w.sup.take_task("builder-01", "T-001", how).await.unwrap());
        let expected = format!("running builder-01 | task/T-001 | T-001: work so far ({how})");
        assert_eq!(link.committed(), if kept { vec![expected] } else { Vec::new() }, "{how}");
        assert_eq!(w.store.agent("builder-01").await.unwrap().unwrap().task_id, None);
    }
}

#[tokio::test]
async fn work_is_kept_only_by_the_agent_that_has_the_task_and_on_a_worker_that_is_there() {
    let link = SetupLink::new();
    let w = setup_world(Arc::clone(&link)).await;
    let n = session_on(&w, "w-away").await;
    let other = AgentRow { id: "builder-02".into(), ..w.agent.clone() };
    w.sup.keep_work(&other, "w-1", "T-001", "parked").await;
    w.sup.park("builder-01", "T-001", n, "parked", "stuck").await.unwrap();
    w.sup.keep_work(&w.agent, "w-1", "T-001", "parked").await;
    assert_eq!(link.committed(), Vec::<String>::new());
    assert_eq!(w.store.task("T-001").await.unwrap().unwrap().state, TaskState::Ready);
}

#[tokio::test]
async fn changes_left_open_in_a_kept_checkout_are_committed() {
    for (clean, kept) in [(false, 1), (true, 0)] {
        let link = SetupLink::new();
        *link.checkout.lock().unwrap() = Some(json!({"head": "c0ffee", "from": "local", "clean": clean}));
        let w = setup_world(Arc::clone(&link)).await;
        w.sup.begin(&w.agent, &w.task, &w.place, &Ctl::default()).await.expect("the session begins");
        assert_eq!(link.committed().len(), kept, "clean: {clean}");
    }
}
