//! What a landing already showed of main is not asked again.

use crate::again::another_task;
use crate::blame::buried_failure;
use crate::worker::{PROBE, gate_worker, probe_command, shell_ok};
use crate::world::{WorldOpts, check, expected_env, world};
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{GateWorker, Step};
use andaime_controller::run::{CacheMode, GateSettings};
use andaime_store::{MainTest, NewTask, TaskData, TaskState, TestCounts};

#[tokio::test]
async fn main_test_reused_only_with_matching_environment() {
    // Same environment: the stored verdict is reused after checkout+probe with no done-test shell
    // and no second sample.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    let w = world(opts).await;
    let probe_a = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_a.clone());
    let env_a = expected_env("boot-a", &probe_a);
    let seeded = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: env_a.digest(),
    };
    w.store.record_main_test(w.ctx.run_id, &seeded).await.unwrap();
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().len(), 1);
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert!(w.fake.shell_ids("pytest -q").is_empty(), "no project-test shell ran: {:?}", w.fake.procs());
    assert_eq!(w.fake.shell_ids(PROBE).len(), 1, "the environment probe still ran");
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().len(), 1, "reuse records no second sample");
    assert_eq!(w.store.main_test(w.ctx.run_id).await.unwrap(), Some(seeded));

    // Changed worker boot: the stored env digest does not match, so settle re-runs the done-test
    // and records a new verdict with the new environment.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    opts.worker = Some(gate_worker("boot-b"));
    let w = world(opts).await;
    let probe_b = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_b.clone());
    let stale = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: env_a.digest(),
    };
    w.store.record_main_test(w.ctx.run_id, &stale).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert_eq!(w.fake.shell_ids("pytest -q").len(), 1, "a rebooted worker re-runs the done-test");
    let fresh = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(fresh.env, expected_env("boot-b", &probe_b).digest());
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().len(), 2);

    // Changed probe output on the same boot also misses.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    let w = world(opts).await;
    let probe_new = shell_ok("toolchain B", 0);
    w.fake.set_probe(probe_new.clone());
    let stale = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: env_a.digest(),
    };
    w.store.record_main_test(w.ctx.run_id, &stale).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert_eq!(w.fake.shell_ids("pytest -q").len(), 1, "a changed toolchain re-runs the done-test");
    let fresh = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(fresh.env, expected_env("boot-a", &probe_new).digest());

    // Cache off: the commit-only fast path reuses the verdict without any worker call.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    opts.gate.cache = CacheMode::Off;
    opts.gate.toolchain_probe = None;
    let w = world(opts).await;
    let verdict = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 4, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    w.store.record_main_test(w.ctx.run_id, &verdict).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert!(w.fake.procs().is_empty(), "cache off keeps the commit-only reuse: {:?}", w.fake.procs());
    assert_eq!(w.store.main_test(w.ctx.run_id).await.unwrap(), Some(verdict));
}

#[tokio::test]
async fn main_test_env_is_recorded_with_the_merges_project_done_test() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], Some("pytest -q"), "cargo test")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    let env = expected_env("boot-a", &probe_out);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let main = w.main();
    let verdict = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main verdict");
    assert_eq!(verdict.commit, main);
    assert!(verdict.passed);
    assert_eq!(verdict.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert_eq!(verdict.env, env.digest(), "the project's done-test records the full environment digest");

    // `same_test`: the task's done-test is the project's; the verdict still records the digest.
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], Some("pytest -q"), "pytest -q")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    let env = expected_env("boot-a", &probe_out);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let verdict = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main verdict");
    assert!(verdict.passed);
    assert_eq!(verdict.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert_eq!(verdict.env, env.digest(), "the same_test branch records the environment digest");
}

/// A check with the project's done-test as its command answers for main as well: one run on the
/// merged tree sends the work on, records main's verdict and lets the run settle.
#[tokio::test]
async fn a_check_equal_to_the_projects_done_test_runs_once_and_answers_for_main() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some(" sh ./ci.sh"), "")).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let test = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main's verdict is recorded with the merge");
    assert_eq!((test.commit, test.passed), (w.main(), true));
    assert_eq!(test.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert_eq!(gate.settle().await.unwrap(), Settle::Done, "the run ends on that verdict");
    let ran = w.fake.procs().into_iter().filter(|c| probe_command(c).contains("ci.sh")).count();
    assert_eq!(ran, 1, "the same command ran once on the same tree");
}

/// The check passes by its exit code; as the done-test of main it also has to have run a test.
#[tokio::test]
async fn a_check_that_ran_no_test_is_no_green_main() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some("sh ./ci.sh"), "")).await;
    w.fake.set_command("sh ./ci.sh", shell_ok("0 passed in 0.01s\n[exit code: 0]", 0));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged, "the check itself passed");
    let test = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((test.passed, test.detail.as_str()), (false, "it ran no test"));
}

/// The same for a verdict that comes from the gate's cache.
#[tokio::test]
async fn a_remembered_check_answers_for_main_too() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some("sh ./ci.sh"), "")).await;
    let env = expected_env("boot-a", &shell_ok("toolchain A", 0));
    let counts = TestCounts { passed: 7, failed: 0 };
    w.seed("check:ci", "sh ./ci.sh", 600, &w.task_tree(), &w.main, &env, Some(counts), "7 passed, 0 failed").await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids("sh ./ci.sh").is_empty(), "nothing ran");
    let test = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((test.commit, test.passed, test.tests), (w.main(), true, Some(counts)));
    assert_eq!(test.env, env.digest(), "under the environment the verdict was found in");
}

/// Main was found green by the merge that made it. A task whose check then fails is at fault, and
/// main is not tested again to know it.
#[tokio::test]
async fn a_main_already_known_green_is_not_tested_again() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some("sh ./ci.sh"), "")).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let green = w.main();
    let new = NewTask {
        key: "b".into(),
        cluster: "core".into(),
        title: "task b".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let task = w.store.add_tasks(w.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
    let branch = format!("task/{task}");
    w.bare.commit_file(&branch, &green, "b.py", "print('c')\n");
    let data = TaskData { branch, ..TaskData::default() };
    assert!(w.store.claim_task(&task, "builder-02", data).await.unwrap());
    w.store.gate_enter(w.ctx.run_id, &task).await.unwrap();
    w.fake.set_attempt_command("sh ./ci.sh", buried_failure());
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let sent = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((sent.state, sent.data.send_backs), (TaskState::SentBack, 1));
    assert_eq!(w.fake.shell_ids("sh ./ci.sh").len(), 2, "one run for each task and none for main");
}

/// What is on main passed its checks before it landed, and the gate's own records say so: a task whose
/// check fails after that is at fault, and main is not tested to know it. On a machine that is not
/// the same any more the records say nothing, so main is.
#[tokio::test]
async fn a_main_that_passed_as_it_landed_is_not_tested_again_without_the_cache() {
    let mut opts = WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "");
    opts.gate = GateSettings::default();
    let w = world(opts).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
    let mut fails = async |name: &str| {
        // Each in its own way: what fails alike with two tasks is run again.
        w.fake.set_attempt_command("cargo build", shell_ok(&format!("error: {name}.py is broken\n[exit code: 1]"), 1));
        let before = w.fake.shell_ids("cargo build").len();
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack);
        w.fake.shell_ids("cargo build").len() - before
    };
    assert_eq!(fails("b").await, 1, "the task's own run");
    let changed = GateWorker { shell_env_digest: "another shell".into(), ..gate_worker("boot-b") };
    *w.fake.worker.lock().unwrap() = Some(changed);
    assert_eq!(fails("c").await, 2, "and one on main");
}
