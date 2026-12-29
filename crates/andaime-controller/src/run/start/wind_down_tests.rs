//! No run waits for ever.

use super::*;
use crate::run::start::testkit::world;
use andaime_proto::Capabilities;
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
