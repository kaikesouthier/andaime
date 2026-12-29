//! A session is got ready, and what a task's agent leaves behind.

use super::testkit::{SetupLink, setup_world};
use super::*;
use andaime_store::TaskData;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn prepare_refuses_a_task_that_is_not_running_under_the_agent() {
    let link = SetupLink::new();
    let w = setup_world(Arc::clone(&link)).await;
    let ctl = Ctl::default();
    // Paused while still owned by the agent: no session may start.
    w.store.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    match w.sup.prepare("builder-01", "T-001", Mode::Fresh, &ctl).await {
        Err(SupervisorError::NotReady { why, .. }) => {
            assert!(why.contains("paused"), "{why}");
        }
        other => panic!("expected NotReady, got {:?}", other.err().map(|e| e.to_string())),
    }
    // Owned by another agent: rejected too.
    w.store.set_task_state("T-001", TaskState::Running, Some(Some("builder-02"))).await.unwrap();
    match w.sup.prepare("builder-01", "T-001", Mode::Fresh, &ctl).await {
        Err(SupervisorError::NotReady { why, .. }) => assert!(why.contains("builder-02"), "{why}"),
        other => panic!("expected NotReady, got {:?}", other.err().map(|e| e.to_string())),
    }
}

#[tokio::test]
async fn running_tasks_no_agent_holds_go_back_to_the_queue_on_the_second_look() {
    let w = setup_world(SetupLink::new()).await;
    // T-001 is running under builder-01, whose row names no task.
    let mut seen = HashSet::new();
    assert!(w.sup.release_lost(&mut seen).await.unwrap().is_empty(), "it may be between two writes");
    // A session that is starting or ending is on it: not lost.
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let live = crate::run::supervisor::Live {
        generation: 1,
        task: "T-001".into(),
        ctl: Ctl::default(),
        inbox: tx,
        gone: CancellationToken::new(),
    };
    w.sup.live().insert("builder-01".into(), live);
    assert!(w.sup.release_lost(&mut seen).await.unwrap().is_empty());
    w.sup.live().clear();
    assert_eq!(w.sup.release_lost(&mut seen).await.unwrap(), ["T-001"]);
    let task = w.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.owner), (TaskState::Ready, None));

    // A task its agent holds is left alone, however often it is looked at.
    assert!(w.store.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
    w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    for _ in 0..3 {
        assert!(w.sup.release_lost(&mut seen).await.unwrap().is_empty());
    }
}

/// What was written to a paused agent used to be lost, and its sender was told it was read.
#[tokio::test]
async fn what_is_written_to_an_agent_without_a_session_waits_for_its_next_one_on_the_task() {
    use crate::run::overseer::Told;
    let w = setup_world(SetupLink::new()).await;
    assert_eq!(w.sup.tell("builder-01", "drop the lock file").await, Told::NoTask);
    w.store.set_agent_work("builder-01", Some("T-009"), Some("w-1")).await.unwrap();
    assert_eq!(w.sup.tell("builder-01", "about a task it has no more").await, Told::Later);
    w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    for text in ["drop the lock file", "then merge main", "drop the lock file"] {
        assert_eq!(w.sup.tell("builder-01", text).await, Told::Later);
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let (ctl, gone) = (Ctl::default(), CancellationToken::new());
    let live = crate::run::supervisor::Live { generation: 1, task: "T-001".into(), ctl, inbox: tx, gone };
    w.sup.live().insert("builder-01".into(), live);
    w.sup.deliver_mail("builder-01", "T-001").await;
    assert_eq!(rx.try_recv().unwrap(), "[andaime] then merge main");
    assert_eq!(rx.try_recv().unwrap(), "[andaime] drop the lock file", "said twice, kept once, as the newest");
    assert!(rx.try_recv().is_err());
    w.sup.deliver_mail("builder-01", "T-001").await;
    assert!(rx.try_recv().is_err(), "it is read once");
    assert_eq!(w.sup.tell("builder-01", "go on").await, Told::Now);
    assert_eq!(rx.try_recv().unwrap(), "[andaime] go on");
}

#[tokio::test]
async fn take_task_clears_the_agent_before_stopping_the_session_so_no_ghost_relaunches() {
    use crate::run::supervisor::Live;
    let link = SetupLink::new();
    let w = setup_world(Arc::clone(&link)).await;
    w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    w.store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();

    // A live session on the task whose abort ends it and emits the Agent event, as launch does.
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let ctl = Ctl::default();
    let gone = tokio_util::sync::CancellationToken::new();
    let (abort, end_gone) = (ctl.abort.clone(), gone.clone());
    w.sup.live().insert("builder-01".into(), Live { generation: 1, task: "T-001".into(), ctl, inbox: tx, gone });
    let events = w.ctx.events.clone();
    let cleaner = w.sup.clone();
    let emitter = tokio::spawn(async move {
        abort.cancelled().await;
        // As launch does: the live entry goes before `gone` fires and the Agent event is sent.
        cleaner.live().remove("builder-01");
        end_gone.cancel();
        // The same event the real launch task emits right after the session ends.
        let _ = events.send(RunEvent::Agent { id: "builder-01".into() });
    });
    // A dispatcher-like watcher reacts to the Agent event by carrying waiting agents on.
    let mut watcher = w.ctx.events.subscribe();
    let sup = w.sup.clone();
    let race = tokio::spawn(async move {
        while let Ok(RunEvent::Agent { id }) = watcher.recv().await {
            if id == "builder-01" {
                return sup.carry_waiting().await.map_or(0, |r| r.len());
            }
        }
        0
    });
    assert!(w.sup.take_task("builder-01", "T-001", "split").await.unwrap());
    emitter.await.unwrap();
    let resumed = tokio::time::timeout(Duration::from_secs(5), race).await.unwrap().unwrap();
    assert_eq!(resumed, 0, "no ghost session may be relaunched on the taken task");
    assert!(w.sup.running().is_empty(), "no live session remains");
    let row = w.store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(row.task_id, None, "the agent no longer names the taken task");
    assert_eq!(row.state, AgentState::Idle);
}
