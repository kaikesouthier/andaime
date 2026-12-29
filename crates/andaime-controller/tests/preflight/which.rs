//! Which checks a preflight runs.

use crate::link::shell_ok;
use crate::world::{World, check, gate, plain, world};
use andaime_controller::run::{CacheMode, Check, ControllerTool, GateSettings};
use andaime_store::{PreflightState, TaskState, TestCounts};

#[tokio::test]
async fn preflight_runs_only_opted_in_checks_and_optional_done_test() {
    let w = world(
        gate(true, true, 300, CacheMode::Off, None),
        vec![
            check("lint", "lint command", false),
            check("unit", "unit command", true),
            check("docs", "docs command", false),
        ],
        "cargo test",
    )
    .await;
    w.link.set_command("unit command", shell_ok("3 passed in 0.01s\n[exit code: 0]", 0));
    // Exit 0 but zero tests: the task done-test must fail with judge_done_test rules.
    w.link.set_command("cargo test", shell_ok("0 passed in 0.01s\n[exit code: 0]", 0));
    let tool = w.tool();
    let caller = w.caller();
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.40", &World::finish_args()).await;
    assert!(r.is_error, "{}", r.content);
    assert!(r.content.contains("pre-gate check `done-test` failed"), "{}", r.content);
    assert!(r.content.contains("ran no test") && r.content.contains("`blocked`"), "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty());
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Failed);
    let names: Vec<(&str, &str)> = pf.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(names, [("unit", "pass"), ("done-test", "fail")]);
    let commands = w.link.commands_run();
    assert_eq!(commands, ["unit command", "cargo test"], "only the opted-in check and done-test ran");
    let told = format!("export CHECK_BASE={}\n", pf.base);
    let asked = w.link.execs.lock().unwrap().iter().any(|e| {
        let command = e.input["command"].as_str().unwrap_or_default();
        command.starts_with(&told) && plain(command) == "unit command"
    });
    assert!(asked && !pf.base.is_empty(), "it can see what the change is about");
    let ids = w.link.ids();
    let fp_unit = andaime_controller::run::repo::fingerprint("unit command");
    let fp_done = andaime_controller::run::repo::fingerprint("cargo test");
    assert!(ids.iter().any(|id| id.starts_with(&format!("builder-01.1.1.40.pf.check1-{fp_unit}"))), "{ids:?}");
    assert!(ids.iter().any(|id| id.starts_with(&format!("builder-01.1.1.40.pf.check3-{fp_done}"))), "{ids:?}");

    // With a real passing done-test the finish enters the gate and its counts feed the task.
    w.link.set_command("cargo test", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.41", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Passed);
    assert_eq!(task.data.tests, Some(TestCounts { passed: 5, failed: 0 }));
}

/// A task whose test is the gate's own long check: nobody waits for it at `finish`.
#[tokio::test]
async fn a_done_test_that_is_a_long_check_of_the_gate_is_left_to_it() {
    let long = Check { timeout_secs: 900, ..check("ci", "sh ci.sh", false) };
    let w =
        world(gate(true, true, 300, CacheMode::Off, None), vec![long, check("unit", "unit", true)], "sh ci.sh").await;
    w.link.set_command("unit", shell_ok("3 passed in 0.01s\n[exit code: 0]", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.40", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(w.link.commands_run(), ["unit"]);
}

/// A check that only `finish` runs stops a slip at once, and says nothing of a change that touches
/// only what it ignores. The gate does not know it.
#[tokio::test]
async fn a_check_for_finish_only_runs_there_and_not_for_files_it_ignores() {
    let quick = |ignore: &str| Check { ignore: vec![ignore.into()], ..check("quick", "quick tests", true) };
    let settings =
        |ignore: &str| GateSettings { at_finish: vec![quick(ignore)], ..gate(true, false, 300, CacheMode::Off, None) };
    // The commit changes `app.py`.
    let w = world(settings("docs/**"), vec![check("ci", "sh ci.sh", false)], "").await;
    w.link.set_command("quick tests", shell_ok("FAIL: tests/test_app.py\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.42", &World::finish_args()).await;
    assert!(r.is_error && r.content.contains("pre-gate check `quick` failed"), "{}", r.content);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Running);
    w.link.set_command("quick tests", shell_ok("ok\n[exit code: 0]", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.43", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.preflight.unwrap().state), (TaskState::Gate, PreflightState::Passed));
    let gate_checks: Vec<&str> = w.ctx.settings.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(gate_checks, ["ci"]);

    let w = world(settings("*.py"), vec![check("ci", "sh ci.sh", false)], "").await;
    w.link.set_command("quick tests", shell_ok("FAIL: tests/test_app.py\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.44", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(w.link.commands_run().is_empty(), "nothing it looks at changed: {:?}", w.link.commands_run());
}
