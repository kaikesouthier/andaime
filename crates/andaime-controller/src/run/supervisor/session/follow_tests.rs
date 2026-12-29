//! What a session hears of its task while it runs.

use crate::run::RunEvent;
use crate::run::supervisor::Live;
use crate::run::supervisor::setup::testkit::{SetupLink, setup_world};
use andaime_agent::{Ctl, Priority};
use andaime_store::{AgentState, TaskState};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Seen live: a goal was taken off the list, and its agent went on for an hour until it called `finish`.
#[tokio::test]
async fn a_session_follows_its_task_and_ends_when_that_is_taken_out() {
    let link = SetupLink::new();
    let w = setup_world(Arc::clone(&link)).await;
    w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    w.store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let (ctl, gone) = (Ctl::default(), CancellationToken::new());
    let (abort, end_gone, urgency) = (ctl.abort.clone(), gone.clone(), ctl.urgency.clone());
    let live = Live { generation: 1, task: "T-001".into(), ctl, inbox: tx.clone(), gone: gone.clone() };
    w.sup.live().insert("builder-01".into(), live);
    let cleaner = w.sup.clone();
    tokio::spawn(async move {
        abort.cancelled().await;
        cleaner.live().remove("builder-01");
        end_gone.cancel();
    });
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (sup, events, of) = (w.sup.clone(), w.ctx.events.subscribe(), gone.clone());
    let watches = tokio::spawn(async move {
        let who = ("builder-01".to_owned(), "T-001".to_owned());
        sup.notify_helper_closes(tx, who, of, events, std::collections::HashSet::new(), ready_tx).await;
    });
    ready_rx.await.unwrap();

    // Whatever else happens to the task, it goes on, as urgent as the task is now.
    for (text, priority) in [("improve", Priority::Improve), ("path", Priority::Path)] {
        w.store.set_task_priority("T-001", text).await.unwrap();
        w.ctx.emit(RunEvent::Task { id: "T-001".into() });
        let heard = async {
            while urgency.get() != Some(priority) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), heard).await.unwrap();
    }
    assert!(!gone.is_cancelled());
    w.store.set_task_state("T-001", andaime_store::TaskState::Replaced, None).await.unwrap();
    w.ctx.emit(RunEvent::Task { id: "T-001".into() });
    tokio::time::timeout(Duration::from_secs(20), gone.cancelled()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), watches).await.unwrap().unwrap();
    let row = w.store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((row.task_id, row.state), (None, AgentState::Idle));
}

/// Seen live: 37 agents in three days went on for about an hour each at an outcome that worked already.
#[tokio::test]
async fn whoever_is_at_an_outcome_hears_that_it_works_already() {
    let w = setup_world(SetupLink::new()).await;
    let (tx, mut inbox) = tokio::sync::mpsc::channel(4);
    let live =
        Live { generation: 1, task: "T-001".into(), ctl: Ctl::default(), inbox: tx, gone: CancellationToken::new() };
    w.sup.live().insert("builder-01".into(), live);
    let mut data = w.store.task("T-001").await.unwrap().unwrap().data;
    data.outcome = Some("A".into());
    w.store.set_task_data("T-001", &data).await.unwrap();

    // Somebody else's outcome is none of its business, nor is its own once its work is on its way.
    w.store.set_task_state("T-001", TaskState::Running, None).await.unwrap();
    w.sup.hear_it_works("builder-01", "T-001", "B").await;
    w.store.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
    w.sup.hear_it_works("builder-01", "T-001", "A").await;
    assert!(inbox.try_recv().is_err());
    w.store.set_task_state("T-001", TaskState::Running, None).await.unwrap();
    w.sup.hear_it_works("builder-01", "T-001", "A").await;
    let told = inbox.try_recv().unwrap();
    assert!(told.contains("A works on main now") && told.contains("`already_satisfied`"), "{told}");

    // Who writes its test decides whether that has to change all the same.
    let mut task = w.store.task("T-001").await.unwrap().unwrap();
    task.kind = "research".into();
    let told = super::works_already(&task, "A");
    assert!(told.contains("The test of A passes on main now") && told.contains("`blocked`"), "{told}");
}
