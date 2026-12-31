//! Tests that nobody's change broke: in repair, out of time, or another one each time.

use crate::again::{another_task, panel_test_failed};
use crate::worker::shell_ok;
use crate::world::{WorldOpts, check, world};
use andaime_controller::run::gate::Step;
use andaime_core::ToolOutput;
use andaime_store::{AttemptState, TaskState};
use serde_json::json;
use std::sync::atomic::Ordering;

/// A test that is being repaired holds nobody up: no second run, no blame. Only the repair itself has
/// to pass it, and it still counts when it says something else, or when another one fails beside it.
#[tokio::test]
async fn a_test_in_repair_holds_up_nothing_but_its_repair() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let late = "FAIL: tests/test_panel.py (exit 1)\n  RuntimeError: the server did not become ready within 90s";
    w.fake.set_attempt_command("cargo build", shell_ok(&format!("{late}\n[exit code: 1]"), 1));
    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let book = format!("chance.{}", w.ctx.settings.project);
    let in_repair = |task: &str, since: i64| {
        let known = json!({
            "passed": 2, "at": andaime_store::now_ms(), "ways": [late], "repair": {"task": task, "since": since},
        });
        json!({"FAIL: tests/test_panel.py (exit #)": known}).to_string()
    };
    let now = andaime_store::now_ms();
    w.store.set_meta(&book, &in_repair("T-99", now)).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1, "it ran once");
    let checks = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0).checks;
    let build = checks.iter().find(|c| c.name == "build").unwrap();
    assert!(build.state == "pass" && build.detail.contains("being repaired (T-99)"), "{build:?}");
    let known: serde_json::Value = serde_json::from_str(&w.store.meta(&book).await.unwrap().unwrap()).unwrap();
    assert_eq!(known["FAIL: tests/test_panel.py (exit #)"]["excused"], 1);

    let repair = another_task(&w, "b").await;
    w.store.set_meta(&book, &in_repair(&repair, now)).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&repair).await.unwrap().unwrap().state, TaskState::SentBack, "the repair has to pass it");

    let task = another_task(&w, "c").await;
    w.store.set_meta(&book, &in_repair("T-99", now - 25 * 3_600_000)).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack, "not for ever");

    let broken = "FAIL: tests/test_panel.py (exit 1)\n  the menu has no entry for invoices\n[exit code: 1]";
    w.fake.set_attempt_command("cargo build", shell_ok(broken, 1));
    let task = another_task(&w, "e").await;
    w.store.set_meta(&book, &in_repair("T-99", now)).await.unwrap();
    let before = w.fake.shell_ids("cargo build").len();
    let step = gate.step().await.unwrap();
    assert!(w.fake.shell_ids("cargo build").len() > before + 1, "it ran again: {step:?}");
    assert_ne!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::Merged, "it says something else");

    let two = format!("{late}\nFAIL: tests/test_own.py (exit 1)\n[exit code: 1]");
    w.fake.set_attempt_command("cargo build", shell_ok(&two, 1));
    let task = another_task(&w, "d").await;
    w.store.set_meta(&book, &in_repair("T-99", now)).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack, "one of its own failed too");
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    let own = reason.split("begin with it:").nth(1).unwrap_or_default();
    assert!(own.contains("tests/test_own.py") && !own.contains("tests/test_panel.py"), "{reason}");
}

/// A check that ran out of its time says nothing about the change when the worker was busy: it runs
/// once more on the same files, and only when it does not pass then is the task sent back.
#[tokio::test]
async fn a_check_that_ran_out_of_time_runs_once_more() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", ToolOutput::ok("compiling").with_metadata(json!({"timed_out": true})));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));
    let ran = w.fake.shell_ids("cargo build");
    assert!(ran.len() == 2 && ran.last().unwrap().contains(".again0."), "{ran:?}");
    let titles = w.store.recent_events(50).await.unwrap();
    assert!(titles.iter().any(|e| e.title == "A check ran out of its time by chance"));
    let book = w.store.meta(&format!("chance.{}", w.ctx.settings.project)).await.unwrap().unwrap();
    let book: serde_json::Value = serde_json::from_str(&book).unwrap();
    assert_eq!((&book["HANGS: build"]["passed"], &book["HANGS: build"]["said"]), (&json!(1), &json!("compiling")));

    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let task = another_task(&w, "b").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack);
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("ran out of its time both times"), "{reason}");
}

/// Where main runs out of its time too, the worker is slow and the change is not to blame, however well
/// main did elsewhere or before. So it is when a program in the check says that it waited in vain.
#[tokio::test]
async fn a_check_that_runs_out_of_time_on_main_too_is_the_workers_fault() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged, "main is known to pass");

    let its_own = "TimeoutExpired: 'fetch.sh' timed out after 120 seconds\n[exit code: 1]";
    for (name, slow, runs) in [
        // Twice with the change, and once without it.
        ("b", ToolOutput::ok("downloading").with_metadata(json!({"timed_out": true})), 3),
        ("c", shell_ok(its_own, 1), 2),
    ] {
        w.fake.set_command("cargo build", slow);
        let task = another_task(&w, name).await;
        let before = w.fake.shell_ids("cargo build").len();
        assert!(!matches!(gate.step().await.unwrap(), Step::Done), "{name}: it is tried again");
        let row = w.store.task(&task).await.unwrap().unwrap();
        assert_eq!((row.state, row.data.send_backs), (TaskState::Gate, 0), "{name}: the task is not charged");
        let rows = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap();
        let entry = rows.into_iter().find(|r| r.task_id == task).unwrap();
        let attempts = w.store.gate_attempts(entry.id).await.unwrap();
        let last = attempts.last().unwrap();
        assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "worker_fault"), "{name}");
        let ran = w.fake.shell_ids("cargo build");
        assert_eq!(ran.len(), before + runs, "{name}: {ran:?}");
        let events = w.store.recent_events(50).await.unwrap();
        assert!(events.iter().all(|e| e.title != "gate.baseline_red_main"), "{events:?}");

        // Once the worker is well again, it lands.
        w.fake.set_command("cargo build", shell_ok("built\n[exit code: 0]", 0));
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::Merged, "{name}");
    }
}

/// A test that other tasks failed on too is run again, and when it fails again the change is to
/// blame, with the word that it was no accident. After three such runs it is not run again.
#[tokio::test]
async fn a_check_that_fails_twice_on_the_same_files_is_the_tasks() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    for (name, runs) in [("b", 2), ("c", 2), ("d", 2), ("e", 1)] {
        let before = w.fake.shell_ids("cargo build").len();
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        let row = w.store.task(&task).await.unwrap().unwrap();
        assert_eq!((row.state, row.data.send_backs), (TaskState::SentBack, 1), "{name}");
        let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
        assert_eq!(reason.contains("failed both times"), runs == 2, "{name}: {reason}");
        // Main alone is known to pass by now.
        assert_eq!(w.fake.shell_ids("cargo build").len(), before + runs, "{name}");
    }
}

/// A test that failed with the work of three others is nobody's, even when it fails twice in a row:
/// the task stays in the gate, uncharged, and lands once the check passes. The overseer is asked to
/// have the test repaired. One it goes on failing for hears of it after the third time.
#[tokio::test]
async fn a_test_that_fails_with_everybodys_work_is_waited_for_and_not_blamed() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    w.fake.fails_twice.store(true, Ordering::SeqCst);
    // It passed many a second run before, and three tasks tried to repair it.
    let known = json!({"passed": 9, "failed": 0, "at": andaime_store::now_ms(), "told": 0, "repairs": 3});
    let known = json!({"FAIL: tests/test_panel.py (exit #)": known});
    let book = format!("chance.{}", w.ctx.settings.project);
    w.store.set_meta(&book, &known.to_string()).await.unwrap();
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    for name in ["b", "c"] {
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack, "{name}");
    }

    let task = another_task(&w, "d").await;
    let Step::Wait(why) = gate.step().await.unwrap() else { panic!("it is waited for") };
    assert!(why.contains("tests/test_panel.py") && why.contains("Nobody is to blame"), "{why}");
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Gate, 0));
    let last = w.store.gate_attempts_for_run(w.ctx.run_id).await.unwrap().pop().unwrap();
    assert_eq!(
        (last.state, last.cause.as_str(), last.failures),
        (AttemptState::Superseded, "everybodys_tests", 1),
        "everybodys_tests counts toward the non-task bound, never as the task's fault"
    );
    let mut asked = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let andaime_controller::run::RunEvent::Escalation { reason, .. } = event {
            asked.push(reason);
        }
    }
    let [asked] = asked.as_slice() else { panic!("asked once: {asked:?}") };
    assert!(asked.contains("everybody's work") && asked.contains("reliable"), "{asked}");
    w.fake.fails_twice.store(false, Ordering::SeqCst);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));

    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let task = another_task(&w, "e").await;
    for _ in 0..2 {
        assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)));
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::SentBack, 1));
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("6 times in a row"), "{reason}");
}

/// Two parts of a check race for one folder: the first run fails on one of them, the second on the
/// other. No test failed twice on the same files, so the task waits, uncharged, and lands later.
#[tokio::test]
async fn a_check_that_fails_on_another_test_each_time_is_waited_for() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let other = "FAIL: ci/panel.sh (exit 1)\nPASS: tests/test_panel.py\n[exit code: 1]";
    *w.fake.second_answer.lock().unwrap() = Some(shell_ok(other, 1));

    let task = another_task(&w, "b").await;
    let Step::Wait(why) = gate.step().await.unwrap() else { panic!("it is waited for") };
    let named = why.contains("tests/test_panel.py") && why.contains("ci/panel.sh");
    assert!(named && why.contains("other tests each time") && why.contains("Nobody is to blame"), "{why}");
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Gate, 0));

    *w.fake.second_answer.lock().unwrap() = None;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));
}
