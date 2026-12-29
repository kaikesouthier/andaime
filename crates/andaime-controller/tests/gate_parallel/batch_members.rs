//! Who cannot be merged leaves its group, and the others go on.

use crate::batch_kit::{
    BATCH_TEST_LOCK, all_merged, all_ready, five_in_line, landed_in_one_go, world_of_five, world_of_four,
};
use crate::worker::{ConflictCfg, worker_cfg};
use crate::world::{fresh_ctx, spawn_scheduler, wait_until, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::{Check, RunEvent};
use andaime_store::{AttemptState, BatchLeftOut, BatchState, TaskData, TaskState};
use serde_json::Value;
use std::time::Duration;

/// B cannot be merged after A. A goes on and lands without it; then B is merged with main itself, and
/// that conflict is for its agent to resolve.
#[tokio::test]
async fn a_member_that_conflicts_lets_the_others_land_and_is_sent_back_only_for_main() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let main = w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    w.fake.conflict_after_main_moves(&format!("task/{b}"), &main);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A lands and B is sent back with the conflict", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::SentBack
    })
    .await;
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && !w.bare.contains(&cb, &main));
    let expected = [(BatchState::Merged, vec![a.clone()]), (BatchState::Superseded, vec![b.clone()])];
    assert_eq!(w.batches_of().await, expected);
    let batches = w.batches().await;
    let left = |with_main, with: &[&String]| BatchLeftOut {
        task_id: b.clone(),
        gate_id: gb,
        attempt_id: batches[0].binding.left_out[0].attempt_id,
        with_main,
        with: with.iter().map(|task| (*task).clone()).collect(),
        files: vec!["app.py".into()],
    };
    assert_eq!(batches[0].binding.left_out, [left(false, &[&a])]);
    let alone = format!("conflict: {b} conflicts with main in app.py");
    assert!(batches[1].binding.left_out.is_empty() && batches[1].reason == alone, "{}", batches[1].reason);
    assert_eq!(w.fake.ran_commands(), ["cargo build"], "nothing is checked before everything is merged");
    assert_eq!(w.only_attempt(ga).await.state, AttemptState::Merged);
    let sent_back = w.only_attempt(gb).await;
    assert_eq!((sent_back.state, sent_back.cause.as_str()), (AttemptState::SentBack, "conflict"));
    let reason = w.ctx.store.gate_reason(&b).await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "{reason}");
    let task_b = w.ctx.store.task(&b).await.unwrap().unwrap();
    assert_eq!((task_b.data.send_backs, task_b.data.conflict_send_backs), (1, 1));
    // The file counts as crowded from when B fell out, and only once for both.
    let book: Value = serde_json::from_str(&w.ctx.store.meta("crowded.demo").await.unwrap().unwrap()).unwrap();
    let clashes = book["app.py"]["clashes"].as_array().unwrap();
    assert_eq!((clashes.len(), clashes[0][1].as_str()), (1, Some(b.as_str())), "{book}");
    assert!(clashes[0][0].as_i64().unwrap() <= batches[1].created_at, "{book}");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_failed, snapshot.batches_landed), (0, 1));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The second of five does not merge with the first. The other three are merged after the first one all
/// the same: one batch, checked once, lands the four of them.
#[tokio::test]
async fn a_batch_goes_on_without_the_member_that_does_not_fit() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates) = five_in_line(2, 5).await;
    w.fake.clash(&tasks[1], &w.bare.rev(&format!("refs/heads/task/{}", tasks[0])));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the second is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
    let fit = [&tasks[0], &tasks[2], &tasks[3], &tasks[4]];
    landed_in_one_go(&w, &fit).await;
    let left = &w.batches().await[0].binding.left_out;
    assert_eq!((left.len(), &left[0].task_id, left[0].with_main), (1, &tasks[1], false));
    assert_eq!((left[0].with.as_slice(), left[0].files.as_slice()), (&tasks[..1], &["app.py".to_owned()][..]));
    // It waited for the first to land, and only main itself sent it back.
    assert_eq!(w.batches_of().await[1..], [(BatchState::Superseded, vec![tasks[1].clone()])]);
    assert_eq!(w.only_attempt(gates[1]).await.cause, "conflict");
    for task in fit {
        assert_eq!((w.task_state(task).await, w.send_backs(task).await), (TaskState::Merged, 0));
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The first conflicts with main: its agent hears it while the others are still merged. The fourth takes
/// its place, and does not fit either: it is named with the one that changed the file, and the fifth comes.
#[tokio::test]
async fn who_conflicts_with_main_goes_back_at_once_and_the_next_in_line_comes_in() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = five_in_line(1, 3).await;
    w.fake.clash(&tasks[0], &w.main());
    w.fake.clash(&tasks[3], &w.bare.rev(&format!("refs/heads/task/{}", tasks[2])));
    let third = w.ctx.store.task(&tasks[2]).await.unwrap().unwrap();
    let data = TaskData { actual_files: vec!["c.txt".into(), "app.py".into()], ..third.data };
    w.ctx.store.set_task_data(&tasks[2], &data).await.unwrap();
    let hold = w.fake.set_repo_hold(&format!("task/{}", tasks[2]), 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first is back while the third is merged", || async {
        w.fake.repo_hold_waiting() == 1 && w.task_state(&tasks[0]).await == TaskState::SentBack
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Constructing, tasks[1..4].to_vec())]);
    hold.permits.add_permits(10);
    let fit = [&tasks[1], &tasks[2], &tasks[4]];
    wait_until("the others are merged", || all_merged(&w, &tasks[1..3])).await;
    landed_in_one_go(&w, &fit).await;
    let left = &w.batches().await[0].binding.left_out;
    let of = |i: usize| (left[i].task_id.clone(), left[i].with_main, left[i].with.clone());
    assert_eq!((left.len(), of(0)), (2, (tasks[0].clone(), true, Vec::new())));
    assert_eq!(of(1), (tasks[3].clone(), false, vec![tasks[2].clone()]));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: what had passed waited two hours for its turn, only to hear that it does not merge with main.
/// Two are checked, and three wait when main moves in the files of all three.
#[tokio::test]
async fn who_waits_for_its_turn_hears_at_once_that_it_conflicts_with_main() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(1, 2, vec![build], None, workers).await;
    let (tasks, gates) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.json"]).await;
    let third = w.ctx.store.task(&tasks[2]).await.unwrap().unwrap();
    let told = TaskData { conflict_send_backs: 1, ..third.data };
    w.ctx.store.set_task_data(&tasks[2], &told).await.unwrap();
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first two are checked", || async { w.fake.batch_hold_waiting() == 1 }).await;
    assert_eq!(w.batches_of().await, [(BatchState::Checking, tasks[..2].to_vec())]);

    for file in ["c.txt", "d.txt", "e.json"] {
        w.bare.commit_file(MAIN, &w.main(), file, "another\n");
    }
    w.ctx.emit(RunEvent::Gate);
    wait_until("the fourth is back", || async { w.task_state(&tasks[3]).await == TaskState::SentBack }).await;
    assert_eq!(w.fake.batch_hold_waiting(), 1, "nobody's turn came meanwhile");
    let attempt = w.only_attempt(gates[3]).await;
    assert_eq!((attempt.cause.as_str(), w.send_backs(&tasks[3]).await), ("conflict", 1));
    assert!(attempt.reason.contains("into main conflicts in: d.txt"), "{}", attempt.reason);
    for (task, why) in [(&tasks[2], "it was told once before"), (&tasks[4], "a worker may merge it by key")] {
        assert_eq!(w.task_state(task).await, TaskState::Gate, "{why}");
    }
    hold.permits.add_permits(10);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The controller stops while the second is merged, which does not fit, and in another world after it
/// left. The same batch goes on where it was, and the second is not tried on the same main again.
#[tokio::test]
async fn a_batch_that_somebody_left_goes_on_after_a_restart() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    for held in [1, 2] {
        let (w, tasks, _) = five_in_line(2, 5).await;
        w.fake.clash(&tasks[1], &w.bare.rev(&format!("refs/heads/task/{}", tasks[0])));
        let hold = w.fake.set_repo_hold(&format!("task/{}", tasks[held]), 0);
        let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
        wait_until("one is being merged", || async { w.fake.repo_hold_waiting() == 1 }).await;
        w.ctx.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
        let batch = &w.batches().await[0];
        assert_eq!((batch.step, batch.branch_pending, batch.binding.left_out.len()), (1, true, held - 1));

        w.fake.clear_repo_hold();
        hold.permits.add_permits(10);
        let ctx = fresh_ctx(&w);
        let (handle, _metrics, _control) = spawn_scheduler(&w, ctx.clone(), None, None, None);
        wait_until("the second is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
        let fit = [&tasks[0], &tasks[2], &tasks[3], &tasks[4]].map(String::clone);
        let expected = [(BatchState::Merged, fit.to_vec()), (BatchState::Superseded, vec![tasks[1].clone()])];
        assert_eq!(w.batches_of().await, expected);
        assert_eq!(w.runs_in(batch.id, "cargo build"), 1);
        ctx.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
}

/// Two batches are merged at once. Who could take the place of one that leaves the first is in the second
/// by then: it stays there, and nobody is in two.
#[tokio::test]
async fn nobody_takes_a_place_who_is_in_the_batch_beside() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(2).await;
    w.fake.clash(&tasks[1], &w.bare.rev(&format!("refs/heads/task/{}", tasks[0])));
    let merge = w.fake.set_repo_hold(&format!("task/{}", tasks[1]), 0);
    let builds = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the second batch is checked", || async {
        w.fake.repo_hold_waiting() == 1 && w.fake.batch_hold_waiting() == 1
    })
    .await;
    let spares: Vec<String> = w.batches().await[0].binding.spares.iter().map(|spare| spare.task_id.clone()).collect();
    assert_eq!(spares, tasks[2..], "they were free when the first one began");
    merge.permits.add_permits(10);
    wait_until("the first batch is checked too", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [(BatchState::Checking, tasks[..1].to_vec()), (BatchState::Checking, tasks[2..].to_vec())];
    assert_eq!(w.batches_of().await, expected);
    builds.permits.add_permits(10);
    wait_until("the second is sent back", || async { w.task_state(&tasks[1]).await == TaskState::SentBack }).await;
    wait_until("the others are merged", || async {
        all_merged(&w, &tasks[..1]).await && all_merged(&w, &tasks[2..]).await
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// D passed with C, but git cannot merge it with what landed meanwhile. C lands without it and without
/// another long check, and D goes back with the conflict.
#[tokio::test]
async fn a_carried_batch_lands_without_the_member_that_conflicts() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates, _last) = world_of_five(2).await;
    // The second one is held by itself, so it comes to its long check after the first.
    let merge = w.fake.set_repo_hold(&format!("task/{}", tasks[2]), 0);
    let first = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first batch is checked", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let second = w.fake.set_batch_hold("cargo build", 0);
    merge.permits.add_permits(1);
    wait_until("the second one is checked too", || async { w.fake.batch_hold_waiting() == 1 }).await;
    *w.fake.conflict.lock().unwrap() = Some(ConflictCfg { branch: format!("task/{}", tasks[3]), stale_once: false });
    first.permits.add_permits(1);
    wait_until("the first one landed", || async { w.batches().await.iter().any(|b| b.state == BatchState::Merged) })
        .await;
    second.permits.add_permits(1);
    wait_until("C is merged and D is sent back", || async {
        w.task_state(&tasks[2]).await == TaskState::Merged && w.task_state(&tasks[3]).await == TaskState::SentBack
    })
    .await;
    let expected = [
        (BatchState::Merged, tasks[..2].to_vec()),
        (BatchState::Superseded, tasks[2..].to_vec()),
        (BatchState::Merged, tasks[2..3].to_vec()),
        (BatchState::Superseded, tasks[3..].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    let batches = w.batches().await;
    let builds: Vec<usize> = batches.iter().map(|b| w.runs_in(b.id, "cargo build")).collect();
    assert_eq!(builds, [1, 1, 0, 0], "C had its long check pass already");
    assert_eq!(w.only_attempt(gates[3]).await.cause, "conflict");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
