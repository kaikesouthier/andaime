//! Groups beside one another, and what of them is carried when main moves.

use crate::batch_kit::{
    BATCH_TEST_LOCK, all_merged, all_ready, four_ready, lint_and_build, world_of_five, world_of_four,
};
use crate::worker::worker_cfg;
use crate::world::{fresh_ctx, spawn_scheduler, wait_until, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::{Check, RunCtx, RunEvent};
use andaime_store::{AttemptState, BatchState, TaskState};
use std::sync::Arc;
use std::time::Duration;

/// Seen live: a gate with eight places had six groups of one or two changes in a check of twenty minutes, and
/// fourteen changes waited up to three quarters of an hour for a look of three minutes. Each group that ended
/// left its place to the next small one, as nothing else had got ready.
#[tokio::test]
async fn a_small_group_leaves_the_last_place_to_what_waits_for_its_first_look() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(2, 3, lint_and_build(), None, workers).await;
    let (first, _) = all_ready(&w, &["a.txt"]).await;
    let mut three = Vec::new();
    for file in ["b.txt", "c.txt", "d.txt"] {
        three.push(w.add_task(file, &[file], file, "x\n", "").await.0);
    }
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);

    wait_until("both places are in the long check", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [(BatchState::Checking, first.clone()), (BatchState::Checking, three.clone())];
    assert_eq!(w.batches_of().await, expected, "the three were looked at one after the other, and go together");
    hold.permits.add_permits(10);
    let all = [first, three].concat();
    wait_until("all four are merged", || all_merged(&w, &all)).await;
    w.ctx.shutdown.cancel();
    handle.await.unwrap();
}

/// Seen live: groups of one or two changes, the parts of groups that had failed, held all eight places for an
/// hour, and 54 changes waited for a first look of minutes. So the groups that followed were as small.
#[tokio::test]
async fn groups_leave_half_of_the_places_to_what_waits_for_its_first_look() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=6).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 2, lint_and_build(), None, workers).await;
    let (ready, _) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"]).await;
    let looks = w.fake.set_hold("test new", 0);
    let mut new = Vec::new();
    for file in ["g.txt", "h.txt"] {
        new.push(w.add_task(file, &[file], file, "x\n", "test new").await.0);
    }
    let builds = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);

    wait_until("all four places are taken", || async { w.fake.batch_hold_waiting() + w.fake.hold_waiting() == 4 })
        .await;
    assert_eq!(w.fake.hold_waiting(), 2, "both new ones are looked at, though a third group could have begun");
    // Nobody waits for a first look any more: the third group takes the next place, whoever leaves it.
    looks.permits.add_permits(10);
    wait_until("the third group is checked too", || async { w.fake.batch_hold_waiting() >= 3 }).await;
    builds.permits.add_permits(10);
    let all = [ready, new].concat();
    wait_until("all eight are merged", || all_merged(&w, &all)).await;
    w.ctx.shutdown.cancel();
    handle.await.unwrap();
}

/// Two batches are checked at once on the same main. One lands; the other passed too, and lands on what
/// that one left with the short check alone. The next work is checked in full on all of it.
#[tokio::test]
async fn batches_are_checked_side_by_side_and_what_lost_main_is_carried() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, (last, last_hold)) = world_of_five(2).await;
    let main = w.main();
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [(BatchState::Checking, tasks[..2].to_vec()), (BatchState::Checking, tasks[2..].to_vec())];
    assert_eq!(w.batches_of().await, expected);
    assert!(w.batches().await.iter().all(|b| b.base_sha == main), "both stand on main");
    hold.permits.add_permits(10);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;

    let of = w.batches_of().await;
    let states = |of: &[(BatchState, Vec<String>)]| of.iter().map(|(state, _)| *state).collect::<Vec<_>>();
    assert_eq!(of.len(), 3, "{of:?}");
    assert_eq!(of[2].0, BatchState::Merged);
    let lost = of[..2].iter().position(|(state, _)| *state == BatchState::Superseded).expect("one lost main");
    assert_eq!((states(&of[1 - lost..2 - lost]), &of[lost].1), (vec![BatchState::Merged], &of[2].1));
    let batches = w.batches().await;
    let carried = &batches[2];
    assert_eq!(batches[lost].base_sha, main);
    assert_eq!((w.runs_in(carried.id, "cargo clippy"), w.runs_in(carried.id, "cargo build")), (1, 0));
    let build = carried.checks.iter().find(|c| c.name == "build").unwrap();
    assert!(build.state == "queued" && build.detail.starts_with("it passed on main as it was"), "{build:?}");
    for (task, gate) in tasks.iter().zip(gates) {
        let attempt = w.only_attempt(gate).await;
        assert_eq!((attempt.state, attempt.moves, w.send_backs(task).await), (AttemptState::Merged, 0, 0));
    }

    last_hold.permits.add_permits(1);
    wait_until("the fifth is merged", || async { w.task_state(&last).await == TaskState::Merged }).await;
    let batches = w.batches().await;
    assert_eq!((batches.len(), w.runs_in(batches[3].id, "cargo build")), (4, 1), "it is checked in full");
    assert_eq!(batches[3].base_sha, batches[2].head_sha.clone().unwrap());
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// What is carried lost main once. A batch that passes meanwhile waits for it, and is carried itself
/// then: else what is carried would begin again whenever another one lands.
#[tokio::test]
async fn a_batch_that_passes_lets_the_carried_one_land_first() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=5).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(6, 2, lint_and_build(), None, workers).await;
    let (tasks, _) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"]).await;
    let _last = w.fake.set_hold("test g", 0);
    w.add_task("g", &["g.txt"], "g.txt", "g\n", "test g").await;
    // The third one is held by itself, so it comes to its long check after the others.
    let merge = w.fake.set_repo_hold(&format!("task/{}", tasks[4]), 0);
    let builds = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("two batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let third = w.fake.set_batch_hold("cargo build", 0);
    merge.permits.add_permits(1);
    wait_until("the third one is checked too", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let state = async |i: usize| w.batches().await.get(i).map(|b| b.state);
    let count = async |state: BatchState| w.batches().await.iter().filter(|b| b.state == state).count();

    let lint = w.fake.set_batch_hold("cargo clippy", 0);
    builds.permits.add_permits(1);
    wait_until("one landed, and one is carried", || async {
        w.fake.batch_hold_waiting() == 1 && count(BatchState::Merged).await == 1
    })
    .await;
    let main = w.main();
    third.permits.add_permits(1);
    wait_until("the third one passed", || async { count(BatchState::Ready).await == 1 }).await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((w.main(), state(3).await), (main, Some(BatchState::Checking)), "the carried one goes first");
    lint.permits.add_permits(10);
    wait_until("all six are merged", || all_merged(&w, &tasks)).await;
    assert_eq!((state(3).await, state(4).await), (Some(BatchState::Merged), Some(BatchState::Merged)));
    let batches = w.batches().await;
    let builds: Vec<usize> = batches.iter().map(|b| w.runs_in(b.id, "cargo build")).collect();
    assert_eq!(builds, [1, 1, 1, 0, 0]);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Nothing else is in the gate: what passed and lost main is checked in full, for nobody else would.
#[tokio::test]
async fn the_last_batch_of_all_is_not_carried() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 2, lint_and_build(), None, workers).await;
    let (tasks, _) = four_ready(&w).await;
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    hold.permits.add_permits(10);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batches = w.batches().await;
    assert_eq!((batches.len(), batches[2].state), (3, BatchState::Merged));
    assert_eq!(w.runs_in(batches[2].id, "cargo build"), 1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B is at fault. The batch beside its own goes on as if nothing had happened.
#[tokio::test]
async fn a_batch_that_fails_leaves_the_one_beside_it_alone() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates) = world_of_four(2).await;
    w.fake.fail_batches_with("b.txt", "cargo build");
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("B is sent back", || async {
        w.task_state(&tasks[1]).await == TaskState::SentBack && w.fake.batch_hold_waiting() == 2
    })
    .await;
    let mut of = w.batches_of().await;
    of.sort_by_key(|(_, members)| (std::cmp::Reverse(members.len()), members.clone()));
    let expected = [
        (BatchState::Failed, tasks[..2].to_vec()),
        (BatchState::Checking, tasks[2..].to_vec()),
        (BatchState::Checking, tasks[..1].to_vec()),
        (BatchState::Failed, tasks[1..2].to_vec()),
    ];
    assert_eq!(of, expected);
    hold.permits.add_permits(10);
    let others = [&tasks[0], &tasks[2], &tasks[3]].map(String::clone);
    wait_until("the others are merged", || all_merged(&w, &others)).await;
    for i in [0, 2, 3] {
        let attempt = w.only_attempt(gates[i]).await;
        assert_eq!((attempt.state, attempt.moves), (AttemptState::Merged, 0));
        assert_eq!(w.send_backs(&tasks[i]).await, 0);
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Main fails the check by itself under both batches. Nobody is blamed or searched for, nothing is put
/// beside them, and everything lands once somebody mended main.
#[tokio::test]
async fn batches_side_by_side_on_a_broken_main_blame_nobody() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(2).await;
    w.fake.fail_without("mended.txt", "cargo build");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let red = [(BatchState::Superseded, tasks[..2].to_vec()), (BatchState::Superseded, tasks[2..].to_vec())];
    wait_until("both found it out", || async { w.batches_of().await == red }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.batches_of().await, red, "the same again only fails again");
    let told = w.batch_events().await.iter().filter(|e| e.title == "gate.baseline_red_main").count();
    assert_eq!(told, 1, "once for each main");
    w.bare.commit_file(MAIN, &w.main(), "mended.txt", "x\n");
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    for task in &tasks {
        assert_eq!(w.send_backs(task).await, 0);
    }
    assert!(w.batches_of().await.iter().all(|(state, _)| *state != BatchState::Failed));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The controller stops while two are checked, and again while what lost main is carried. The first two
/// go on with what they had. That something passed is forgotten: its long check runs then.
#[tokio::test]
async fn batches_side_by_side_go_on_after_a_restart() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _, _last) = world_of_five(2).await;
    let _hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let before: Vec<i64> = w.batches().await.iter().map(|b| b.id).collect();
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Those two did that check already, so only the one that is carried is held.
    let lint = w.fake.set_batch_hold("cargo clippy", 0);
    let ctx = fresh_ctx(&w);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
    wait_until("one landed, and the other is carried", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let batches = w.batches().await;
    assert_eq!(batches[..2].iter().map(|b| b.id).collect::<Vec<_>>(), before);
    assert_eq!((batches.len(), batches[2].state), (3, BatchState::Checking));
    ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    w.fake.clear_batch_hold();
    lint.permits.add_permits(10);
    let ctx = fresh_ctx(&w);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batches = w.batches().await;
    assert_eq!((batches.len(), batches[2].state), (3, BatchState::Merged));
    assert_eq!(w.runs_in(batches[2].id, "cargo build"), 1);
    ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The owner changes the checks while a batch is checked: it begins again with the new ones, and the old
/// ones do not go on on its worker.
#[tokio::test]
async fn what_runs_of_a_batch_that_is_given_up_stops() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(4).await;
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the batch is checked", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let first = w.batches().await.remove(0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    w.fake.clear_batch_hold();
    hold.permits.add_permits(10);
    let mut settings = (*w.ctx.settings).clone();
    settings.checks.push(Check { name: "new".into(), command: "true".into(), timeout_secs: 60, ..Check::default() });
    let ctx = RunCtx { settings: Arc::new(settings), ..fresh_ctx(&w) };
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    assert_eq!(w.ctx.store.gate_batch(first.id).await.unwrap().unwrap().state, BatchState::Superseded);
    let stopped = (first.worker_id.unwrap(), format!("batch.{}.", first.id));
    assert!(w.fake.abandoned.lock().unwrap().contains(&stopped));
    ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
