//! Whose fault a failed check is: the task's, main's, or the worker's.

use crate::worker::shell_ok;
use crate::world::{WorldOpts, check, expected_env, world};
use andaime_controller::run::gate::{HOLD_AFTER, Step};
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

/// A red main is waited on, never held or charged to the task. After `HOLD_AFTER` attempts on
/// the same main ended that way, the owner is told once more that main itself needs repair;
/// once main's check passes again the task lands uncharged.
#[tokio::test]
async fn a_red_main_is_waited_on_and_escalated_after_the_threshold_then_recovers() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command("cargo build", shell_ok("error: baseline red\n[exit code: 1]", 1));
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    let before = w.main.clone();
    for n in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("fails on the base main tree")), "try {n}: {step:?}");
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0), "try {n}: never held or charged");
        let rows = w.store.recent_events(100).await.unwrap();
        assert!(rows.iter().all(|e| e.title != "gate.baseline_red_main_stuck"), "try {n}: not told yet");
    }
    assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)), "still waits on main at the threshold, never held");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::Gate, 0),
        "baseline red main never pauses or charges the task"
    );
    assert_eq!(w.main, before, "main did not move");
    let rows = w.store.recent_events(100).await.unwrap();
    let stuck: Vec<_> = rows.iter().filter(|e| e.title == "gate.baseline_red_main_stuck").collect();
    assert_eq!(stuck.len(), 1, "{rows:?}");
    assert!(stuck[0].detail.contains("fails on the base main tree"), "{}", stuck[0].detail);
    assert!(rows.iter().all(|e| !e.title.contains("held by the gate")), "never held: {rows:?}");
    let escalations: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|e| match e {
            andaime_controller::run::RunEvent::Escalation { agent, reason } if agent == "gate" => Some(reason),
            _ => None,
        })
        .collect();
    let stuck_escalations: Vec<_> = escalations
        .iter()
        .filter(|reason| reason.contains("still fails the gate's checks by itself after 5 tries"))
        .collect();
    assert_eq!(stuck_escalations.len(), 1, "{escalations:?}");

    // Healthy again: the task lands and nothing is charged.
    w.fake.set_command("cargo build", shell_ok("built\n[exit code: 0]", 0));
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Merged, 0));
}

/// A check whose checkout disappeared on the worker is not the task's fault: the entry waits,
/// uncharged, and after `HOLD_AFTER` such faults in a row is held for the overseer.
#[tokio::test]
async fn a_lost_checkout_is_bounded_and_held_without_charging_the_task() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command(
        "cargo build",
        ToolOutput::error("Error: the working directory gate-attempts/demo/x does not exist."),
    );
    let mut gate = w.gate();
    let before = w.main.clone();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("working directory")), "{step:?}");
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0), "not held or charged before the bound");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main, before, "main never moved");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Paused, 0), "held, never sent back");
    let entry = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    assert!(entry.reason.contains("working directory"), "{}", entry.reason);
    let attempts = w.store.gate_attempts(entry.id).await.unwrap();
    assert_eq!(attempts.len(), usize::try_from(HOLD_AFTER).unwrap(), "one attempt per try");
    let last = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!((last.cause.as_str(), last.failures), ("worker_lost_checkout", HOLD_AFTER));
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("held by the gate")), "{events:?}");
}
