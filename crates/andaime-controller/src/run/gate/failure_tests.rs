use super::report::{REPORT_WHOLE, TRACEBACK};
use super::unreadable::unclosed_shell_quote;
use super::*;
use andaime_core::ToolOutput;
use serde_json::json;

fn out(content: &str, exit: i64) -> ToolOutput {
    ToolOutput::ok(content).with_metadata(json!({"exit_code": exit}))
}

#[test]
fn command_not_found_and_missing_modules_are_environment_faults() {
    let bare_python = out("/bin/bash: line 1: python: command not found\n[exit code: 127]", 127);
    let fault = classify_env_failure("python -m unittest tests.test_a", &bare_python).unwrap();
    assert_eq!(fault.cause, "env_command_not_found");
    assert!(fault.detail.contains("python"));

    let missing_pytest = out("/usr/bin/python3: No module named pytest\n[exit code: 1]", 1);
    let fault = classify_env_failure("python3 -m pytest tests/test_a.py", &missing_pytest).unwrap();
    assert_eq!(fault.cause, "env_missing_module");

    let missing_bare_pytest = out("sh: 1: pytest: not found\n[exit code: 127]", 127);
    let fault = classify_env_failure("pytest -q", &missing_bare_pytest).unwrap();
    assert_eq!(fault.cause, "env_command_not_found");

    let missing_binary = out("env: python3: No such file or directory", 1);
    assert_eq!(classify_env_failure("python3 -m unittest", &missing_binary).unwrap().cause, "env_toolchain");
}

#[test]
fn a_check_that_names_what_failed_could_run() {
    let missing = "sh: 1: tsc: not found";
    assert!(could_not_run("./ci.sh", &out(&format!("{missing}\n[exit code: 127]"), 127)));
    let named = format!("PASS: tests/test_a.py\nFAIL: tests/test_panel.py (exit 1)\n  {missing}\n[exit code: 1]");
    assert!(!could_not_run("./ci.sh", &out(&named, 1)));
}

#[test]
fn real_test_failures_are_not_environment_faults() {
    let failed = out("AssertionError: 'command not found' != 'ok'\nFAILED tests/test_a.py::test_x\n[exit code: 1]", 1);
    assert_eq!(classify_env_failure("python3 -m unittest tests.test_a", &failed), None);
    let module_err = out("ModuleNotFoundError: No module named 'myapp'\n[exit code: 1]", 1);
    assert_eq!(
        classify_env_failure("python3 -m unittest tests.test_app", &module_err),
        None,
        "a test importing a missing app module is not the runner module missing"
    );
    let pytest_module = out("No module named 'myapp'\n[exit code: 1]", 1);
    assert_eq!(classify_env_failure("python3 -m pytest tests/test_app.py", &pytest_module), None);
}

/// A test script that goes on after a failure: the failing test is far from the end, under
/// hundreds of tests that passed after it.
#[test]
fn a_report_names_the_failing_test_that_passing_ones_bury() {
    let mut log: Vec<String> = (0..200).map(|i| format!("ok {i} - lint rule {i}")).collect();
    log.push("FAIL: tests/test_tokens.sh: expected 3 tokens, got 2".into());
    log.push("  at line 41 of tests/test_tokens.sh".into());
    log.extend((200..900).map(|i| format!("PASS: tests/test_case_{i}.sh")));
    log.push("1 of 901 tests failed".into());
    log.push("[exit code: 1]".into());
    let log = log.join("\n");
    let report = failure_report(&log);
    assert!(report.contains("tests/test_tokens.sh: expected 3 tokens, got 2"), "{report}");
    assert!(report.contains("at line 41"), "what follows the failure is kept: {report}");
    assert!(report.contains("[exit code: 1]"), "and the end: {report}");
    assert!(!report.contains("test_case_500"), "what passed is left out: {report}");
    assert!(report.len() < 6000, "{} bytes", report.len());
    assert_eq!(first_failing_line(&log), Some("FAIL: tests/test_tokens.sh: expected 3 tokens, got 2"));
}

/// Seen live: a check takes the commit out eight times for its parts, and git explains each time what that is.
#[test]
fn a_report_has_room_for_every_failure_and_none_for_gits_advice() {
    let advice = "Note: switching to 'ad68b2734f02a16c2325e083b717824a06deec70'.\n\n\
        You are in 'detached HEAD' state. You can look around, make experimental\n\
        changes and commit them, and you can discard any commits you make in this\n\
        state without impacting any branches by switching back to a branch.\n\n\
        If you want to create a new branch to retain commits you create, you may\n\
        do so (now or later) by using -c with the switch command. Example:\n\n\
        \u{20} git switch -c <new-branch-name>\n\nOr undo this operation with:\n\n\u{20} git switch -\n\n\
        Turn off this advice by setting config variable advice.detachedHead to false\n\n";
    let first = "FAIL: tests/test_order.py (exit 1)\n  AssertionError: no 409 in the results\n";
    let second = "FAIL: tests/test_credit.py (exit 1)\n  AssertionError: 5 != 4\n";
    let log = format!(
        "HEAD is now at ad68b27\n{}{first}{}{second}{advice}[exit code: 1]",
        advice.repeat(4),
        advice.repeat(3)
    );
    assert!(log.len() > REPORT_WHOLE);
    let report = failure_report(&log);
    assert!(report.contains("no 409 in the results") && report.contains("5 != 4"), "{report}");
    assert!(report.contains("HEAD is now at ad68b27") && report.contains("[exit code: 1]"), "{report}");
    for told in ["detached", "switch", "Turn off", "undo"] {
        assert!(!report.contains(told), "{told}: {report}");
    }
}

/// A check that lists what it found and then sums it up: only the sum names a failure, and
/// it was all the builder got.
#[test]
fn a_report_shows_what_the_failing_line_sums_up() {
    let mut log: Vec<String> = (0..400).map(|i| format!("PASS: page {i} looks as it should")).collect();
    log.extend((0..60).map(|i| format!("  looking at /en/guides/{i}/")));
    log.push("  /en/pricing/ at 375 px: the page scrolls sideways, 41 px past its 375 px".into());
    log.push("FAIL: visual checks (unexpected findings above)".into());
    log.push("[exit code: 1]".into());
    let report = failure_report(&log.join("\n"));
    assert!(report.contains("/en/pricing/ at 375 px: the page scrolls sideways"), "{report}");
    assert!(!report.contains("page 399 looks"), "what passed is left out: {report}");
    assert!(report.len() < 6000, "{} bytes", report.len());
}

/// Tests that passed left tracebacks of their threads, and a worker had cut out that they passed: the report
/// began with those, twice, and the builder read on where nothing was wrong.
#[test]
fn a_report_begins_with_the_failed_test_and_not_with_what_others_printed() {
    let mut log: Vec<String> = Vec::new();
    for i in 0..40 {
        log.push("Traceback (most recent call last):".into());
        log.push(format!("  File \"/work/core/jobs.py\", line {i}, in claim"));
        log.push("sqlite3.OperationalError: cannot commit - no transaction is active".into());
    }
    log.push("FAIL: tests/test_reuse.py (exit 1)".into());
    log.push("  FAIL: test_cold_lane (tests.test_reuse.Reuse.test_cold_lane)".into());
    log.push("  Traceback (most recent call last):".into());
    log.push("  AssertionError: 0 not greater than or equal to 1 : it must build once".into());
    log.push("  FAILED (failures=1)".into());
    let report = failure_report(&log.join("\n"));
    let (names, rest) = report.split_once(BEFORE).unwrap();
    assert!(names.starts_with("The lines that name the failure:\nFAIL: tests/test_reuse.py (exit 1)\n"), "{names}");
    assert!(names.contains("it must build once"), "{names}");
    let (before, on) = rest.split_once("The output from the first of them on").unwrap();
    assert!(before.contains("cannot commit"), "for runners that name a test after its output: {before}");
    assert!(on.contains("FAIL: test_cold_lane") && !on.contains("cannot commit"), "{on}");
    assert_eq!(first_failing_line(&log.join("\n")), Some("FAIL: tests/test_reuse.py (exit 1)"));
    assert!(!names.lines().any(|l| l.trim() == TRACEBACK), "{names}");
}

/// Where a runner has only a sum at the end, the first story is told, as unittest's errors are.
#[test]
fn a_report_begins_with_the_first_story_when_only_a_sum_names_it() {
    let mut log = vec!["ERROR: test_a (tests.test_a.A.test_a)".to_owned(), TRACEBACK.into()];
    log.extend((0..300).map(|i| format!("  File \"/work/a.py\", line {i}, in a")));
    log.push("ModuleNotFoundError: No module named 'b'".into());
    log.push("FAILED (errors=1)".into());
    let report = failure_report(&log.join("\n"));
    assert!(report.starts_with("The lines that name the failure:\nERROR: test_a"), "{report}");
    let (_, on) = report.split_once("The output from the first of them on").unwrap();
    assert!(on.contains("line 3, in a") && on.contains("No module named 'b'"), "{on}");
}

#[test]
fn a_report_is_whole_when_short_and_bounded_whatever_the_output() {
    assert_eq!(failure_report("boom\n[exit code: 2]\n"), "boom\n[exit code: 2]");
    let silent = failure_report(&"nothing to see here\n".repeat(2000));
    assert!(silent.len() <= REPORT_WHOLE + 16, "{} bytes", silent.len());
    let one_line = failure_report(&format!("error: {}", "é".repeat(100_000)));
    assert!(one_line.starts_with("The lines that name the failure:\nerror: é"), "{one_line}");
    assert!(one_line.len() < 6000, "{} bytes", one_line.len());
    let many = failure_report(&"FAILED tests/test_a.py::test_x - assert 1 == 2\n".repeat(5000));
    assert!(many.contains("more like these") && many.len() < 6000, "{} bytes", many.len());
    // A count of nothing failed names no failure.
    assert_eq!(first_failing_line("FAILED: 0\n0 failed\nall good"), None);
    assert_eq!(first_failing_line("error: could not compile\ntest a ... FAILED"), Some("test a ... FAILED"));
}

#[test]
fn a_failure_says_how_the_command_ended() {
    assert_eq!(how_it_ended(&out("x", 101)), "exit code 101");
    let ended = |meta| how_it_ended(&ToolOutput::ok("x").with_metadata(meta));
    assert_eq!(ended(json!({"exit_code": null, "timed_out": true})), "it timed out");
    assert_eq!(ended(json!({"exit_code": null, "signal": 9})), "killed by signal 9");
    assert_eq!(ended(json!({})), "no exit code");
}

#[test]
fn a_done_test_with_an_open_quote_is_not_shell_and_everything_else_is_left_to_the_shell() {
    for bad in
        ["python3 -c 'print(1)", "python3 -c \"print(1)", "echo `date", "sh -c \"echo $(cat 'a)\"", "echo 'it''s"]
    {
        assert!(unclosed_shell_quote(bad).is_some(), "{bad}");
    }
    for good in [
        "sh ./ci.sh",
        "python3 -c 'import sys; sys.exit(\"a\" != \"b\")'",
        "python3 -c \"print('it')\"",
        "echo it\\'s",
        "echo \"$(cat \"a b\")\"",
        "echo \"it's\"",
        "echo $'it\\'s'",
        "test -f a # it's a comment",
        "echo a#'b'",
        "python3 - <<'EOF'\nprint(\"it's\")\nEOF",
        "echo `echo \"a\"`",
    ] {
        assert_eq!(unclosed_shell_quote(good), None, "{good}");
    }
}

#[test]
fn only_the_shell_that_runs_the_command_can_call_it_invalid() {
    let bash = out("/bin/bash: -c: line 1: unexpected EOF while looking for matching `''\n[exit code: 2]", 2);
    assert!(shell_syntax_fault(&bash).is_some_and(|line| line.contains("unexpected EOF")));
    let dash = out("/bin/sh: 1: Syntax error: end of file unexpected (expecting \"fi\")\n[exit code: 2]", 2);
    assert!(shell_syntax_fault(&dash).is_some());
    // A script of the task that does not parse is the task's own fault.
    assert_eq!(shell_syntax_fault(&out("./ci.sh: line 3: syntax error near unexpected token", 2)), None);
    assert_eq!(shell_syntax_fault(&out("/bin/sh: 1: Syntax error: x", 0)), None, "it passed");
}

#[test]
fn only_the_python_that_reads_the_command_can_call_it_invalid() {
    let bad = "python3 -c \"import a; time.sleep(2); try: a.f() finally: a.stop()\"";
    assert!(unreadable_done_test(bad).is_some_and(|why| why.contains("`try`")));
    assert_eq!(unreadable_done_test("python3 -c \"import a; assert a.f()\""), None);
    assert!(unreadable_done_test("python3 -c 'print(1)").is_some_and(|why| why.contains("single quote")));

    let said = "  File \"<string>\", line 1\n    import a; try: a.f()\n              ^^^\nSyntaxError: invalid syntax\n[exit code: 1]";
    assert_eq!(python_syntax_fault(bad, &out(said, 1)).as_deref(), Some("Python says SyntaxError: invalid syntax"));
    assert_eq!(python_syntax_fault(bad, &out(said, 0)), None, "it passed");
    assert_eq!(python_syntax_fault("python3 -m unittest", &out(said, 1)), None, "the code is not the packet's");
    // A module of the task that does not parse is the task's own fault.
    let theirs = "Traceback (most recent call last):\n  File \"<string>\", line 1, in <module>\n  File \"/w/a.py\", line 3\n    def\n       ^\nSyntaxError: invalid syntax";
    assert_eq!(python_syntax_fault("python3 -c 'import a'", &out(theirs, 1)), None);
}

#[test]
fn noop_done_tests_are_flagged_and_real_commands_are_not() {
    assert!(noop_done_test("true").is_some());
    assert!(noop_done_test(": ").is_some());
    assert!(noop_done_test("echo ok").is_some());
    assert!(noop_done_test("python3 -c \"import sys; sys.exit(0)\"").is_some());
    assert!(noop_done_test("python3 -c \"import sys; sys.exit(0 if 'T-2698 reissue placeholder' else 1)\"").is_some());
    assert!(noop_done_test("python -c 'print(\"ok\")'").is_some());
    assert!(noop_done_test("python3 -c \"import sys; sys.exit(0 if check() else 1)\"").is_none());
    assert!(noop_done_test("python3 -c \"import app\"").is_none());
    assert!(noop_done_test("python3 -m unittest tests.test_a").is_none());
    assert!(noop_done_test("sh ./ci.sh").is_none());
    assert!(noop_done_test("true && python3 -m unittest tests.test_a").is_none());
    assert!(noop_done_test("echo ok | grep -q ok").is_none());
}

#[test]
fn causes_map_to_classes_and_only_task_faults_charge_the_task() {
    assert_eq!(class_of("env_command_not_found"), FailureClass::Environment);
    assert_eq!(class_of("env_missing_module"), FailureClass::Environment);
    assert_eq!(class_of("baseline_red_main"), FailureClass::BaselineRedMain);
    assert_eq!(class_of("infra"), FailureClass::WorkerInfra);
    assert_eq!(class_of("worker_gone"), FailureClass::WorkerInfra);
    assert_eq!(class_of("conflict"), FailureClass::Conflict);
    assert_eq!(class_of("main_moved_external"), FailureClass::StaleBase);
    assert_eq!(class_of("audit"), FailureClass::AuditSendBack);
    assert_eq!(class_of("audit_no_verdict"), FailureClass::AuditNoVerdict);
    assert_eq!(class_of("packet_invalid_noop_done_test"), FailureClass::PacketInvalid);
    assert_eq!(class_of("check"), FailureClass::TaskCode);
    assert_eq!(class_of("done_test"), FailureClass::TaskCode);
    assert!(FailureClass::TaskCode.charges_task());
    assert!(FailureClass::Conflict.charges_task());
    assert!(FailureClass::AuditSendBack.charges_task());
    for class in [
        FailureClass::Environment,
        FailureClass::BaselineRedMain,
        FailureClass::WorkerInfra,
        FailureClass::StaleBase,
        FailureClass::AuditNoVerdict,
        FailureClass::PacketInvalid,
    ] {
        assert!(!class.charges_task(), "{class:?}");
    }
}

#[test]
fn non_task_faults_are_bounded_and_baseline_is_never_bounded_like_one() {
    for cause in [
        "infra",
        "env_command_not_found",
        "env_missing_module",
        "env_toolchain",
        "env_changed",
        "worker_fault",
        "worker_lost_checkout",
        "worker_gone",
        "audit_unavailable",
        "everybodys_tests",
    ] {
        assert!(bounds_retries(cause), "{cause}");
        assert!(!class_of(cause).charges_task(), "{cause} never charges the task");
    }
    for cause in [
        "baseline_red_main",
        "check",
        "done_test",
        "conflict",
        "audit",
        "audit_no_verdict",
        "plan_changed",
        "task_branch_changed",
        "worker_conflict",
        "below_moved",
        "below_fails",
        "main_moved_external",
        "packet_invalid_noop_done_test",
    ] {
        assert!(!bounds_retries(cause), "{cause}");
    }
}
