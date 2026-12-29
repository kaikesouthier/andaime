//! The gate of a paused run.

use crate::world::world;
use andaime_controller::run::RunEvent;
use andaime_controller::run::gate::{GateExec, Step, run_gate_with};
use andaime_store::TaskState;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn a_paused_run_holds_queued_gate_entries() {
    let w = world(None, 3).await;
    w.ctx.store.set_run_paused(w.ctx.run_id, true).await.unwrap();
    let before = w.main();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Paused);
    assert!(w.fake.ran().is_empty(), "no merge, check or audit ran while the run is paused");
    assert_eq!(w.main(), before, "main did not move while the run is paused");
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);

    w.ctx.store.set_run_paused(w.ctx.run_id, false).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_ne!(w.main(), before);
}

#[tokio::test]
async fn a_run_paused_mid_round_stops_before_the_next_check_and_goes_on_where_it_was() {
    let w = world(None, 3).await;
    // The owner pauses the run while the first check runs.
    *w.fake.pause_on.lock().unwrap() = Some(("cargo build".into(), w.ctx.store.clone()));
    let before = w.main();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Paused);
    assert_eq!(
        w.fake.steps(),
        ["merge", "check2", "diff", "check0"],
        "the done-test ran first, the diff was computed, and no check started after the pause"
    );
    assert_eq!(w.main(), before, "main did not move while the run is paused");
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);
    let attempt = w.ctx.store.active_gate_attempt_for(w.gate_id).await.unwrap().expect("the attempt is kept");
    assert_eq!(
        (attempt.attempt_no, attempt.worker_id.as_deref(), attempt.state),
        (0, Some("w-01"), andaime_store::AttemptState::Running),
        "the attempt is kept"
    );
    assert_eq!(
        attempt.checks.iter().map(|c| c.state.as_str()).collect::<Vec<_>>(),
        ["pass", "queued", "pass"],
        "the done-test and the passed check are persisted"
    );

    // The resume goes on in the same attempt: the execs that ran are answered, not run again.
    w.fake.pause_on.lock().unwrap().take();
    w.ctx.store.set_run_paused(w.ctx.run_id, false).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.steps(), ["merge", "check2", "diff", "check0", "check1"], "only the rest ran");
    assert!(w.fake.ran().iter().all(|id| id.contains(".0.")), "the same attempt's exec ids");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_ne!(w.main(), before);
}

#[tokio::test]
async fn the_gate_loop_waits_while_the_run_is_paused_and_merges_when_resumed() {
    let w = world(None, 3).await;
    w.ctx.store.set_run_paused(w.ctx.run_id, true).await.unwrap();
    let before = w.main();
    tokio::time::pause();
    let ctx = w.ctx.clone();
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let gate = tokio::spawn(run_gate_with(ctx, exec));
    // Let the loop read the run and settle into waiting for the resume.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    // Gate events and hours passing move nothing while the run is paused.
    w.ctx.emit(RunEvent::Gate);
    tokio::time::advance(Duration::from_secs(6 * 3600)).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(w.main(), before, "main did not move while the run was paused");
    assert!(w.fake.ran().is_empty(), "no gate exec ran while the run was paused: {:?}", w.fake.steps());
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);

    // Resumed, the loop wakes on the run's event and merges the entry it held.
    tokio::time::resume();
    w.ctx.store.set_run_paused(w.ctx.run_id, false).await.unwrap();
    w.ctx.emit(RunEvent::Run);
    let merged = async {
        loop {
            if w.task("T-001").await.state == TaskState::Merged {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), merged).await.expect("the gate did not go on after the resume");
    assert_ne!(w.main(), before);
    w.ctx.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(60), gate).await.expect("the gate did not stop").unwrap();
}
