//! What is ready lands together, checked once for all of it.

use crate::batch_kit::{BATCH_TEST_LOCK, build_check, lint_and_build};
use crate::worker::{is_on_main, is_second_run, worker_cfg};
use crate::world::{spawn_scheduler, wait_until, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::ExecCall;
use andaime_controller::run::{Check, RunEvent};
use andaime_store::{AttemptState, BatchState, GateState, TaskState, TestCounts};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test]
async fn batch_lands_disjoint_ready_entries_in_one_cas_and_atomic_books() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        4,
        3,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true), worker_cfg("w-03", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "cargo test").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "cargo test").await;
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "cargo test").await;
    let dep = w.add_dependent_task("dep", &a).await;
    let task_heads: Vec<String> = [&a, &b, &c].iter().map(|t| w.bare.rev(&format!("refs/heads/task/{t}"))).collect();
    let checks = vec![build_check()];
    let tests = Some(TestCounts { passed: 5, failed: 0 });
    let (att_a, base, merged_a, tree_a) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", checks.clone(), tests, 1).await;
    let (att_b, _, merged_b, tree_b) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", checks.clone(), tests, 1).await;
    let (att_c, _, merged_c, tree_c) = w.manual_ready_attempt(gc, &c, 0, 2, "w-03", checks.clone(), tests, 1).await;
    w.bare.commit_on(MAIN, &base, "someone else's merge");
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the batch merges all three tasks", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
            && {
                let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
                snapshot.batches_landed == 1 && snapshot.cas_wins == 1
            }
    })
    .await;
    let batches = w.batches().await;
    assert_eq!(batches.len(), 1, "{batches:?}");
    let batch = &batches[0];
    let main = w.main();
    assert_eq!(batch.state, BatchState::Merged);
    assert_eq!((batch.step, batch.head_sha.as_deref()), (3, Some(main.as_str())));
    assert_ne!(main, base);
    for head in &task_heads {
        assert!(w.bare.contains(head, &main), "task head {head} is on main");
    }
    for merged in [&merged_a, &merged_b, &merged_c] {
        assert_ne!(merged.as_str(), base.as_str());
    }
    let entries = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    assert_eq!(
        entries.iter().map(|e| e.task_id.as_str()).collect::<Vec<_>>(),
        [a.as_str(), b.as_str(), c.as_str()],
        "members stay in rank order"
    );
    let main_tree = w.bare.rev(&format!("{main}^{{tree}}"));
    assert_eq!(batch.tree_sha.as_deref(), Some(main_tree.as_str()));
    assert_eq!(batch.binding.mode, "separate");
    assert_eq!(batch.binding.checks_commit_sha.as_deref(), Some(main.as_str()));
    assert_eq!(batch.binding.checks_tree_sha.as_deref(), Some(main_tree.as_str()));
    for (gate, attempt, merged, tree) in
        [(ga, &att_a, &merged_a, &tree_a), (gb, &att_b, &merged_b, &tree_b), (gc, &att_c, &merged_c, &tree_c)]
    {
        let row = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
        assert_eq!(row.state, GateState::Merged);
        assert_eq!(row.commit_sha.as_deref(), Some(main.as_str()), "the gate row records the landed batch head");
        assert_eq!(row.checks_commit_sha.as_deref(), Some(merged.as_str()), "verdict commit binding kept");
        assert_eq!(row.checks_tree_sha.as_deref(), Some(tree.as_str()), "verdict tree binding kept");
        assert_eq!(row.checks, checks, "per-entry checks stay on the gate row");
        let stored = w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(stored.state, AttemptState::Merged);
        assert_eq!(
            (stored.merged_sha.as_deref(), stored.tree_sha.as_deref()),
            (Some(merged.as_str()), Some(tree.as_str())),
            "the attempt keeps its individually checked candidate"
        );
        let entry = entries.iter().find(|e| e.gate_id == gate).unwrap();
        assert_eq!(
            (entry.attempt_merged_sha.as_str(), entry.attempt_tree_sha.as_str()),
            (merged.as_str(), tree.as_str())
        );
        assert_eq!(entry.task_tests, tests);
        assert_eq!(entry.audits, 1);
    }
    assert_ne!(tree_a, main_tree, "the member's checked tree differs from the combined batch tree");
    assert_eq!(w.ctx.store.task(&a).await.unwrap().unwrap().data.tests, tests);
    assert_eq!(w.task_state(&dep).await, TaskState::Ready, "dependents become ready in the merge transaction");
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one sample for the batch landing");
    let verdict = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main verdict");
    assert_eq!(verdict.commit, main, "the batch verdict binds to the landed commit");
    assert!(verdict.passed);
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!(snapshot.batches_started, 1);
    assert_eq!(snapshot.batches_landed, 1);
    assert_eq!(snapshot.batch_tasks_landed, 3);
    assert_eq!(snapshot.batches_failed, 0);
    assert_eq!(snapshot.cas_wins, 1, "one CAS moved main to the batch head");
    assert_eq!(snapshot.cas_losses_sibling + snapshot.cas_losses_external, 0);
    let ran = w.fake.ran();
    let batch_merges: Vec<&ExecCall> = ran
        .iter()
        .filter(|c| {
            c.tool == "repo" && c.input["action"] == "merge" && c.id.starts_with(&format!("batch.{}.merge", batch.id))
        })
        .collect();
    assert_eq!(
        batch_merges.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
        [
            format!("batch.{}.merge0", batch.id),
            format!("batch.{}.merge1", batch.id),
            format!("batch.{}.merge2", batch.id),
        ],
        "the steps merge in rank order"
    );
    let batch_shells: Vec<&ExecCall> = ran
        .iter()
        .filter(|c| c.tool == "shell" && c.cwd.as_deref().is_some_and(|d| d.starts_with("gate-batches/")))
        .collect();
    let commands: Vec<&str> = batch_shells.iter().filter_map(|c| c.input["command"].as_str()).collect();
    assert_eq!(commands.iter().filter(|c| **c == "cargo build").count(), 1, "project checks run once");
    assert_eq!(commands.iter().filter(|c| **c == "pytest -q").count(), 1, "project done-test runs once");
    assert_eq!(
        commands.iter().filter(|c| **c == "cargo test").count(),
        0,
        "task done-tests are not rerun in the batch"
    );
    assert!(batch_shells.iter().all(|c| c.id.starts_with(&format!("batch.{}.", batch.id))));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    wait_until("terminal gate and batch branches are deleted", || async { w.gate_branches() == "" }).await;
}

#[tokio::test]
async fn batch_size_one_is_identical_to_phase_one() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        1,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let joined = tokio::time::timeout(Duration::from_secs(240), handle).await.expect("the scheduler settled");
    joined.unwrap();
    assert!(w.batches().await.is_empty(), "batch_size = 1 creates no batch rows");
    assert!(w.fake.ran().iter().all(|c| !c.id.starts_with("batch.")), "batch_size = 1 runs no batch execs");
    assert_eq!(w.task_state(&a).await, TaskState::Merged);
    assert_eq!(w.task_state(&b).await, TaskState::Merged);
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!(
        (snapshot.batches_started, snapshot.batches_landed, snapshot.batches_failed, snapshot.batches_superseded),
        (0, 0, 0, 0)
    );
    assert!(snapshot.attempts_merged >= 2);
    assert!(snapshot.cas_wins >= 1);
}

#[tokio::test]
async fn one_ready_on_the_main_it_was_built_on_lands_without_another_check() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (att_a, _base, merged_a, _tree) =
        w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("it merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    assert!(w.batches().await.is_empty());
    assert!(w.fake.ran_commands().is_empty(), "nothing is checked again");
    assert_eq!(w.ctx.store.gate_attempt(att_a.id).await.unwrap().unwrap().state, AttemptState::Merged);
    assert_eq!(w.main(), merged_a);
    assert_eq!(w.ctx.store.gate_row(ga).await.unwrap().unwrap().commit_sha.as_deref(), Some(merged_a.as_str()));
    assert_eq!(metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).batches_started, 0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A passed on an older main than B. B lands as it is, and A is checked once more on top of it,
/// alone: its own checks are not run again.
#[tokio::test]
async fn an_attempt_on_an_older_main_is_checked_once_more_and_starts_no_other() {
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
    let external = w.ready_on_an_older_main(&[(&a, ga)]).await;
    let (_, new_base, merged_b, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    assert_eq!(new_base, external);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a.clone()])]);
    assert_eq!(w.batches().await[0].base_sha, merged_b, "B landed first, with the merge that was checked");
    assert_eq!(w.fake.ran_commands(), ["cargo build"], "one check, for the batch");
    for gate in [ga, gb] {
        assert_eq!(w.only_attempt(gate).await.state, AttemptState::Merged);
    }
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.cas_wins, snapshot.cas_losses_external, snapshot.cas_losses_sibling), (2, 0, 0));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A group passed together and landed, so main is as the group was: a task that fails after that is
/// at fault, and main is not tested to know it.
#[tokio::test]
async fn a_main_that_a_group_landed_on_is_known_to_pass() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both land", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.batches_of().await, [(BatchState::Merged, vec![a, b])]);
    let (c, ..) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    w.fake.fail_task_from_attempt(&c, 0, "cargo build");
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("C is sent back", || async { w.task_state(&c).await == TaskState::SentBack }).await;
    assert!(!w.fake.ran().iter().any(is_on_main), "main was not tested by itself");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Three changes are checked by themselves with what is quick, and the long check runs once for each
/// group that lands, not once more for every change.
#[tokio::test]
async fn what_takes_long_is_checked_once_for_the_group() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let workers = vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true), worker_cfg("w-03", 4, true)];
    let w = world_batch(3, 3, lint_and_build(), Some("pytest -q"), workers).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("all three merge", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    // The last one may have been checked beside the first, and again on the main that one left.
    let batches = w.batches_of().await;
    let landed = batches.iter().filter(|(state, _)| *state == BatchState::Merged).count();
    assert!(landed <= 2 && batches.len() <= 3, "{batches:?}");
    let ran = w.fake.ran_commands();
    let times = |command: &str| ran.iter().filter(|c| *c == command).count();
    assert!((landed..=batches.len()).contains(&times("cargo build")), "{ran:?}");
    assert_eq!(
        (times("pytest -q"), times("cargo clippy")),
        (times("cargo build"), 3 + times("cargo build")),
        "{ran:?}"
    );
    for gate in [ga, gb, gc] {
        let checks = w.only_attempt(gate).await.checks;
        let states: Vec<&str> = checks.iter().map(|c| c.state.as_str()).collect();
        assert_eq!(states[..2], ["pass", "queued"], "{checks:?}");
        assert!(checks[1].detail.contains("once for the group"), "{checks:?}");
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: in five hours a long check failed in 13 of a thousand test files, and each time a group ran all of it to
/// hear that. What caught a change lately is run first: by the group, and by each change before that.
#[tokio::test]
async fn what_caught_a_change_lately_is_run_before_all_the_rest() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let all = "cargo build $CHECK_ONLY";
    let part = format!("export CHECK_ONLY='test_door.py'\n{all}");
    let build = Check { name: "build".into(), command: all.into(), timeout_secs: 600, ..Check::default() };
    let workers = ["w-01", "w-02"].map(|id| worker_cfg(id, 4, true)).to_vec();
    let w = world_batch(2, 2, vec![build], None, workers).await;
    w.bare.commit_file(MAIN, &w.main(), "test_door.py", "pass\n");
    *w.fake.failure.lock().unwrap() = "FAIL: test_door.py (exit 1)\n  AssertionError: nobody opens".into();
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    w.fake.fail_batches_with("a.txt", all);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    let runs = |of: &str, command: &str| {
        let ran = w.fake.ran();
        let mine = |c: &&ExecCall| c.id.starts_with(of) && c.input["command"].as_str() == Some(command);
        ran.iter().filter(mine).filter(|c| !is_on_main(c) && !is_second_run(c)).count()
    };
    let ends = async |task: &str, state: TaskState| {
        wait_until("it ends", || async { w.task_state(task).await == state }).await;
    };
    ends(&a, TaskState::SentBack).await;
    ends(&b, TaskState::Merged).await;
    // Nobody knew before the first group. Then A fails without all the rest, and B runs that after the part.
    assert_eq!((runs("batch.", all), runs("batch.", &part)), (2, 2), "{:?}", w.fake.ran_commands());
    assert_eq!((runs("gate.", all), runs("gate.", &part)), (0, 0));

    // The next one does not come to a group with it.
    let before = w.batches().await.len();
    let (c, ..) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    w.fake.fail_task_from_attempt(&c, 0, all);
    w.ctx.emit(RunEvent::Gate);
    ends(&c, TaskState::SentBack).await;
    assert_eq!((w.batches().await.len(), runs("gate.", &part)), (before, 1));
    let reason = w.ctx.store.gate_reason(&c).await.unwrap().unwrap();
    assert!(reason.contains("The check `build` failed") && reason.contains("nobody opens"), "{reason}");
    let again = w.fake.ran().into_iter().filter(|c| c.id.starts_with("gate.") && c.id.contains(".again"));
    let again: Vec<_> = again.filter(|c| c.tool == "shell").map(|c| c.input["command"].clone()).collect();
    assert_eq!(again, [json!(part), json!(part)], "what failed runs again, as with the whole check");

    // Who passes it leaves the rest to the group, and that has nothing to run twice.
    let (d, _, gd) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    ends(&d, TaskState::Merged).await;
    let checks = w.only_attempt(gd).await.checks;
    assert!(checks[0].state == "queued" && checks[0].detail.contains("lately passes"), "{checks:?}");
    assert_eq!((runs("batch.", all), runs("batch.", &part), runs("gate.", &part)), (3, 2, 2));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The combined commit is checked once by the command that is also the project's done-test, and
/// that run is main's verdict when the batch lands.
#[tokio::test]
async fn a_batch_runs_a_check_that_is_also_the_done_test_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "ci".into(), command: "sh ./ci.sh".into(), timeout_secs: 600, ..Check::default() }],
        Some("sh ./ci.sh"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    // Every task is merged and main is known green: the run ends without another look at main.
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the run settled").unwrap();
    assert_eq!((w.task_state(&a).await, w.task_state(&b).await), (TaskState::Merged, TaskState::Merged));
    // Each may have been checked by itself at the same time, and the one that lost main once more.
    let batches = w.batches().await;
    let merged = batches.iter().filter(|b| b.state == BatchState::Merged).count();
    assert!((1..=2).contains(&merged) && batches.len() <= 3, "{batches:?}");
    let test = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main's verdict");
    assert_eq!((test.commit, test.passed), (w.main(), true));
    for batch in &batches {
        let runs = w.runs_in(batch.id, "sh ./ci.sh");
        assert!(runs == 1 || (runs == 0 && batch.state == BatchState::Superseded), "one run for each: {batch:?}");
    }
    assert!(w.fake.ran_commands().iter().all(|c| c == "sh ./ci.sh"));
}
