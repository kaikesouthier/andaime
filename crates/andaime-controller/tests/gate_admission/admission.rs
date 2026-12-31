//! Which entries the gate takes in, beside what, and on which worker.

use crate::worker::{WorkerCfg, worker_cfg};
use crate::world::{spawn_scheduler, wait_until, world};
use andaime_controller::run::gate::SlotTable;
use andaime_store::{AttemptState, BatchState, GateAttemptRow, LeaseMode, LeasePolicy, TaskState};
use std::time::Duration;

#[tokio::test]
async fn optimistic_running_writer_does_not_block_gate_entries() {
    let w = world(2, 1, LeasePolicy::Optimistic, vec![worker_cfg("w-01", 4), worker_cfg("w-02", 4)], &[]).await;
    let writer = w.add_running_task("writer", &["tests/test_core_lint.py"], LeaseMode::Optimistic).await;
    assert_eq!(w.task_state(&writer).await, TaskState::Running);
    let (a, ca, _) = w.add_task("a", &["tests/"], "a.txt", "a\n", LeaseMode::Optimistic).await;
    let (b, cb, _) = w.add_task("b", &["site/x"], "b.txt", "b\n", LeaseMode::Optimistic).await;
    let (c, cc, _) = w.add_task("c", &["tests/test_core_lint.py"], "c.txt", "c\n", LeaseMode::Optimistic).await;

    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("all overlapping optimistic gate entries merge while the writer runs", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.task_state(&writer).await, TaskState::Running, "the running writer was never paused or cancelled");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main) && w.bare.contains(&cc, &main));
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!(snapshot.skips.lease_overlap, 0, "no hard in-flight conflict: {snapshot:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Main moves while B, C and D are checked. None of them starts over: B is checked once more on
/// main as it is now, and what becomes ready meanwhile is checked beside it at once, for there is room.
#[tokio::test]
async fn what_passed_stays_passed_and_is_checked_beside_what_is_before_it() {
    let workers = ["w-01", "w-02", "w-03", "w-04"].map(|id| worker_cfg(id, 4)).to_vec();
    let w = world(4, 4, LeasePolicy::Legacy, workers, &[]).await;
    let start = w.fake.set_hold(None, "cargo build", 0);
    let [b_ends, c_ends, d_ends] =
        ["w-02", "w-03", "w-04"].map(|worker| w.fake.set_hold(Some(worker), "cargo build", 0));
    let (tasks, entries, commits) = w.add_tasks(&["a", "b", "c", "d"]).await;
    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("all four are checked", || async { start.waiting() == 4 }).await;
    // Holds every check that starts from here on: the batches'.
    let batch_check = w.fake.set_hold(None, "cargo build", 0);
    start.release();
    wait_until("A lands on the main it was built on", || async { w.merged(&tasks[..1]).await }).await;
    assert!(w.batches().await.is_empty(), "without another check");
    b_ends.release();
    wait_until("B is checked on the new main", || async { batch_check.waiting() == 1 }).await;
    for (ends, others) in [(c_ends, 2), (d_ends, 3)] {
        ends.release();
        wait_until("C is checked beside B, then D", || async { batch_check.waiting() == others }).await;
    }
    let mut members = Vec::new();
    for batch in w.batches().await {
        assert_eq!((batch.state, &batch.base_sha), (BatchState::Checking, &w.main()));
        members.push(w.members(batch.id).await);
    }
    assert_eq!(members, [tasks[1..2].to_vec(), tasks[2..3].to_vec(), tasks[3..].to_vec()]);
    batch_check.release();
    wait_until("all four merge", || async { w.merged(&tasks).await }).await;
    for (entry, commit) in entries.iter().zip(&commits) {
        assert_eq!(w.ctx.store.gate_attempts(*entry).await.unwrap().len(), 1, "each was checked by itself once");
        assert!(w.bare.contains(commit, &w.main()));
    }
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!((snapshot.cas_losses_external, snapshot.batch_tasks_landed), (0, 3));
    assert!(w.batches().await.iter().all(|b| b.state != BatchState::Failed));
    assert_eq!((snapshot.configured_batch_size, snapshot.effective_batch_size), (4, 4));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn resume_active_supersedes_duplicate_worker_attempts() {
    let w = world(2, 1, LeasePolicy::Legacy, vec![worker_cfg("w-01", 4), worker_cfg("w-02", 4)], &[]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", LeaseMode::Serial).await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", LeaseMode::Serial).await;
    // Two stored Running attempts both claim w-01: the first resumes, the duplicate is retired.
    let att_a = w.claim_running_attempt(ga, 0, "w-01", "dup-a").await;
    let att_b = w.claim_running_attempt(gb, 1, "w-01", "dup-b").await;
    let (handle, _metrics) = spawn_scheduler(&w);
    wait_until("both tasks merge after the duplicate worker attempt is superseded", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    // Whichever lands last has its attempt written down a moment after its task.
    wait_until("both attempts are written down as merged", || async {
        let merged = |rows: Vec<GateAttemptRow>| rows.iter().any(|x| x.state == AttemptState::Merged);
        merged(w.ctx.store.gate_attempts(ga).await.unwrap()) && merged(w.ctx.store.gate_attempts(gb).await.unwrap())
    })
    .await;
    // The first resumes. Where the other one lands before it, it begins anew on the new main, and that is all.
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let first = attempts_a.iter().find(|x| x.id == att_a.id).expect("the first row");
    assert_ne!(first.cause, "worker_conflict", "{attempts_a:?}");
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    let dup = attempts_b.iter().find(|x| x.id == att_b.id).expect("duplicate row");
    assert_eq!(
        (dup.state, dup.cause.as_str()),
        (AttemptState::Superseded, "worker_conflict"),
        "the duplicate stored Running attempt on w-01 is superseded, never queued twice: {attempts_b:?}"
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let abandoned = w.fake.abandoned.lock().unwrap().clone();
    assert!(
        abandoned.iter().any(|(worker, prefix)| worker == "w-01" && prefix.starts_with(&format!("gate.{b}.{gb}.0."))),
        "the duplicate's open exec prefix was abandoned: {abandoned:?}"
    );
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The queue never runs dry: C takes the slot A left, and D waits for the next one. When B ends,
/// its slot is for the batch that lands it. Were D to take it, what is ready would wait for ever.
#[tokio::test]
async fn a_batch_takes_the_next_free_slot_and_other_attempts_go_on_beside_it() {
    let w = world(2, 2, LeasePolicy::Legacy, vec![worker_cfg("w-01", 4), worker_cfg("w-02", 4)], &[]).await;
    let first = w.fake.set_hold(None, "cargo build", 0);
    let b_ends = w.fake.set_hold(Some("w-02"), "cargo build", 0);
    let (tasks, entries, _) = w.add_tasks(&["a", "b", "c", "d"]).await;
    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("A and B are checked", || async { first.waiting() == 2 }).await;
    // Holds every check that starts from here on, the batch's too.
    let later = w.fake.set_hold(None, "cargo build", 0);
    first.release();
    wait_until("A lands and C takes its slot", || async { later.waiting() == 1 }).await;
    assert!(w.merged(&tasks[..1]).await);
    b_ends.release();
    wait_until("B is checked on the new main beside C", || async { later.waiting() == 2 }).await;
    let batches = w.batches().await;
    assert_eq!(batches.len(), 1);
    assert_eq!(w.members(batches[0].id).await, tasks[1..2]);
    assert!(w.ctx.store.gate_attempts(entries[3]).await.unwrap().is_empty(), "D waits for the next slot");
    later.release();
    wait_until("all four merge", || async { w.merged(&tasks).await }).await;
    for entry in entries {
        assert_eq!(w.ctx.store.gate_attempts(entry).await.unwrap().len(), 1, "each was checked by itself once");
    }
    assert!(metrics.snapshot(&SlotTable::default()).batches_landed >= 1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The calls of agents fill the only worker. Nothing tells the gate when they end, and here no
/// maintenance pass comes to its help: it looks for room by itself.
#[tokio::test]
async fn the_gate_finds_room_on_a_worker_that_empties_silently() {
    let w = world(1, 1, LeasePolicy::Legacy, vec![WorkerCfg { busy: 4, ..worker_cfg("w-01", 4) }], &[]).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", LeaseMode::Serial).await;
    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("the entry finds no room", || async {
        let skips = metrics.snapshot(&SlotTable::default()).skips;
        skips.headroom + skips.capacity >= 1
    })
    .await;
    assert!(w.ctx.store.gate_attempts(ga).await.unwrap().is_empty());
    w.fake.workers.lock().unwrap()[0].busy = 0;
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
