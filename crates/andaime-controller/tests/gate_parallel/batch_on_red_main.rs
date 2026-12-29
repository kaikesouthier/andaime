//! What main fails too, or fails by chance, is nobody's fault.

use crate::batch_kit::{BATCH_TEST_LOCK, all_merged, world_of_four};
use crate::worker::{is_on_main, worker_cfg};
use crate::world::{spawn_scheduler, wait_until, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::ExecCall;
use andaime_controller::run::{Check, RunCtx, RunEvent};
use andaime_store::{AttemptState, BatchState, TaskState};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Main itself fails a test, and so does every change. Seen live: next to nothing landed for hours. Now
/// main is asked once, then what is no worse than main lands, and only what repairs the test has to pass
/// it. A change that breaks another test goes back as ever.
#[tokio::test]
async fn what_main_fails_too_holds_nobody_up_but_its_repair() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 1, vec![build], None, workers).await;
    let test = "FAIL: tests/test_speed.py (exit 1)";
    *w.fake.failure.lock().unwrap() = format!("{test}\n  AssertionError: both lanes together took 71 seconds");
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let on_main = || w.fake.ran().iter().filter(|c| c.tool == "shell" && is_on_main(c)).count();
    for (n, file) in ["a.txt", "b.txt", "c.txt"].into_iter().enumerate() {
        let (task, ..) = w.add_task(file, &[file], file, "x\n", "").await;
        w.ctx.emit(RunEvent::Gate);
        wait_until("it lands", || async { w.task_state(&task).await == TaskState::Merged }).await;
        assert_eq!((w.send_backs(&task).await, on_main()), (0, 1), "main is asked once: {n}");
    }
    let events = w.batch_events().await;
    assert!(events.iter().any(|e| e.title == "Only tests failed that main fails too"), "{events:?}");
    assert!(!events.iter().any(|e| e.title == "gate.baseline_red_main"), "{events:?}");

    // The task that is to repair it does not get by with that.
    let (repair, ..) = w.add_task("r.txt", &["r.txt"], "r.txt", "x\n", "").await;
    let key = format!("chance.{}", w.ctx.settings.project);
    let mut book: Value = serde_json::from_str(&w.ctx.store.meta(&key).await.unwrap().unwrap()).unwrap();
    let known = book.as_object_mut().unwrap().values_mut().next().unwrap();
    assert!(known["red"].is_object(), "{known}");
    known["repair"] = json!({"task": repair, "since": andaime_store::now_ms()});
    w.ctx.store.set_meta(&key, &book.to_string()).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("it goes back", || async { w.task_state(&repair).await == TaskState::SentBack }).await;
    let reason = w.ctx.store.gate_reason(&repair).await.unwrap().unwrap();
    assert!(reason.contains("these are tests your task is to repair"), "{reason}");

    // A failure that main does not have is the change's.
    w.fake.failing.lock().unwrap().clear();
    *w.fake.failure.lock().unwrap() = "FAIL: tests/test_menu.py (exit 1)\n  AssertionError: no menu".into();
    let (bad, ..) = w.add_task("d.txt", &["d.txt"], "d.txt", "x\n", "").await;
    w.fake.fail_task_from_attempt(&bad, 0, "cargo build");
    w.ctx.emit(RunEvent::Gate);
    wait_until("it goes back too", || async { w.task_state(&bad).await == TaskState::SentBack }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a repair of what main fails did not help, and the two changes in its group waited with it for a
/// better main. Now the repair is parted off, and they land.
#[tokio::test]
async fn a_repair_that_does_not_help_goes_back_and_its_group_lands() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02", "w-03"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 3, vec![build], None, workers).await;
    *w.fake.failure.lock().unwrap() =
        "FAIL: tests/test_speed.py (exit 1)\n  AssertionError: both lanes together took 71 seconds".into();
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let now = andaime_store::now_ms();
    let red = json!({"since": now, "check": "build", "said": "", "passes": 0});
    let known = json!({"passed": 0, "failed": 0, "at": now, "told": now, "said": "", "ways": [], "excused": 0,
        "repair": {"task": b, "since": now}, "repairs": 1, "mended": 0, "red": red});
    let book = json!({"FAIL: tests/test_speed.py (exit #)": known});
    w.ctx.store.set_meta(&format!("chance.{}", w.ctx.settings.project), &book.to_string()).await.unwrap();
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb), (&c, gc)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the others land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    wait_until("the repair goes back", || async { w.task_state(&b).await == TaskState::SentBack }).await;
    let first = &w.batches_of().await[0];
    assert_eq!(first, &(BatchState::Failed, vec![a.clone(), b.clone(), c.clone()]));
    assert!(w.batches_of().await.contains(&(BatchState::Merged, vec![a, c])), "{:?}", w.batches_of().await);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The same for a group: it lands, though the check of all its work together fails.
#[tokio::test]
async fn a_batch_that_is_no_worse_than_main_lands() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (w, tasks, _) = world_of_four(4).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    // One of its tests misses a program: the check ran all the same.
    *w.fake.failure.lock().unwrap() =
        "FAIL: tests/test_speed.py (exit 1)\n  sh: 1: tsc: not found\n  AssertionError: both lanes took 71 seconds"
            .into();
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batches = w.batches().await;
    let check = &batches[0].checks[0];
    assert!(check.state == "pass" && check.detail.contains("Passed but for tests that main fails too"), "{check:?}");
    for task in &tasks {
        assert_eq!(w.send_backs(task).await, 0);
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a test of main failed on one case beside all the others and on another one by itself, and main is asked
/// for its file alone. So nine groups in two hours waited for another main, though nothing of theirs was wrong. Now main
/// runs all of the check, once, and tells what it is: something of main's own, or of the change.
#[tokio::test]
async fn where_a_file_fails_in_another_way_by_itself_main_runs_all_of_the_check_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let all = "cargo build $CHECK_ONLY";
    let said = |case: &str, why: &str| {
        format!("FAIL: test_lanes.py (exit 1)\n  FAIL: {case} (test_lanes.Lanes.{case})\n  AssertionError: {why}")
    };
    for mains in [true, false] {
        let build = Check { name: "build".into(), command: all.into(), timeout_secs: 600, ..Check::default() };
        let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
        let w = world_batch(2, 2, vec![build], None, workers).await;
        w.bare.commit_file(MAIN, &w.main(), "test_lanes.py", "pass\n");
        w.fake.own_checkouts.store(true, Ordering::SeqCst);
        w.bare.commit_file(MAIN, &w.main(), "test_race.py", "pass\n");
        // A test that fails by chance beside it passes the second time, and that is noted.
        let race = "\nFAIL: test_race.py (exit 1)\n  AssertionError: the port was taken";
        *w.fake.failure.lock().unwrap() = said("test_cold", "the cold lane built nothing") + race;
        *w.fake.fails_alone.lock().unwrap() = Some(said("test_shared", "unknown names were asked for"));
        let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
        let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
        w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
        if mains {
            w.fake.failing.lock().unwrap().insert(all.into());
        } else {
            w.fake.fail_batches_with("a.txt", all);
        }
        let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
        let wants = if mains { TaskState::Merged } else { TaskState::SentBack };
        wait_until("A ends", || async { w.task_state(&a).await == wants }).await;
        wait_until("B lands", || async { w.task_state(&b).await == TaskState::Merged }).await;
        if mains {
            let whole = |c: &&ExecCall| is_on_main(c) && c.input["command"].as_str() == Some(all);
            assert_eq!(w.fake.ran().iter().filter(whole).count(), 1, "{:?}", w.fake.ran_commands());
            assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a.clone(), b.clone()])]);
        } else {
            let reason = w.ctx.store.gate_reason(&a).await.unwrap().unwrap();
            assert!(reason.contains("main passes the whole check") && reason.contains("test_cold"), "{reason}");
            // What failed lately goes first. Main fails that too, and so nobody is held up, but all the rest still runs.
            for id in w.batches().await.iter().map(|b| b.id) {
                let ran = w.fake.ran();
                let mut of = ran.iter().filter(|c| c.id.starts_with(&format!("batch.{id}.check")));
                assert!(of.any(|c| c.input["command"].as_str() == Some(all)), "{id}: {:?}", w.fake.ran_commands());
            }
        }
        let events = w.batch_events().await;
        assert!(!events.iter().any(|e| e.title == "gate.baseline_red_main"), "{events:?}");
        let book = w.ctx.store.meta(&format!("chance.{}", w.ctx.settings.project)).await.unwrap().unwrap();
        let book: Value = serde_json::from_str(&book).unwrap();
        assert!(book["FAIL: test_race.py (exit #)"]["passed"].as_u64() > Some(0), "{book}");
        w.ctx.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
}

/// The combined check fails by chance, as this test is known to: it runs once more on the same
/// files, passes, and everything lands. Nothing is halved and nobody is blamed.
#[tokio::test]
async fn a_batch_that_fails_by_chance_lands_after_a_second_run() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let known = json!({"error: failing check": {"passed": 1, "failed": 0, "at": andaime_store::now_ms(), "told": andaime_store::now_ms()}});
    w.ctx.store.set_meta(&format!("chance.{}", w.ctx.settings.project), &known.to_string()).await.unwrap();
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    *w.fake.by_chance.lock().unwrap() = Some("cargo build".into());
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a.clone(), b.clone()])]);
    assert_eq!(w.fake.ran_commands(), ["cargo build", "cargo build"], "the check, and once more");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    for task in [&a, &b] {
        assert_eq!(w.ctx.store.task(task).await.unwrap().unwrap().data.send_backs, 0);
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The combined check fails twice on a test that failed with three others' work: the group ends, its
/// members stay ready and lose nothing, and the next one lands.
#[tokio::test]
async fn a_batch_that_fails_on_everybodys_tests_is_checked_again() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    let mut blamed = Vec::new();
    for file in ["x.txt", "y.txt", "z.txt"] {
        let (task, ..) = w.add_task(file, &[file], file, "x\n", "").await;
        w.fake.fail_task_from_attempt(&task, 0, "cargo build");
        blamed.push(task);
    }
    let before = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let (handle, ..) = spawn_scheduler(&w, before.clone(), None, None, None);
    wait_until("three tasks are blamed for it", || async {
        let mut back = 0;
        for task in &blamed {
            back += usize::from(w.task_state(task).await == TaskState::SentBack);
        }
        back == blamed.len()
    })
    .await;
    before.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.fail_batches_with("b.txt", "cargo build");
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the group is given up", || async {
        w.batches_of().await.first().is_some_and(|(state, _)| *state == BatchState::Superseded)
    })
    .await;
    *w.fake.fail_batches_with.lock().unwrap() = None;
    wait_until("both land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    for task in [&a, &b] {
        assert_eq!(w.ctx.store.task(task).await.unwrap().unwrap().data.send_backs, 0);
    }
    let batches = w.batches_of().await;
    assert!(batches.iter().all(|(_, of)| of.len() == 2), "nobody looks for one at fault: {batches:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Main itself fails the check: nobody in the batch is at fault, and the overseer hears of it. The
/// same batch waits for another main, but what becomes ready may be the repair, and leads.
#[tokio::test]
async fn a_batch_on_a_broken_main_blames_nobody_and_lands_with_its_repair() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    // Short enough for C to run it by itself, and be held there.
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02", "w-03"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(3, 3, vec![build], None, workers).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (c, cc, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    w.fake.fail_without("c.txt", "cargo build");
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let red = || async { w.batch_events().await.iter().filter(|e| e.title == "gate.baseline_red_main").count() };
    let both = (BatchState::Superseded, [&a, &b].map(String::clone).to_vec());

    wait_until("main is found broken", || async { red().await == 1 && w.fake.hold_waiting() == 1 }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.batches_of().await.as_slice(), std::slice::from_ref(&both), "the same again only fails again");
    // Another commit on main may have repaired it. It did not.
    w.bare.commit_on(MAIN, &w.main(), "someone else's merge");
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("the new main is found broken too", || async { red().await == 2 }).await;
    for (task, gate) in [(&a, ga), (&b, gb)] {
        assert_eq!(w.only_attempt(gate).await.state, AttemptState::Ready);
        assert_eq!(w.ctx.store.task(task).await.unwrap().unwrap().data.send_backs, 0);
    }

    // C repairs it, and passed on the main before.
    hold.permits.add_permits(10);
    wait_until("all of them land", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [both.clone(), both, (BatchState::Merged, vec![c, a, b])]);
    let main = w.main();
    assert!([&ca, &cb, &cc].iter().all(|commit| w.bare.contains(commit, &main)));
    assert_eq!((w.only_attempt(gc).await.state, red().await), (AttemptState::Merged, 2));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The project's done-test on the combined tree finds the member at fault as a check does.
#[tokio::test]
async fn a_batch_that_fails_the_projects_done_test_leaves_main_with_a_green_verdict() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.fake.fail_batches_with("b.txt", "pytest -q");
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A merges and B is sent back", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::SentBack
    })
    .await;
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && !w.bare.contains(&cb, &main));
    // B's own batch begins anew where A lands before it is checked.
    let mut states: Vec<BatchState> = w.batches().await.iter().map(|b| b.state).collect();
    states.retain(|state| *state != BatchState::Superseded);
    assert_eq!(states, [BatchState::Failed, BatchState::Merged, BatchState::Failed]);
    let reason = &w.batches().await[0].reason;
    assert!(reason.contains(&format!("done-test failed on main merged with {a}, {b}")), "{reason}");
    assert_eq!(w.only_attempt(ga).await.state, AttemptState::Merged);
    assert_eq!(w.only_attempt(gb).await.cause, "done_test");
    let verdict = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main verdict");
    assert_eq!((verdict.commit, verdict.passed), (main, true), "the verdict is of the commit that landed");
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one sample for one landing");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_failed, snapshot.batches_landed), (2, 1));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
