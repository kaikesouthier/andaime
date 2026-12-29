//! A group that fails is parted until the one at fault is found.

use crate::batch_kit::{
    BATCH_TEST_LOCK, all_merged, all_ready, build_check, lint_and_build, world_of_five, world_of_four,
};
use crate::worker::{is_on_main, is_second_run, worker_cfg};
use crate::world::{fresh_ctx, spawn_scheduler, wait_until, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::Check;
use andaime_controller::run::gate::ExecCall;
use andaime_store::{AttemptState, BatchState, TaskState};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Four passed by themselves, and together they fail because of D. Both halves are checked at once, and
/// so are the parts of the one that fails: D goes back while the others are still checked, and hears
/// what it does not fit with. Nobody else loses anything.
#[tokio::test]
async fn a_failed_batch_is_parted_and_only_the_one_at_fault_is_sent_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, gates) = world_of_four(4).await;
    w.fake.fail_batches_with("d.txt", "cargo build");
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("D is sent back while the others are checked", || async {
        w.task_state(&tasks[3]).await == TaskState::SentBack && w.fake.batch_hold_waiting() == 2
    })
    .await;
    let expected = [
        (BatchState::Failed, tasks.to_vec()),
        (BatchState::Checking, tasks[..2].to_vec()),
        (BatchState::Failed, tasks[2..].to_vec()),
        (BatchState::Checking, tasks[2..3].to_vec()),
        (BatchState::Failed, tasks[3..].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    hold.permits.add_permits(10);
    wait_until("the others are merged", || all_merged(&w, &tasks[..3])).await;

    let [a, b, c, d] = &tasks;
    let first = &w.batches().await[0];
    let failed = format!("`build` failed on main merged with {a}, {b}, {c}, {d}");
    assert!(first.reason.contains(&failed), "{}", first.reason);
    assert!(first.reason.contains("exit code 1") && first.reason.contains("failing check"), "{}", first.reason);
    let main = w.main();
    let on_main = ["a.txt", "b.txt", "c.txt", "d.txt"].map(|file| w.bare.has_file(&main, file));
    assert_eq!(on_main, [true, true, true, false]);
    for (task, gate) in tasks.iter().zip(gates).take(3) {
        assert_eq!((w.only_attempt(gate).await.state, w.send_backs(task).await), (AttemptState::Merged, 0));
    }
    let sent_back = w.only_attempt(gates[3]).await;
    assert_eq!((sent_back.state, sent_back.cause.as_str()), (AttemptState::SentBack, "check"));
    let reason = w.ctx.store.gate_reason(d).await.unwrap().unwrap();
    assert!(reason.contains("`build` failed on main merged with your branch"), "{reason}");
    assert!(reason.contains("merge main into your branch"), "{reason}");
    assert_eq!(w.send_backs(d).await, 1);
    let events = w.batch_events().await;
    let title = format!("Checked together, {a}, {b}, {c}, {d} did not pass");
    assert!(events.iter().any(|e| e.title == title && e.level == andaime_store::Level::Note), "{events:?}");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_failed, snapshot.batches_landed), (3, 2));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The output names a test that is called like B's file: B is parted off at once, not half by half.
#[tokio::test]
async fn the_one_a_failure_names_is_parted_off_first() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 4, vec![build], None, workers).await;
    let (tasks, _) = all_ready(&w, &["a.txt", "billing_invoice_number.txt", "c.txt", "d.txt"]).await;
    w.fake.fail_batches_with("billing_invoice_number.txt", "cargo build");
    *w.fake.failure.lock().unwrap() = "FAIL: test_billing_invoice_number\nAssertionError: 7 != 8".into();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let others = [&tasks[0], &tasks[2], &tasks[3]].map(String::clone);
    wait_until("B is sent back and the others are merged", || async {
        w.task_state(&tasks[1]).await == TaskState::SentBack && all_merged(&w, &others).await
    })
    .await;
    let expected = [
        (BatchState::Failed, tasks.clone()),
        (BatchState::Merged, others.to_vec()),
        (BatchState::Failed, tasks[1..2].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a group of three failed a check of a quarter of an hour in one test file, and each part of it ran all
/// of the check again. The group's run said of all other tests that they pass with everybody's work. So the parts
/// run the one file, and only the one at fault goes back.
#[tokio::test]
async fn a_part_of_a_failed_group_runs_only_what_failed_for_the_group() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let all = "cargo build $CHECK_ONLY";
    let part = format!("export CHECK_ONLY='test_door.py'\n{all}");
    let build = Check { name: "build".into(), command: all.into(), timeout_secs: 600, ..Check::default() };
    let workers = (1..=5).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(5, 4, vec![build], None, workers).await;
    w.bare.commit_file(MAIN, &w.main(), "test_door.py", "pass\n");
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let runs = |command: &str| {
        let ran = w.fake.ran();
        let mine = |c: &&ExecCall| c.id.starts_with("batch.") && c.input["command"].as_str() == Some(command);
        ran.iter().filter(mine).filter(|c| !is_on_main(c) && !is_second_run(c)).count()
    };
    // One that passes says how many tests there are.
    let (z, ..) = w.add_task("z", &["z.txt"], "z.txt", "z\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
    wait_until("Z merges", || all_merged(&w, std::slice::from_ref(&z))).await;
    handle.abort();
    let _ = handle.await;
    assert_eq!(runs(all), 1);

    // Something else is checked after them, for as long as this takes.
    let hold = w.fake.set_hold("pytest -q", 0);
    let (e, ..) = w.add_task("e", &["e.txt"], "e.txt", "e\n", "pytest -q").await;
    // The first lands on the main it was checked on, and the others go together on the main that has it.
    let mut tasks = Vec::new();
    for (file, slot) in ["f.txt", "a.txt", "b.txt", "c.txt", "d.txt"].into_iter().zip(0..) {
        let (task, _, gate) = w.add_task(file, &[file], file, "x\n", "").await;
        let worker = format!("w-0{}", slot + 1);
        w.manual_ready_attempt(gate, &task, 0, slot, &worker, vec![build_check()], None, 0).await;
        tasks.push(task);
    }
    *w.fake.failure.lock().unwrap() =
        "FAIL: test_door.py (exit 1)\n  AssertionError: shut\ntest result: FAILED. 4 passed; 1 failed".into();
    w.fake.fail_batches_with("d.txt", all);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("D is sent back and the others are merged", || async {
        w.task_state(&tasks[4]).await == TaskState::SentBack && all_merged(&w, &tasks[..4]).await
    })
    .await;
    // The group, and then its halves, and then the parts of the one that failed.
    let ran: Vec<_> = w.fake.ran().into_iter().map(|c| (c.id, c.input["command"].clone())).collect();
    assert_eq!((runs(all), runs(&part)), (2, 4), "{ran:#?}");
    let landed: Vec<_> = w.batches().await.into_iter().filter(|b| b.state == BatchState::Merged).collect();
    let said = landed.iter().filter(|b| b.checks[0].detail.contains("all others passed with it")).count();
    assert!(said > 0, "{landed:?}");
    let reason = w.ctx.store.gate_reason(&tasks[4]).await.unwrap().unwrap();
    assert!(reason.contains("AssertionError: shut") && reason.contains("your branch"), "{reason}");

    // What nobody ran before is run in full, after what failed for others lately.
    hold.permits.add_permits(10);
    wait_until("E merges", || all_merged(&w, std::slice::from_ref(&e))).await;
    assert_eq!((runs(all), runs(&part)), (3, 5));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Four changes fail the long check, which nobody asked before their groups, and hear that this was the
/// first time. However many groups failed: D leaves that check to its group too, and it runs once for it. An
/// attempt that ran it would hold a place for as long, and the group would need it once more.
#[tokio::test]
async fn where_most_groups_fail_the_long_check_still_runs_once_for_a_change() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true), worker_cfg("w-03", 4, true)];
    let w = world_batch(3, 3, lint_and_build(), None, workers).await;
    let mut bad = Vec::new();
    for n in 0..4 {
        let file = format!("bad-{n}.txt");
        let (id, _, _) = w.add_task(&format!("bad-{n}"), &[&file], &file, "b\n", "").await;
        w.fake.fail_batches_with(&file, "cargo build");
        let (handle, _metrics, _control) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
        wait_until("it is sent back", || async { w.task_state(&id).await == TaskState::SentBack }).await;
        handle.abort();
        let _ = handle.await;
        bad.push(id);
    }
    assert!(w.batches_of().await.iter().all(|(state, _)| *state == BatchState::Failed));
    for id in &bad {
        let reason = w.ctx.store.gate_reason(id).await.unwrap().unwrap();
        assert!(reason.contains("ran for the first time on your work"), "{reason}");
        assert!(!reason.contains("Your branch passed on main"), "{reason}");
    }

    let before = w.batches().await.len();
    let builds = || w.fake.ran_commands().iter().filter(|c| *c == "cargo build").count();
    let built = builds();
    let (d, _, gd) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
    wait_until("D merges", || async { w.task_state(&d).await == TaskState::Merged }).await;
    assert_eq!((w.batches().await.len(), builds()), (before + 1, built + 1));
    let checks = w.only_attempt(gd).await.checks;
    let states: Vec<&str> = checks.iter().map(|c| c.state.as_str()).collect();
    assert_eq!(states[..2], ["pass", "queued"], "{checks:?}");
    handle.abort();
    let _ = handle.await;
}

/// Seen live: six changes in one group, one of them breaks the tests of its own files, and more wait
/// behind them. Six, three, two and one were checked one after the other, ten minutes each, and nothing
/// landed. Now the first failure names the one at fault. It is checked alone beside the other five, and
/// the next group is beside them all the time.
#[tokio::test]
async fn one_bad_change_in_six_holds_nobody_up() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 6, lint_and_build(), None, workers).await;
    let bad = "test_account_sessions.py";
    let files = ["dns.py", "mail.py", bad, "usage.ts", "limits.txt", "quota.py"];
    let more = ["backup.py", "login.ts", "tickets.py", "domains.ts"];
    let (tasks, gates) = all_ready(&w, &[&files[..], &more[..]].concat()).await;
    w.fake.fail_batches_with(bad, "cargo build");
    let failure = "FAIL: test_account_sessions.Sessions.test_end\nAssertionError: 404 != 200";
    *w.fake.failure.lock().unwrap() = failure.into();
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);

    let (six, behind) = tasks.split_at(6);
    let five: Vec<String> = six.iter().filter(|t| **t != six[2]).cloned().collect();
    wait_until("the bad one is sent back, and everybody else is in their long check", || async {
        w.task_state(&six[2]).await == TaskState::SentBack && w.fake.batch_hold_waiting() == 2
    })
    .await;
    let mut of = w.batches_of().await;
    of.sort_by_key(|(_, members)| std::cmp::Reverse(members.len()));
    let expected = [
        (BatchState::Failed, six.to_vec()),
        (BatchState::Checking, five.clone()),
        (BatchState::Checking, behind.to_vec()),
        (BatchState::Failed, vec![six[2].clone()]),
    ];
    assert_eq!(of, expected);

    hold.permits.add_permits(10);
    let good = [&five[..], behind].concat();
    wait_until("the nine others are merged", || all_merged(&w, &good)).await;
    for (task, gate) in tasks.iter().zip(gates) {
        let attempt = w.only_attempt(gate).await;
        assert_eq!(w.send_backs(task).await, u32::from(*task == six[2]), "{attempt:?}");
    }
    let builds = w.fake.ran_commands().iter().filter(|c| *c == "cargo build").count();
    assert!(builds <= 5, "one for each of the four, and one for whichever landed last: {builds}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A and C pass alone and fail together. Each half passes, so the last one is not carried: it is
/// checked in full with the other on main, and the one that does not fit goes back.
#[tokio::test]
async fn what_fails_only_together_does_not_land_unchecked() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _, _last) = world_of_five(4).await;
    w.fake.fail_batches_with_all(&["a.txt", "c.txt"], "cargo build");
    let hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both halves are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    let expected = [
        (BatchState::Failed, tasks.to_vec()),
        (BatchState::Checking, tasks[..2].to_vec()),
        (BatchState::Checking, tasks[2..].to_vec()),
    ];
    assert_eq!(w.batches_of().await, expected);
    hold.permits.add_permits(10);
    wait_until("one of the two is sent back and the rest is merged", || async {
        let (mut back, mut merged) = (0, 0);
        for task in &tasks {
            let state = w.task_state(task).await;
            back += usize::from(state == TaskState::SentBack);
            merged += usize::from(state == TaskState::Merged);
        }
        (back, merged) == (1, 3)
    })
    .await;
    let main = w.main();
    assert!(w.bare.has_file(&main, "a.txt") != w.bare.has_file(&main, "c.txt"), "never both");
    let states = [w.task_state(&tasks[0]).await, w.task_state(&tasks[2]).await];
    assert!(states.contains(&TaskState::SentBack), "{states:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
