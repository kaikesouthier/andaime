//! An update waits for the work of its worker.

use crate::machine::NEW;
use crate::rig::{Rig, merge_check, until};
use andaime_controller::hub::RolloutState;
use andaime_controller::run::gate::{GateExec as _, HubExec};
use andaime_core::ToolOutput;
use andaime_store::NewExec;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Moved to another worker, a check of a change or of main starts over: an update used to throw away up to a quarter
/// of an hour of each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_lets_the_checks_of_a_worker_end_first() {
    let rig = Rig::new(1).await;
    rig.release("0.1.0", NEW, "");
    let store = rig.ctl().store.clone();
    let attempt = merge_check(&store, "w-01", 0).await;
    let exec = HubExec::new(Arc::clone(&rig.ctl().hub));
    let walk = exec.keep("w-01");

    rig.update(json!({})).await;
    until(&rig.ctl().hub, "the update to wait for both", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text == "Waits for its 2 checks to end"
    })
    .await;
    drop(walk);
    until(&rig.ctl().hub, "the update to wait for the merge check", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text == "Waits for its check to end"
    })
    .await;
    assert!(!store.worker("w-01").await.unwrap().unwrap().draining, "what the check still needs can run there");
    assert_eq!(rig.vms[0].unit.lock().unwrap().starts, 1);

    store.attempt_supersede(attempt, "done", "it ended", 0, 0, 0).await.unwrap().unwrap();
    assert_eq!(rig.ended().await.state, RolloutState::Done);
    assert_eq!(rig.builds(), [NEW]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_waits_for_running_calls_and_leaves_a_drained_worker_drained() {
    let rig = Rig::new(1).await;
    rig.release("0.1.0", NEW, "");
    // A call the worker has and has not answered.
    let store = rig.ctl().store.clone();
    let call = NewExec {
        id: None,
        worker_id: "w-01".into(),
        tool: "list".into(),
        input: json!({}),
        cwd: None,
        timeout_secs: 600,
        requested_by: "owner".into(),
    };
    let call = store.create_exec(call).await.unwrap().0.id;
    assert!(store.mark_exec_sent(&call).await.unwrap());
    assert_eq!(rig.post("/api/workers/w-01/drain", None, json!({"on": true})).await.0, 200);

    rig.update(json!({})).await;
    until(&rig.ctl().hub, "the update to wait for the call", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text == "Waits for 1 running call to end"
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.vms[0].unit.lock().unwrap().starts, 1);

    assert!(store.finish_exec(&call, &ToolOutput::ok("done"), 1).await.unwrap());
    assert_eq!(rig.ended().await.state, RolloutState::Done);
    assert_eq!(rig.builds(), [NEW]);
    assert!(store.worker("w-01").await.unwrap().unwrap().draining, "it was drained before");
    rig.end().await;
}
