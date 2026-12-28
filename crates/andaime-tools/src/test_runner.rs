//! `test`: run the project's tests (or a given command) where the agent's shell commands run,
//! and return structured counts, exit code, duration and bounded output.
//!
//! Detection never assumes an external package: the standard library `unittest` runner is the
//! Python default, and `pytest` is only chosen when a pytest config and an importable pytest
//! module are both actually present. A command that calls bare `python` or `pytest` where it is
//! missing is refused with the working alternative instead of failing with exit code 127.

use crate::beneath::{Opened, Target};
use crate::capture::{SEE_ALL, shortened};
use crate::env::{Environment, PROBE, parse_probe};
use crate::error::{ToolError, blocking};
use crate::input::parse;
use crate::shell::{ScriptRun, run_script, still_running};
use crate::text::plural;
use crate::walk::{self, Walk};
use crate::{PathGuard, Tool, ToolCtx};
use andaime_core::{LEFT_RUNNING, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

/// Timeout when the call sets none, in seconds.
const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// Longest timeout a call may set, in seconds.
const MAX_TIMEOUT_SECS: u64 = 3600;
/// The environment probe's own timeout, in seconds.
const PROBE_TIMEOUT_SECS: u64 = 30;
/// Bytes of the run's output kept free for the header, summary and status line.
const SUMMARY_RESERVE: usize = 1800;
/// The most lines of output inspected for counts (the summary is at the end).
const SUMMARY_TAIL_LINES: usize = 20;

pub(crate) struct TestTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for TestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "test".to_owned(),
            description: "Run tests and get the counts, the exit code and the output. Without `command` it finds the \
                          project's own runner (unittest, pytest, cargo, npm, go, make). It installs nothing."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "path": {"type": "string", "description": "Folder to run in"},
                    "timeout_secs": {"type": "integer", "description": "Default 300, at most 3600"}
                }
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.test(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["shell"]
    }
}

impl TestTool {
    async fn test(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(input)?;
        let timeout_secs = match input.timeout_secs {
            None => DEFAULT_TIMEOUT_SECS,
            Some(0) => return Err(ToolError::Input("timeout_secs must be at least 1".to_owned())),
            Some(secs) => secs.min(MAX_TIMEOUT_SECS),
        };
        let shown = input.path.clone().unwrap_or_else(|| ".".to_owned());
        let cwd = ctx.guard.resolve(&ctx.cwd, &shown)?;
        let meta = std::fs::metadata(&cwd).map_err(|e| ToolError::io("read", &shown, e))?;
        if !meta.is_dir() {
            return Err(ToolError::NotDir { path: shown, hint: "pass a directory to run the tests in" });
        }
        let environment = probe_environment(&cwd, ctx).await?;
        let (command, explicit) = if let Some(command) =
            input.command.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            check_command(command, &environment)?;
            (command.to_owned(), true)
        } else {
            let guard = Arc::clone(&ctx.guard);
            let cwd_for_detect = cwd.clone();
            let env_for_detect = environment.clone();
            let detected =
                blocking(move || detect_command(&guard, &cwd_for_detect, &env_for_detect).map_err(ToolError::Input))
                    .await?;
            (detected, false)
        };
        let run = run_script(&command, &cwd, timeout_secs, ctx, SUMMARY_RESERVE).await?;
        let hint = framework_hint(&command);
        let counts = parse_counts(&run.output, hint);
        Ok(compose(&command, explicit, &run, counts, (timeout_secs, ctx.limits.usual())))
    }
}

/// Runs the environment probe in the directory the tests will run in.
async fn probe_environment(cwd: &Path, ctx: &ToolCtx) -> Result<Environment, ToolError> {
    let run = run_script(PROBE, cwd, PROBE_TIMEOUT_SECS, ctx, 400).await?;
    if run.failed {
        return Err(ToolError::Command(format!(
            "could not inspect the environment before running tests: {}",
            run.status_line(PROBE_TIMEOUT_SECS)
        )));
    }
    Ok(parse_probe(&run.output))
}

// ---- command validation and detection -----------------------------------------------------------

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else { return false };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Refuses commands that cannot work in this environment, with the working convention named:
/// bare `python` when only `python3` exists, and `pytest` when it is not installed.
fn check_command(command: &str, env: &Environment) -> Result<(), ToolError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(ToolError::Input("command is empty".to_owned()));
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut it = tokens.iter().skip_while(|t| is_env_assignment(t));
    let first = it.next().copied().unwrap_or_default();
    let second = it.next().copied().unwrap_or_default();
    let third = it.next().copied().unwrap_or_default();
    let python = match first {
        "python" | "python3" => Some(first),
        _ => None,
    };
    if first == "python" && !env.has_command("python") {
        return Err(ToolError::Input(if env.has_command("python3") {
            "`python` is not installed here (only `python3` is). Run `python3 ...` instead; do not add a \
             `python` shim to the repository."
                .to_owned()
        } else {
            "`python` is not installed here. No Python interpreter was found; check `env` before writing a \
             Python done-test."
                .to_owned()
        }));
    }
    if first == "python3" && !env.has_command("python3") {
        return Err(ToolError::Input(if env.has_command("python") {
            "`python3` is not installed here (only `python` is). Run `python ...` instead.".to_owned()
        } else {
            "`python3` is not installed here. No Python interpreter was found; check `env` before writing a \
             Python done-test."
                .to_owned()
        }));
    }
    if first == "pytest" && !env.has_command("pytest") && env.python_for_module("pytest").is_none() {
        return Err(ToolError::Input(no_pytest_message(env)));
    }
    if let Some(interpreter) = python
        && second == "-m"
        && third.split(['/', '\\']).next() == Some("pytest")
        && !env.has_module(interpreter, "pytest")
    {
        return Err(ToolError::Input(no_pytest_message(env)));
    }
    Ok(())
}

fn no_pytest_message(env: &Environment) -> String {
    match env.python() {
        Some(interpreter) => format!(
            "pytest is not installed for {interpreter} here. This environment has the Python standard library: run \
             `{interpreter} -m unittest discover -v` instead (do not add pytest to the project or a shim to the \
             checkout)."
        ),
        None => "pytest is not installed here and no Python interpreter was found; check `env` before choosing a \
                 test command."
            .to_owned(),
    }
}

/// What the checkout looks like, for choosing a runner.
#[derive(Default)]
struct Project {
    python: bool,
    pytest_config: bool,
    tests_dir: bool,
    cargo: bool,
    package_json: Option<String>,
    go: bool,
    makefile: Option<String>,
    node_tests: bool,
}

fn detect_command(guard: &PathGuard, cwd: &Path, env: &Environment) -> Result<String, String> {
    let project = inspect_project(guard, cwd)?;
    let mut problems = Vec::new();
    let py_config = project.pytest_config;
    if project.python {
        if py_config && let Some(py) = env.python_for_module("pytest") {
            return Ok(format!("{py} -m pytest -q"));
        }
        if let Some(py) = env.python() {
            return Ok(if project.tests_dir {
                format!("{py} -m unittest discover -s tests -v")
            } else {
                format!("{py} -m unittest discover -v")
            });
        }
        problems.push("Python tests were found but neither python3 nor python is installed".to_owned());
    }
    if project.cargo {
        if env.has_command("cargo") {
            return Ok("cargo test --quiet".to_owned());
        }
        problems.push("Cargo.toml exists but cargo is not installed".to_owned());
    }
    if let Some(package) = &project.package_json {
        let has_test = package_has_test_script(package);
        if has_test && env.has_command("npm") {
            return Ok("npm test --silent".to_owned());
        }
        if has_test {
            problems.push("package.json has a test script but npm is not installed".to_owned());
        } else if project.node_tests && env.has_command("node") {
            return Ok("node --test".to_owned());
        } else {
            problems.push("package.json has no \"test\" script".to_owned());
        }
    }
    if project.go {
        if env.has_command("go") {
            return Ok("go test ./...".to_owned());
        }
        problems.push("go.mod exists but go is not installed".to_owned());
    }
    if let Some(makefile) = &project.makefile {
        if makefile_has_test_target(makefile) {
            if env.has_command("make") {
                return Ok("make test".to_owned());
            }
            problems.push("the Makefile has a test target but make is not installed".to_owned());
        } else {
            problems.push("the Makefile has no test target".to_owned());
        }
    }
    let installed: Vec<&str> = env.commands.keys().map(String::as_str).collect();
    let available = if installed.is_empty() { "none".to_owned() } else { installed.join(", ") };
    if problems.is_empty() {
        Err(format!(
            "no test command could be detected here (checked Python tests and unittest, Cargo.toml, package.json, \
             go.mod and a Makefile test target). Installed runtimes: {available}. Pass `command` explicitly, for \
             example `python3 -m unittest discover -v`."
        ))
    } else {
        Err(format!(
            "no test command could be determined: {}. Installed runtimes: {available}. Pass `command` explicitly.",
            problems.join("; ")
        ))
    }
}

fn inspect_project(guard: &PathGuard, cwd: &Path) -> Result<Project, String> {
    let mut project = Project::default();
    let marker = |rel: &str| marker_text(guard, cwd, rel);
    let has = |rel: &str| marker_exists(guard, cwd, rel);
    let pyproject = marker("pyproject.toml");
    let setup_cfg = marker("setup.cfg");
    let has_python_marker = has("pyproject.toml")
        || has("setup.py")
        || has("setup.cfg")
        || has("requirements.txt")
        || has("pytest.ini")
        || has("tox.ini");
    project.pytest_config = has("pytest.ini")
        || has("conftest.py")
        || pyproject.as_deref().is_some_and(|t| t.contains("[tool.pytest"))
        || setup_cfg.as_deref().is_some_and(|t| t.contains("[tool:pytest]"));
    project.cargo = has("Cargo.toml");
    project.package_json = marker("package.json");
    project.go = has("go.mod");
    project.makefile = marker("Makefile").or_else(|| marker("makefile")).or_else(|| marker("GNUmakefile"));
    project.tests_dir = has("tests") || has("test");
    // A bounded walk finds Python and Node test files without following links or leaving the folder.
    let guard_arc = Arc::new(guard.clone());
    let mut builder = walk::builder(cwd, &guard_arc, true);
    builder.max_depth(Some(2));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut walk = Walk::new(&builder, 3000, &cancel);
    let mut python_files = 0usize;
    let mut python_tests = 0usize;
    let mut node_tests = 0usize;
    while let Ok(Some(entry)) = walk.next_entry() {
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if walk::is_dir(&entry) {
            if name == "tests" || name == "test" {
                project.tests_dir = true;
            }
            continue;
        }
        if name.ends_with(".py") {
            python_files += 1;
            if name.starts_with("test_") || name.ends_with("_test.py") || name == "conftest.py" {
                python_tests += 1;
            }
        } else if name.ends_with(".test.js")
            || name.ends_with(".test.mjs")
            || name.ends_with(".test.cjs")
            || name.ends_with(".test.ts")
            || name.ends_with(".spec.js")
            || name.ends_with(".spec.ts")
        {
            node_tests += 1;
        }
    }
    project.python = has_python_marker || python_files > 0;
    if python_tests > 0 {
        project.python = true;
        project.tests_dir = true;
    }
    project.node_tests = node_tests > 0;
    Ok(project)
}

fn marker_exists(guard: &PathGuard, cwd: &Path, rel: &str) -> bool {
    let Ok(path) = guard.resolve(cwd, rel) else { return false };
    Target::new(guard, &path, false).and_then(|t| t.metadata()).is_ok_and(|m| m.is_some())
}

fn marker_text(guard: &PathGuard, cwd: &Path, rel: &str) -> Option<String> {
    let path = guard.resolve(cwd, rel).ok()?;
    let target = Target::new(guard, &path, false).ok()?;
    let Opened::File(mut file, meta) = target.open().ok()? else { return None };
    if meta.len() > 256 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    file.by_ref().take(256 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

fn package_has_test_script(package: &str) -> bool {
    if let Ok(value) = serde_json::from_str::<Value>(package)
        && let Some(script) = value.pointer("/scripts/test").and_then(Value::as_str)
    {
        return !script.trim().is_empty();
    }
    // A malformed or commented package.json still counts when it plainly names a test script.
    package.contains("\"test\"")
}

fn makefile_has_test_target(makefile: &str) -> bool {
    makefile.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("test:") || line.starts_with("test :") || line.starts_with("test::")
    })
}

// ---- test output parsing -------------------------------------------------------------------------

/// Counts parsed from a test run's output. For unittest, `total` is the `Ran N tests` line and
/// `passed` is what remains after failures, errors and skips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TestCounts {
    passed: u32,
    failed: u32,
    errors: u32,
    skipped: u32,
    total: u32,
}

fn framework_hint(command: &str) -> &'static str {
    let lower = command.to_ascii_lowercase();
    if lower.contains("unittest") {
        "unittest"
    } else if lower.contains("pytest") {
        "pytest"
    } else if lower.contains("cargo") && lower.contains("test") {
        "cargo"
    } else if lower.contains("go test") {
        "go"
    } else if lower.contains("npm") || lower.contains("node") || lower.contains("jest") || lower.contains("vitest") {
        "node"
    } else {
        ""
    }
}

fn parse_counts(output: &str, hint: &str) -> Option<TestCounts> {
    match hint {
        "unittest" => {
            if let Some(counts) = parse_unittest(output) {
                return Some(counts);
            }
        }
        "pytest" => {
            if let Some(counts) = parse_pytest(output) {
                return Some(counts);
            }
        }
        "cargo" => {
            if let Some(counts) = parse_cargo(output) {
                return Some(counts);
            }
        }
        "node" => {
            if let Some(counts) = parse_node(output) {
                return Some(counts);
            }
        }
        "go" => {
            if let Some(counts) = parse_go(output) {
                return Some(counts);
            }
        }
        _ => {}
    }
    parse_unittest(output)
        .or_else(|| parse_pytest(output))
        .or_else(|| parse_cargo(output))
        .or_else(|| parse_node(output))
        .or_else(|| parse_go(output))
}

fn parse_unittest(output: &str) -> Option<TestCounts> {
    let mut total: Option<u32> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Ran ")
            && let Some((num, tail)) = rest.split_once(' ')
            && tail.starts_with("test")
            && let Ok(n) = num.parse::<u32>()
        {
            total = Some(n);
        }
    }
    let total = total?;
    let mut counts = TestCounts { total, ..TestCounts::default() };
    for line in output.lines() {
        let trimmed = line.trim();
        let detail = if trimmed.starts_with("FAILED") || trimmed.starts_with("OK") {
            trimmed.split_once('(').and_then(|(_, rest)| rest.rsplit_once(')')).map(|(inside, _)| inside)
        } else {
            None
        };
        let Some(detail) = detail else { continue };
        for token in detail.split(',') {
            let Some((key, value)) = token.split_once('=') else { continue };
            let Ok(value) = value.trim().parse::<u32>() else { continue };
            match key.trim() {
                "failures" => counts.failed = value,
                "errors" => counts.errors = value,
                "skipped" => counts.skipped = value,
                _ => {}
            }
        }
    }
    counts.passed =
        counts.total.saturating_sub(counts.failed).saturating_sub(counts.errors).saturating_sub(counts.skipped);
    Some(counts)
}

/// Counts in a pytest-style summary line: `1 failed, 12 passed, 2 skipped in 0.12s`.
fn parse_pytest(output: &str) -> Option<TestCounts> {
    let tail: Vec<&str> = output.lines().rev().take(SUMMARY_TAIL_LINES).collect();
    let mut counts = TestCounts::default();
    let mut found = false;
    for line in tail {
        let cleaned: String = line.chars().map(|c| if c == ',' || c == ';' || c == ':' { ' ' } else { c }).collect();
        let tokens: Vec<&str> = cleaned.split_whitespace().collect();
        for pair in tokens.windows(2) {
            let (Some(n), Some(label)) = (pair.first(), pair.get(1)) else { continue };
            let Ok(n) = n.parse::<u32>() else { continue };
            let label = label.trim_end_matches(['.', ',']).to_ascii_lowercase();
            match label.as_str() {
                "passed" => {
                    counts.passed = counts.passed.saturating_add(n);
                    found = true;
                }
                "failed" => {
                    counts.failed = counts.failed.saturating_add(n);
                    found = true;
                }
                "error" | "errors" => {
                    counts.errors = counts.errors.saturating_add(n);
                    found = true;
                }
                "skipped" => {
                    counts.skipped = counts.skipped.saturating_add(n);
                    found = true;
                }
                "total" => {
                    counts.total = counts.total.max(n);
                    found = true;
                }
                _ => {}
            }
        }
        if line.contains("no tests ran") {
            found = true;
        }
    }
    if !found {
        return None;
    }
    counts.total = counts
        .total
        .max(counts.passed.saturating_add(counts.failed).saturating_add(counts.errors).saturating_add(counts.skipped));
    Some(counts)
}

/// `test result: ok. 12 passed; 0 failed; 2 ignored; ...` lines, summed across binaries.
fn parse_cargo(output: &str) -> Option<TestCounts> {
    let mut counts = TestCounts::default();
    let mut found = false;
    for line in output.lines() {
        let Some((_, rest)) = line.split_once("test result:") else { continue };
        found = true;
        for part in rest.split(';') {
            let tokens: Vec<&str> = part.split_whitespace().collect();
            for pair in tokens.windows(2) {
                let (Some(n), Some(label)) = (pair.first(), pair.get(1)) else { continue };
                let Ok(n) = n.parse::<u32>() else { continue };
                match *label {
                    "passed" => counts.passed = counts.passed.saturating_add(n),
                    "failed" => counts.failed = counts.failed.saturating_add(n),
                    "ignored" => counts.skipped = counts.skipped.saturating_add(n),
                    _ => {}
                }
            }
        }
    }
    if !found {
        return None;
    }
    counts.total = counts.passed.saturating_add(counts.failed).saturating_add(counts.skipped);
    Some(counts)
}

fn parse_node(output: &str) -> Option<TestCounts> {
    let mut tap_tests: Option<u32> = None;
    let mut tap_pass: Option<u32> = None;
    let mut tap_fail: Option<u32> = None;
    let mut tap_skipped: Option<u32> = None;
    let mut jest: Option<TestCounts> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# tests ") {
            tap_tests = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("# pass ") {
            tap_pass = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("# fail ") {
            tap_fail = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("# skipped ") {
            tap_skipped = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("Tests:") {
            let mut counts = TestCounts::default();
            let mut any = false;
            for pair in rest.split_whitespace().collect::<Vec<_>>().windows(2) {
                let (Some(n), Some(label)) = (pair.first(), pair.get(1)) else { continue };
                let Ok(n) = n.parse::<u32>() else { continue };
                match label.trim_end_matches([',', '.']).to_ascii_lowercase().as_str() {
                    "passed" => {
                        counts.passed = counts.passed.saturating_add(n);
                        any = true;
                    }
                    "failed" => {
                        counts.failed = counts.failed.saturating_add(n);
                        any = true;
                    }
                    "skipped" | "todo" => {
                        counts.skipped = counts.skipped.saturating_add(n);
                        any = true;
                    }
                    "total" => {
                        counts.total = counts.total.max(n);
                        any = true;
                    }
                    _ => {}
                }
            }
            if any {
                counts.total =
                    counts.total.max(counts.passed.saturating_add(counts.failed).saturating_add(counts.skipped));
                jest = Some(counts);
            }
        }
    }
    if let Some(tests) = tap_tests {
        let passed = tap_pass.unwrap_or_default();
        let failed = tap_fail.unwrap_or_default();
        let skipped = tap_skipped.unwrap_or_default();
        return Some(TestCounts {
            passed,
            failed,
            errors: 0,
            skipped,
            total: tests.max(passed.saturating_add(failed).saturating_add(skipped)),
        });
    }
    if tap_pass.is_some() || tap_fail.is_some() {
        let passed = tap_pass.unwrap_or_default();
        let failed = tap_fail.unwrap_or_default();
        let skipped = tap_skipped.unwrap_or_default();
        return Some(TestCounts {
            passed,
            failed,
            errors: 0,
            skipped,
            total: passed.saturating_add(failed).saturating_add(skipped),
        });
    }
    jest
}

/// Go's verbose output: one `--- PASS:`/`--- FAIL:`/`--- SKIP:` line per test.
fn parse_go(output: &str) -> Option<TestCounts> {
    let mut counts = TestCounts::default();
    for line in output.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("--- PASS:") {
            counts.passed = counts.passed.saturating_add(1);
        } else if trimmed.starts_with("--- FAIL:") {
            counts.failed = counts.failed.saturating_add(1);
        } else if trimmed.starts_with("--- SKIP:") {
            counts.skipped = counts.skipped.saturating_add(1);
        }
    }
    counts.total = counts.passed.saturating_add(counts.failed).saturating_add(counts.skipped);
    (counts.total > 0).then_some(counts)
}

// ---- composing the result ------------------------------------------------------------------------

fn counts_text(counts: &TestCounts) -> String {
    format!(
        "{} passed, {} failed, {} errors, {} skipped ({} total)",
        counts.passed, counts.failed, counts.errors, counts.skipped, counts.total
    )
}

fn compose(
    command: &str,
    explicit: bool,
    run: &ScriptRun,
    counts: Option<TestCounts>,
    (timeout_secs, most): (u64, usize),
) -> ToolOutput {
    // The counts come from all that was kept of the output; the agent gets what fits its memory.
    let short = shortened(&run.output, run.output_bytes, most.saturating_sub(SUMMARY_RESERVE), SEE_ALL);
    let truncated = run.truncated || short.is_some();
    let output = short.as_deref().unwrap_or(&run.output);
    let ok_exit = run.exit_code == Some(0) && !run.failed;
    let tests_ok = counts.is_none_or(|c| c.failed == 0 && c.errors == 0);
    let outcome = if ok_exit && tests_ok { "passed" } else { "failed" };
    let mut lines = vec![format!("Command: {command}")];
    if !explicit {
        lines.push("(detected automatically; pass `command` to override)".to_owned());
    }
    let mut summary = format!("Result: {outcome}");
    if let Some(code) = run.exit_code {
        summary.push_str(&format!(", exit code {code}"));
    }
    summary.push_str(&format!(" in {:.1} s", run.duration_ms as f64 / 1000.0));
    lines.push(summary);
    if let Some(counts) = counts {
        lines.push(format!("Tests: {}", counts_text(&counts)));
    } else {
        lines.push("Tests: no test counts were found in the output.".to_owned());
    }
    if run.output_bytes > 0 {
        lines.push(format!(
            "Output: {} ({})",
            plural(usize::try_from(run.output_bytes).unwrap_or(usize::MAX), "byte"),
            if truncated { "head and tail kept" } else { "complete" }
        ));
    }
    let mut content = lines.join("\n");
    if !output.is_empty() {
        content.push_str("\n--- output ---\n");
        content.push_str(output);
        if !content.ends_with('\n') {
            content.push('\n');
        }
        if run.leftovers_killed {
            content.push_str(&format!("{LEFT_RUNNING}]\n"));
        }
        if let Some(problem) = &run.cleanup_failed {
            content.push('[');
            content.push_str(problem);
            content.push_str("]\n");
        }
    }
    if let Some(ran) = &run.still_ran {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&still_running(ran));
    }
    content.push_str(&run.status_line(timeout_secs));
    let tests_json = counts.map(|c| {
        json!({
            "passed": c.passed,
            "failed": c.failed,
            "errors": c.errors,
            "skipped": c.skipped,
            "total": c.total,
        })
    });
    let metadata = json!({
        "command": command,
        "detected": !explicit,
        "framework": framework_hint(command),
        "exit_code": run.exit_code,
        "signal": run.signal,
        "timed_out": run.timed_out,
        "cancelled": run.cancelled,
        "duration_ms": run.duration_ms,
        "output_bytes": run.output_bytes,
        "cleanup_failed": run.cleanup_failed.is_some(),
        "passed": ok_exit && tests_ok,
        "tests": tests_json,
    });
    let out = if run.failed { ToolOutput::error(content) } else { ToolOutput::ok(content) };
    out.with_metadata(metadata).truncated(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(
            parse_pytest(pytest).unwrap(),
            TestCounts { passed: 12, failed: 1, errors: 0, skipped: 2, total: 15 }
        );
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
        let with_pytest =
            env_with(&[("python3", ""), ("pytest", "")], &[("python3", "unittest"), ("python3", "pytest")]);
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
}
