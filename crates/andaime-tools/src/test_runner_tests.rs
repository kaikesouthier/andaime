use super::counts::{parse_cargo, parse_go, parse_node, parse_pytest, parse_unittest};
use super::*;
use crate::PathGuard;
use crate::testutil::{ctx_in, run_err};
use serde_json::json;
use std::collections::BTreeSet;

fn env_with(commands: &[(&str, &str)], modules: &[(&str, &str)]) -> Environment {
    Environment {
        os: "Linux".into(),
        path: "/usr/bin".into(),
        commands: commands
            .iter()
            .map(|(name, _)| {
                (
                    (*name).to_owned(),
                    crate::env::CommandInfo { path: format!("/usr/bin/{name}"), version: String::new() },
                )
            })
            .collect(),
        modules: modules.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect::<BTreeSet<_>>(),
    }
}

#[test]
fn unittest_counts_are_parsed_with_failures_errors_and_skips() {
    let out = "\
test_a (tests.test_a.TestA) ... ok
test_b (tests.test_a.TestA) ... FAIL
test_c (tests.test_a.TestA) ... ERROR
test_d (tests.test_a.TestA) ... skipped 'no db'
----------------------------------------------------------------------
Ran 4 tests in 0.004s

FAILED (failures=1, errors=1, skipped=1)
";
    let c = parse_unittest(out).unwrap();
    assert_eq!(c, TestCounts { passed: 1, failed: 1, errors: 1, skipped: 1, total: 4 });
    let ok = "Ran 12 tests in 0.123s\n\nOK (skipped=2)\n";
    assert_eq!(parse_unittest(ok).unwrap(), TestCounts { passed: 10, failed: 0, errors: 0, skipped: 2, total: 12 });
    let zero = "Ran 0 tests in 0.000s\n\nOK\n";
    assert_eq!(parse_unittest(zero).unwrap(), TestCounts::default());
    assert!(parse_unittest("nothing here").is_none());
}

#[test]
fn pytest_cargo_node_go_and_generic_summaries_are_parsed() {
    let pytest = "tests/test_a.py ..F\n==== 12 passed, 1 failed, 2 skipped in 0.31s ====";
    assert_eq!(parse_pytest(pytest).unwrap(), TestCounts { passed: 12, failed: 1, errors: 0, skipped: 2, total: 15 });
    assert_eq!(parse_pytest("==== no tests ran in 0.01s ====").unwrap(), TestCounts::default());
    let cargo = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
                     test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
    assert_eq!(parse_cargo(cargo).unwrap(), TestCounts { passed: 5, failed: 1, errors: 0, skipped: 1, total: 7 });
    let tap = "# tests 4\n# pass 3\n# fail 1\n# skipped 0\n";
    assert_eq!(parse_node(tap).unwrap(), TestCounts { passed: 3, failed: 1, errors: 0, skipped: 0, total: 4 });
    let jest = "Tests:       1 failed, 2 skipped, 5 passed, 8 total\n";
    assert_eq!(parse_node(jest).unwrap(), TestCounts { passed: 5, failed: 1, errors: 0, skipped: 2, total: 8 });
    let go = "--- PASS: TestA (0.00s)\n--- FAIL: TestB (0.01s)\n--- SKIP: TestC (0.00s)\n";
    assert_eq!(parse_go(go).unwrap(), TestCounts { passed: 1, failed: 1, errors: 0, skipped: 1, total: 3 });
    // The hint picks the right parser, and unpicked output still falls back through all of them.
    let auto = parse_counts("Ran 2 tests in 0.01s\n\nOK\n", "").unwrap();
    assert_eq!(auto.total, 2);
    let hinted = parse_counts("1 passed, 1 failed in 0.1s", "pytest").unwrap();
    assert_eq!((hinted.passed, hinted.failed), (1, 1));
}

#[test]
fn commands_with_missing_python_or_pytest_are_refused_with_the_working_alternative() {
    let only_py3 = env_with(&[("python3", ""), ("bash", "")], &[("python3", "unittest")]);
    let msg = check_command("python -m unittest", &only_py3).unwrap_err().to_string();
    assert!(msg.contains("`python` is not installed") && msg.contains("python3"), "{msg}");
    let msg = check_command("PYTHONPATH=. python -m unittest", &only_py3).unwrap_err().to_string();
    assert!(msg.contains("`python` is not installed"), "{msg}");
    let msg = check_command("pytest -q", &only_py3).unwrap_err().to_string();
    assert!(msg.contains("pytest is not installed") && msg.contains("python3 -m unittest discover -v"), "{msg}");
    let msg = check_command("python3 -m pytest -q", &only_py3).unwrap_err().to_string();
    assert!(msg.contains("pytest is not installed"), "{msg}");
    assert!(check_command("python3 -m unittest discover -v", &only_py3).is_ok());
    assert!(check_command("make test", &only_py3).is_ok(), "unrelated commands are left to the shell");
    let with_pytest = env_with(&[("python3", ""), ("pytest", "")], &[("python3", "unittest"), ("python3", "pytest")]);
    assert!(check_command("pytest -q", &with_pytest).is_ok());
    assert!(check_command("python3 -m pytest", &with_pytest).is_ok());
    assert!(check_command("   ", &with_pytest).is_err());
    let no_python = env_with(&[("bash", "")], &[]);
    let msg = check_command("python3 -m unittest", &no_python).unwrap_err().to_string();
    assert!(msg.contains("No Python interpreter"), "{msg}");
}

#[test]
fn project_detection_chooses_unittest_unless_pytest_is_really_available() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_sum.py"), "import unittest\n").unwrap();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let only_unittest = env_with(&[("python3", "")], &[("python3", "unittest")]);
    assert_eq!(detect_command(&guard, &cwd, &only_unittest).unwrap(), "python3 -m unittest discover -s tests -v");
    // A pytest config without an importable pytest module still picks unittest: no silent dependency.
    std::fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &only_unittest).unwrap(), "python3 -m unittest discover -s tests -v");
    let with_pytest = env_with(&[("python3", "")], &[("python3", "pytest")]);
    assert_eq!(detect_command(&guard, &cwd, &with_pytest).unwrap(), "python3 -m pytest -q");
}

#[test]
fn python_tests_outside_a_root_tests_directory_are_discovered_from_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("test_sum.py"), "import unittest\n").unwrap();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let only_unittest = env_with(&[("python3", "")], &[("python3", "unittest")]);
    assert_eq!(detect_command(&guard, &cwd, &only_unittest).unwrap(), "python3 -m unittest discover -v");
    // A nested tests directory is not a root-level discovery directory either.
    std::fs::create_dir_all(root.join("src/tests")).unwrap();
    std::fs::write(root.join("src/tests/test_more.py"), "import unittest\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &only_unittest).unwrap(), "python3 -m unittest discover -v");
}

#[test]
fn a_stray_python_file_does_not_override_a_package_json_test_script() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("scripts")).unwrap();
    std::fs::write(root.join("scripts/helper.py"), "print('hi')\n").unwrap();
    std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"node --test"}}"#).unwrap();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let env = env_with(&[("python3", ""), ("npm", ""), ("node", "")], &[("python3", "unittest")]);
    assert_eq!(detect_command(&guard, &cwd, &env).unwrap(), "npm test --silent");
}

#[test]
fn project_detection_handles_other_runtimes_and_explains_when_nothing_matches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let empty = env_with(&[("python3", ""), ("cargo", "")], &[]);
    let err = detect_command(&guard, &cwd, &empty).unwrap_err();
    assert!(
        err.contains("no test command could be detected") && err.contains("python3") && err.contains("cargo"),
        "{err}"
    );

    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &empty).unwrap(), "cargo test --quiet");
    let no_cargo = env_with(&[("python3", "")], &[]);
    let err = detect_command(&guard, &cwd, &no_cargo).unwrap_err();
    assert!(err.contains("cargo is not installed"), "{err}");

    std::fs::remove_file(root.join("Cargo.toml")).unwrap();
    std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"node test.js"}}"#).unwrap();
    let node = env_with(&[("npm", ""), ("node", "")], &[]);
    assert_eq!(detect_command(&guard, &cwd, &node).unwrap(), "npm test --silent");

    std::fs::write(root.join("go.mod"), "module example.com/x\n").unwrap();
    std::fs::remove_file(root.join("package.json")).unwrap();
    let go = env_with(&[("go", "")], &[]);
    assert_eq!(detect_command(&guard, &cwd, &go).unwrap(), "go test ./...");

    std::fs::write(root.join("Makefile"), "build:\n\ttrue\ntest:\n\ttrue\n").unwrap();
    std::fs::remove_file(root.join("go.mod")).unwrap();
    let make = env_with(&[("make", "")], &[]);
    assert_eq!(detect_command(&guard, &cwd, &make).unwrap(), "make test");
}

#[test]
fn a_root_test_directory_is_used_for_unittest_discovery_and_tests_takes_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("test")).unwrap();
    std::fs::write(root.join("test/test_sum.py"), "import unittest\n").unwrap();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let only_unittest = env_with(&[("python3", "")], &[("python3", "unittest")]);
    assert_eq!(detect_command(&guard, &cwd, &only_unittest).unwrap(), "python3 -m unittest discover -s test -v");
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_more.py"), "import unittest\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &only_unittest).unwrap(), "python3 -m unittest discover -s tests -v");
}

#[test]
fn package_json_without_a_test_script_does_not_select_npm_test() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let node = env_with(&[("npm", ""), ("node", "")], &[]);

    // Valid JSON that mentions "test" outside /scripts/test is not a test script.
    std::fs::write(root.join("package.json"), r#"{"name":"test"}"#).unwrap();
    std::fs::write(root.join("sum.test.js"), "test('x', () => {});\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &node).unwrap(), "node --test");

    // A blank test script is no script either.
    std::fs::write(root.join("package.json"), r#"{"keywords":["test"],"scripts":{"test":"  "}}"#).unwrap();
    assert_eq!(detect_command(&guard, &cwd, &node).unwrap(), "node --test");

    // No test files: report the missing script rather than running npm test.
    std::fs::remove_file(root.join("sum.test.js")).unwrap();
    let err = detect_command(&guard, &cwd, &node).unwrap_err();
    assert!(err.contains("package.json has no \"test\" script"), "{err}");

    // Node tests without node installed: report node, not a missing script.
    std::fs::write(root.join("sum.test.js"), "test('x', () => {});\n").unwrap();
    let npm_only = env_with(&[("npm", "")], &[]);
    let err = detect_command(&guard, &cwd, &npm_only).unwrap_err();
    assert!(err.contains("node is not installed"), "{err}");
    assert!(!err.contains("has no \"test\" script"), "{err}");
}

#[test]
fn package_json_valid_test_script_selects_npm_and_malformed_files_fall_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let node = env_with(&[("npm", ""), ("node", "")], &[]);

    std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"node --test"}}"#).unwrap();
    assert_eq!(detect_command(&guard, &cwd, &node).unwrap(), "npm test --silent");
    let node_only = env_with(&[("node", "")], &[]);
    let err = detect_command(&guard, &cwd, &node_only).unwrap_err();
    assert!(err.contains("package.json has a test script but npm is not installed"), "{err}");

    // Commented or trailing-comma package.json falls back to the substring check.
    std::fs::write(root.join("package.json"), "// comment\n{\"scripts\":{\"test\":\"node --test\"},}\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &node).unwrap(), "npm test --silent");

    // Malformed JSON that never names a test script is not treated as having one.
    std::fs::write(root.join("package.json"), "{\"name\":\"demo\",}\n").unwrap();
    std::fs::write(root.join("sum.test.js"), "test('x', () => {});\n").unwrap();
    assert_eq!(detect_command(&guard, &cwd, &node).unwrap(), "node --test");
}

#[test]
fn a_node_project_with_a_tests_directory_is_not_taken_for_python() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/app.test.js"), "test('x', () => {});\n").unwrap();
    std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"node --test"}}"#).unwrap();
    let guard = PathGuard::default();
    let cwd = guard.resolve(root, ".").unwrap();
    let env = env_with(&[("python3", ""), ("npm", ""), ("node", "")], &[("python3", "unittest")]);
    assert_eq!(detect_command(&guard, &cwd, &env).unwrap(), "npm test --silent");
}

#[tokio::test]
async fn bad_input_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let msg = run_err("test", json!({"timeout_secs": 0}), &ctx).await;
    assert!(msg.contains("timeout_secs must be at least 1"), "{msg}");
    let msg = run_err("test", json!({"surprise": 1}), &ctx).await;
    assert!(msg.contains("unknown field `surprise`"), "{msg}");
    let msg = run_err("test", json!({"path": "missing-dir"}), &ctx).await;
    assert!(msg.contains("does not exist"), "{msg}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_tool_runs_unittest_and_reports_counts_and_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("tests")).unwrap();
    std::fs::write(
            dir.path().join("tests/test_sum.py"),
            "import unittest\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1 + 1, 2)\n    def test_bad(self):\n        self.fail('boom')\n",
        )
        .unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = crate::testutil::run("test", json!({}), &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("Command: python3 -m unittest") || out.content.contains("Command: python -m unittest"),
        "{}",
        out.content
    );
    assert!(out.content.contains("Result: failed"), "{}", out.content);
    assert_eq!(out.metadata["tests"]["passed"], 1);
    assert_eq!(out.metadata["tests"]["failed"], 1);
    assert_eq!(out.metadata["tests"]["total"], 2);
    assert_eq!(out.metadata["exit_code"], 1);
    assert!(out.content.contains("boom"), "{}", out.content);
}

#[tokio::test]
async fn compose_reports_counts_and_failure_clearly() {
    let run = ScriptRun {
        output: "Ran 2 tests in 0.01s\n\nOK\n".into(),
        truncated: false,
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        cancelled: false,
        duration_ms: 12,
        output_bytes: 30,
        leftovers_killed: false,
        still_ran: None,
        cleanup_failed: None,
        failed: false,
    };
    let counts = TestCounts { passed: 2, failed: 0, errors: 0, skipped: 0, total: 2 };
    let out = compose("python3 -m unittest -v", true, &run, Some(counts), (300, 12_000));
    assert!(out.content.contains("Result: passed, exit code 0"), "{}", out.content);
    assert!(out.content.contains("Tests: 2 passed, 0 failed, 0 errors, 0 skipped (2 total)"), "{}", out.content);
    assert!(out.content.ends_with("[exit code: 0]"), "{}", out.content);
    assert_eq!(out.metadata["passed"], true);
    assert_eq!(out.metadata["tests"]["total"], 2);
    let failed = ScriptRun { exit_code: Some(1), ..run };
    let out = compose("cmd", false, &failed, None, (300, 12_000));
    assert!(out.content.contains("Result: failed, exit code 1"), "{}", out.content);
    assert!(out.content.contains("no test counts"), "{}", out.content);
    assert!(!out.is_error, "a failing test run is a result, not a tool failure");
    assert!(out.content.contains("(complete)") && !out.truncated);
    let long = ScriptRun { output: "line\n".repeat(9000), output_bytes: 45_000, ..failed };
    let out = compose("cmd", true, &long, None, (300, 12_000));
    assert!(out.truncated && out.content.len() <= 12_000, "{}", out.content.len());
    assert!(out.content.contains("head and tail kept") && out.content.contains("/tmp/out.txt"), "{}", out.content);
    assert!(out.content.ends_with("[exit code: 1]"));
}
