//! `test`: run the project's tests (or a given command) where the agent's shell commands run,
//! and return structured counts, exit code, duration and bounded output.
//!
//! Detection never assumes an external package: the standard library `unittest` runner is the
//! Python default, and `pytest` is only chosen when a pytest config and an importable pytest
//! module are both actually present. A command that calls bare `python` or `pytest` where it is
//! missing is refused with the working alternative instead of failing with exit code 127.

mod command;
mod counts;
mod detect;

use crate::capture::{SEE_ALL, shortened};
use crate::env::{Environment, PROBE, parse_probe};
use crate::error::{ToolError, blocking};
use crate::input::parse;
use crate::shell::{ScriptRun, run_script, still_running};
use crate::text::plural;
use crate::{Tool, ToolCtx};
use andaime_core::{LEFT_RUNNING, ToolOutput, ToolSpec};
use async_trait::async_trait;
use command::check_command;
use counts::{TestCounts, counts_text, framework_hint, parse_counts};
use detect::detect_command;
use serde::Deserialize;
use serde_json::{Value, json};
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
#[path = "test_runner_tests.rs"]
mod tests;
