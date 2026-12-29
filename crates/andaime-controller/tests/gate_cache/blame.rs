//! Whose fault a failed check is: the task's, main's, or the worker's.

use crate::worker::shell_ok;
use crate::world::{WorldOpts, check, expected_env, world};
use andaime_controller::run::gate::Step;
use andaime_core::ToolOutput;
use andaime_store::{AttemptState, GateState, TaskState};

/// What a check prints when one test of many fails and the script goes on: the failing test is
/// buried under the lines of those that passed after it.
pub(super) fn buried_failure() -> ToolOutput {
    let mut log = String::from("FAIL: tests/test_tokens.sh: expected 3 tokens, got 2\n");
    for i in 0..2000 {
        log.push_str(&format!("PASS: tests/test_case_{i}.sh\n"));
    }
    log.push_str("1 of 2001 tests failed\n[exit code: 101]");
    shell_ok(&log, 101)
}

/// The builder is told which check failed, how it ended and which test did it, not only the
/// last lines of the output.
#[tokio::test]
async fn a_sent_back_check_names_the_failing_test_and_the_exit_code() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], None, "")).await;
    w.fake.set_attempt_command("sh ./ci.sh", buried_failure());
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::SentBack);
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("The check `ci` failed") && reason.contains("exit code 101"), "{reason}");
    assert!(reason.contains("tests/test_tokens.sh: expected 3 tokens, got 2"), "{reason}");
    assert!(reason.len() < 8000, "the report is bounded: {} bytes", reason.len());
}

#[tokio::test]
async fn baseline_red_main_is_not_charged_cached_and_retried() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    w.fake.set_command("cargo build", shell_ok("error: baseline red\n[exit code: 1]", 1));
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(
        matches!(&step, Step::Wait(why) if why.contains("fails on the base main tree")),
        "a check failing on main too is attributed to the baseline: {step:?}"
    );
    let entry = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert_eq!(entry.state, GateState::Checking, "the entry stays in the gate for a retry");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::Gate, 0),
        "baseline red main is never charged to the task"
    );
    assert_eq!(w.store.gate_failure_of_task(&w.task).await.unwrap(), None, "task data is untouched");
    let attempts = w.store.gate_attempts(entry.id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "baseline_red_main"));
    assert_eq!(w.fake.shell_ids("cargo build").len(), 2, "the merged check and one baseline run on main");
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title == "gate.baseline_red_main"), "{events:?}");

    // The baseline verdict is cached by exact main tree, check, command, timeout and environment:
    // the next attempt on the same main runs only the merged check.
    assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)));
    assert_eq!(w.fake.shell_ids("cargo build").len(), 3, "the cached baseline verdict avoided a second baseline run");
    let env = expected_env("boot-a", &probe_out);
    let key = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env);
    assert!(w.store.gate_cache_get(&key.key()).await.unwrap().is_none(), "the failing check is never cached as a pass");
    assert!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap() >= 1, "the baseline verdict row is cached");
}

/// A build that runs out of time on a busy worker says nothing about main when the same tree
/// passed before: nobody is told that main is broken, and nobody is asked to repair it.
#[tokio::test]
async fn a_check_main_passed_before_and_fails_here_is_the_workers_fault() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    // Another worker passed main's tree, as the gate does before anything lands.
    let main_tree = w.ctx.repos.tree("demo", &w.main).await.unwrap();
    let elsewhere = expected_env("boot-b", &probe_out);
    let key = w.key("check:build", "cargo build", 600, &main_tree, &w.main, &elsewhere);
    let now = andaime_store::now_ms();
    w.store
        .gate_baseline_put(
            &key.key(),
            "demo",
            w.ctx.run_id,
            "check:build",
            &main_tree,
            "cargo build",
            600,
            &elsewhere,
            true,
            "",
            now,
            now + 60_000,
        )
        .await
        .unwrap();
    w.fake.set_command("cargo build", shell_ok("TimeoutExpired: npm run build\n[exit code: 1]", 1));
    let mut gate = w.gate();
    assert!(!matches!(gate.step().await.unwrap(), Step::Done), "it is tried again");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0), "the task is not charged");
    let attempts = w.store.gate_attempts(w.gate_id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "worker_fault"));
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().all(|e| e.title != "gate.baseline_red_main"), "{events:?}");

    // The failure was not kept as main's, so main is asked again when it fails again.
    let runs = w.fake.shell_ids("cargo build").len();
    let _ = gate.step().await.unwrap();
    assert_eq!(w.fake.shell_ids("cargo build").len(), runs + 2);
}

#[tokio::test]
async fn task_caused_check_failure_still_sends_back_when_the_baseline_passes() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", shell_ok("error: task broke it\n[exit code: 1]", 1));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 1));
    let attempts = w.store.gate_attempts(w.gate_id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::SentBack, "check"));
    assert_eq!(w.store.gate_failure_of_task(&w.task).await.unwrap(), Some(("task_code".into(), "check".into())));
    assert_eq!(
        w.fake.shell_ids("cargo build").len(),
        2,
        "the baseline ran on main (and passed) before the task was charged"
    );
}
