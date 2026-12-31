//! No run waits for ever.

use super::*;
use crate::run::start::testkit::world;
use andaime_proto::{Capabilities, ControllerMsg};
use andaime_store::{AttemptCarry, NewTask, TaskData};

#[tokio::test]
async fn the_gate_waits_for_the_workers_of_its_running_checks_but_not_for_ever() {
    let (w, ids, ..) = world(&["a"]).await;
    let (ctx, store) = (&w.ctx, &w.ctx.store);
    let back = async |patience: Duration| {
        tokio::time::timeout(Duration::from_secs(2), gate_workers_back(ctx, patience)).await.is_ok()
    };
    let long = Duration::from_secs(600);
    assert!(back(long).await, "no check was running");

    let task = NewTask {
        key: "a".into(),
        cluster: "build".into(),
        title: "a".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: vec![],
        data: TaskData::default(),
    };
    store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap();
    let gate = store.gate_enter(ctx.run_id, "T-001").await.unwrap();
    let (dir, branch, carry) = ("gate-attempts/demo/1.0", "gate/T-001.1.0", AttemptCarry::default());
    store.claim_gate_attempt(gate, 0, 0, &ids[0], dir, branch, "plan", "", carry).await.unwrap().unwrap();
    assert!(!back(long).await, "its worker is away");
    assert!(back(Duration::from_millis(10)).await, "a worker that stays away holds nothing up");
    let _rx = ctx.hub.attach(&ids[0], Capabilities::default());
    assert!(back(long).await, "its worker is there");
    ctx.hub.reap(Duration::ZERO);
    ctx.shutdown.cancel();
    assert!(back(long).await, "a stop ends the wait");
}

#[tokio::test]
async fn what_a_done_run_left_on_the_workers_is_still_cleared_away() {
    let (w, ids, ..) = world(&["a"]).await;
    let able = Capabilities { tools: vec!["repo".into()], task_cleanup: true, ..Capabilities::default() };
    let mut sent = w.ctx.hub.attach(&ids[0], able);
    // The run is done: its own stop fired.
    w.ctx.shutdown.cancel();
    let shutdown = CancellationToken::new();
    let tidies = tokio::spawn(tidy_after(w.ctx.clone(), shutdown.clone()));
    let asked = async {
        loop {
            let sent = sent.recv().await.expect("the worker stays connected");
            if let ControllerMsg::Exec { tool, input, .. } = sent {
                return (tool, input["action"].clone());
            }
        }
    };
    let asked = tokio::time::timeout(Duration::from_secs(10), asked).await.expect("the worker is asked");
    assert_eq!(asked, ("repo".to_owned(), "task_checkouts".into()));
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(10), tidies).await.expect("the controller's stop ends it").unwrap();
}
