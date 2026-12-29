//! Work built on work that waits is checked at once, and lands after it.

use crate::batch_kit::{BATCH_TEST_LOCK, all_merged};
use crate::worker::{ConflictCfg, Hold, worker_cfg};
use crate::world::{World, spawn_scheduler, wait_until, world_batch};
use andaime_controller::run::{Check, RunEvent};
use andaime_store::{AttemptState, BatchState, TaskState};
use std::sync::atomic::Ordering;
use std::time::Duration;

// ---- work that builds on other waiting work --------------------------------------------------------

/// A is in the gate and its done-test hangs; B builds on it.
async fn world_of_two_steps() -> (World, [String; 2], [i64; 2], Hold) {
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    let hold = w.fake.set_hold("test a", 0);
    let (a, _, gate_a) = w.add_task("a", &["a.txt"], "a.txt", "a", "test a").await;
    let (b, _, gate_b) = w.add_task_on(&a, "b").await;
    (w, [a, b], [gate_a, gate_b], hold)
}

/// While A is still checked, B is checked on top of it. It lands after A, and only the check of what
/// lands together is run again.
#[tokio::test]
async fn work_on_waiting_work_is_checked_at_once_and_lands_after_it() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, hold) = world_of_two_steps().await;
    let head_a = w.bare.rev(&format!("refs/heads/task/{}", tasks[0]));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B passed", || async {
        w.ctx.store.gate_attempts(gates[1]).await.unwrap().iter().any(|a| a.state == AttemptState::Ready)
    })
    .await;
    assert_eq!(w.only_attempt(gates[1]).await.base_sha, Some(head_a), "it was checked on the work of A");
    assert_eq!(w.only_attempt(gates[0]).await.state, AttemptState::Running);
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(w.task_state(&tasks[1]).await, TaskState::Gate, "it does not land before A");
    hold.permits.add_permits(1);
    wait_until("both are merged", || all_merged(&w, &tasks)).await;
    assert_eq!(w.only_attempt(gates[1]).await.state, AttemptState::Merged, "what it passed stood");
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![tasks[1].clone()])]);
    let landed = async |gate: i64| w.ctx.store.gate_row(gate).await.unwrap().unwrap().commit_sha.unwrap();
    assert!(w.bare.contains(&landed(gates[0]).await, &landed(gates[1]).await));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B passed on top of A, and A is sent back. What B passed says nothing any more: it waits for A to
/// come back, and is checked on what A is then. Nobody blames B.
#[tokio::test]
async fn what_was_found_on_waiting_work_is_void_once_that_is_sent_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, hold) = world_of_two_steps().await;
    w.fake.fail_task_from_attempt(&tasks[0], 0, "cargo build");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B passed", || async {
        w.ctx.store.gate_attempts(gates[1]).await.unwrap().iter().any(|a| a.state == AttemptState::Ready)
    })
    .await;
    hold.permits.add_permits(1);
    wait_until("A is sent back, and B's attempt ends", || async {
        w.task_state(&tasks[0]).await == TaskState::SentBack
            && w.only_attempt(gates[1]).await.state == AttemptState::Superseded
    })
    .await;
    assert_eq!(w.only_attempt(gates[1]).await.cause, "below_moved");
    w.fake.fail_task_attempt_from.lock().unwrap().clear();
    let branch = format!("task/{}", tasks[0]);
    let mended = w.bare.commit_file(&branch, &branch, "a.txt", "a, mended");
    let data = w.ctx.store.task(&tasks[0]).await.unwrap().unwrap().data;
    assert!(w.ctx.store.claim_task(&tasks[0], "builder-01", data).await.unwrap());
    w.ctx.store.gate_enter(w.run_id, &tasks[0]).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("both are merged", || all_merged(&w, &tasks)).await;
    let attempts = w.ctx.store.gate_attempts(gates[1]).await.unwrap();
    assert_eq!(attempts.len(), 2, "it was not checked while A was away: {attempts:?}");
    let newest = attempts.iter().max_by_key(|a| a.id).unwrap();
    assert!(w.bare.contains(&mended, newest.base_sha.as_deref().unwrap()));
    assert_eq!(w.ctx.store.task(&tasks[1]).await.unwrap().unwrap().data.send_backs, 0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B's check fails, and it fails on the work of A alone too: that is neither B's fault nor main's. B is
/// not checked again on the same work of A, and lands once A is on main.
#[tokio::test]
async fn a_failure_that_the_work_below_has_too_blames_nobody() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, hold) = world_of_two_steps().await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.fail_task_from_attempt(&tasks[1], 0, "cargo build");
    *w.fake.fail_without.lock().unwrap() = Some(("nowhere.txt".into(), "cargo build".into()));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B's attempt ends", || async {
        w.ctx.store.gate_attempts(gates[1]).await.unwrap().iter().any(|a| a.state == AttemptState::Superseded)
    })
    .await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let attempt = w.only_attempt(gates[1]).await;
    assert_eq!(attempt.cause, "below_fails");
    assert!(attempt.reason.contains(&format!("fails on task/{}", tasks[0])), "{}", attempt.reason);
    w.fake.fail_task_attempt_from.lock().unwrap().clear();
    *w.fake.fail_without.lock().unwrap() = None;
    hold.permits.add_permits(1);
    wait_until("both are merged", || all_merged(&w, &tasks)).await;
    assert_eq!(w.ctx.store.task(&tasks[1]).await.unwrap().unwrap().data.send_backs, 0);
    let events = w.batch_events().await;
    assert!(!events.iter().any(|e| e.title.contains("red_main")), "nobody hears that main is red: {events:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B does not merge with what A has become: its builder hears at once with whose work.
#[tokio::test]
async fn a_conflict_with_waiting_work_is_told_at_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _, hold) = world_of_two_steps().await;
    *w.fake.conflict.lock().unwrap() = Some(ConflictCfg { branch: format!("task/{}", tasks[1]), stale_once: false });
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
    assert_eq!(w.task_state(&tasks[0]).await, TaskState::Gate);
    let reason = w.ctx.store.gate_reason(&tasks[1]).await.unwrap().unwrap();
    assert!(reason.contains(&format!("Merge task/{} into your branch", tasks[0])), "{reason}");
    hold.permits.add_permits(1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
