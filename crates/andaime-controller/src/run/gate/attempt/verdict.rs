//! What a check's answer means: passed, failed, or no answer at all, and why.

use super::Ran;
use crate::run::gate::{env, failure};
use crate::run::repo::first_line;
use andaime_core::ToolOutput;
use andaime_store::{CheckCacheEntry, GateCheck, MainTest, TestCounts, now_ms};
use serde_json::Value;

/// What a check says that never started because of its repository's own tool declarations.
pub(in crate::run::gate) const NO_SUCH_TOOLS: &str = "It did not start: the tools this repository declares (mise.toml, .tool-versions, Aptfile and the like) cannot be \
     installed. Correct the declaration.";

/// How the worker begins the line that says its memory ran out, not the sandbox's own.
const NO_MEMORY: &str = "[the worker's memory ran out";
const NO_MEMORY_LEFT: &str = "the worker's memory ran out while it ran";

/// Whether a command that did not pass paid for its neighbours: how it ended says nothing about it.
pub(in crate::run) fn no_memory(out: &ToolOutput) -> Option<&'static str> {
    let passed = !out.is_error && out.metadata.get("exit_code").and_then(Value::as_i64) == Some(0);
    (!passed && out.content.lines().any(|l| l.starts_with(NO_MEMORY))).then_some(NO_MEMORY_LEFT)
}

/// Whether a check passed, from the shell's output.
pub(in crate::run::gate) fn judge(out: &ToolOutput) -> Ran {
    let meta = &out.metadata;
    match env::no_tools(out) {
        Some(env::NoTools::Invalid(why)) => {
            return Ran::Failed(format!("{NO_SUCH_TOOLS}\n{}", failure::failure_report(&why)));
        }
        Some(env::NoTools::Unavailable(why)) => {
            return Ran::Broken(format!("the declared tools are not there: {}", first_line(&why)));
        }
        None => {}
    }
    if let Some(why) = no_memory(out) {
        return Ran::Broken(why.to_owned());
    }
    if failure::ran_out_of_time(out) {
        return Ran::Failed(failure::failure_report(&out.content));
    }
    match meta.get("exit_code").and_then(Value::as_i64) {
        Some(0) if !out.is_error => Ran::Passed,
        Some(_) => Ran::Failed(failure::failure_report(&out.content)),
        None if meta.get("signal").is_some_and(|s| !s.is_null()) => Ran::Failed(failure::failure_report(&out.content)),
        None => Ran::Broken(first_line(&out.content)),
    }
}

/// Why a done-test that exited 0 did not pass, by the tests it counted: one failed, or none ran.
pub(in crate::run) fn counts_against(found: Option<TestCounts>) -> Option<String> {
    match found? {
        TestCounts { failed, .. } if failed > 0 => Some(format!("It exited 0, but {failed} test(s) failed.")),
        TestCounts { passed: 0, .. } => {
            Some("It ran no test: a done-test passes only when it runs at least one.".to_owned())
        }
        _ => None,
    }
}

/// Whether the task's done-test passed: by its exit code, and when its output has test counts,
/// it ran at least one test and none failed.
pub(in crate::run::gate) fn judge_done_test(out: &ToolOutput, found: Option<TestCounts>) -> Ran {
    match (judge(out), counts_against(found)) {
        (Ran::Passed, Some(why)) => Ran::Failed(format!("{}\n\n{why}", failure::failure_report(&out.content))),
        (ran, _) => ran,
    }
}

/// The project done-test's verdict on `commit` from its output: `None` when it could not run.
/// `env` is the environment digest the verdict ran under (empty when the cache was off or the
/// environment incomplete).
pub(in crate::run::gate) fn verdict(
    commit: &str,
    env: &str,
    out: &ToolOutput,
    found: Option<TestCounts>,
) -> Option<MainTest> {
    let (passed, detail) = match judge_done_test(out, found) {
        Ran::Passed => (true, String::new()),
        Ran::Failed(_) => (false, failing_line(found, &out.content)),
        Ran::Broken(_) => return None,
    };
    Some(MainTest { commit: commit.to_owned(), passed, tests: found, detail, at: now_ms(), env: env.to_owned() })
}

/// [`verdict`] from a remembered pass of the same command on the same tree and environment: its
/// test counts judge it, as its output would.
pub(in crate::run::gate) fn remembered_verdict(commit: &str, env: &str, tests: Option<TestCounts>) -> Option<MainTest> {
    let passed = ToolOutput::ok(String::new()).with_metadata(serde_json::json!({"exit_code": 0}));
    verdict(commit, env, &passed, tests)
}

/// Main's verdict on `commit` from a remembered pass of its done-test on the same tree, in the environment `env`.
pub(in crate::run::gate) fn known_pass(commit: &str, env: String, pass: CheckCacheEntry) -> MainTest {
    let CheckCacheEntry { tests, detail, .. } = pass;
    MainTest { commit: commit.to_owned(), passed: true, tests, detail, at: now_ms(), env }
}

/// Why a task goes back whose done-test the shell cannot parse.
pub(in crate::run::gate) fn unreadable_reason(command: &str, why: &str) -> String {
    format!(
        "The task's done-test is not a valid command, so it can never pass: {why}. The task's work is not at fault, and \
         no change to it helps: the done-test has to be corrected. Call `finish` with the outcome `blocked`, and give \
         as the reason a done-test that proves the same and that you ran, best a test file your work adds and the \
         command that runs it. Your work is kept. Command: `{command}`"
    )
}

/// What a failed done-test's output says in one line: its counts when it has them, else its first
/// line that names a failure, else its last line.
fn failing_line(found: Option<TestCounts>, log: &str) -> String {
    match found {
        Some(c) if c.failed > 0 => return describe(c),
        Some(c) if c.passed == 0 => return "it ran no test".into(),
        _ => {}
    }
    let lines = || log.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("[exit code"));
    let failing = failure::first_failing_line(log).or_else(|| {
        lines().find(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("fail") || l.contains("error") || l.contains("panicked")
        })
    });
    let line = failing.or_else(|| lines().next_back()).unwrap_or("it failed without output");
    line.chars().take(300).collect()
}

/// The end of `text`, at most `max` bytes, on a character boundary.
pub(in crate::run) fn tail(text: &str, max: usize) -> String {
    let text = text.trim_end();
    if text.len() <= max {
        return text.to_owned();
    }
    let mut at = text.len() - max;
    while !text.is_char_boundary(at) {
        at += 1;
    }
    format!("[…]\n{}", text.get(at..).unwrap_or_default())
}

pub(in crate::run) fn describe(c: TestCounts) -> String {
    format!("{} passed, {} failed", c.passed, c.failed)
}

/// Shows how the check at `i` stands.
pub(in crate::run) fn set(
    checks: &mut [GateCheck],
    i: usize,
    state: &str,
    detail: String,
    cached: bool,
    duration_ms: Option<u64>,
) {
    if let Some(c) = checks.get_mut(i) {
        c.state = state.into();
        c.detail = detail;
        c.cached = cached;
        c.duration_ms = duration_ms;
    }
}

pub(in crate::run::gate) fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(in crate::run::gate) fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}
