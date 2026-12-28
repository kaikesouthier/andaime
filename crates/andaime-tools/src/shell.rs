//! `shell`: run a command with bash (or sh) in the working directory. The process handling lives
//! in [`crate::process`]; this module is the tool around it and the shared command runner the
//! `test` and `env` tools use too.

use crate::error::ToolError;
use crate::hints;
use crate::input::parse;
use crate::{Tool, ToolCtx};
use andaime_core::{LEFT_RUNNING, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

/// Timeout when the call sets none, in seconds.
const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Longest timeout a call may set, in seconds.
const MAX_TIMEOUT_SECS: u64 = 3600;
/// Bytes of a shell call's output kept free for the closing lines: how it ended, and what still ran then.
const STATUS_RESERVE: usize = 1200;

pub(crate) struct ShellTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".to_owned(),
            description: "Run a bash command in the working directory: you get what it prints and its exit code. It \
                          cannot ask you anything, and what it leaves running in the background is stopped when it \
                          ends. Of a long output you see the start, the end and the failures: write it to a file in \
                          /tmp to search it."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer", "description": "Default 120, at most 3600"}
                },
                "required": ["command"]
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        shell(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["shell"]
    }
}

async fn shell(input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
    let input: Input = parse(input)?;
    if input.command.trim().is_empty() {
        return Err(ToolError::Input("command is empty".to_owned()));
    }
    let timeout_secs = match input.timeout_secs {
        None => DEFAULT_TIMEOUT_SECS,
        Some(0) => return Err(ToolError::Input("timeout_secs must be at least 1".to_owned())),
        Some(secs) => secs.min(MAX_TIMEOUT_SECS),
    };
    // The command runs in the working directory, so that must not be a forbidden one.
    let cwd = ctx.guard.resolve(&ctx.cwd, ".")?;
    let run = run_script(&input.command, &cwd, timeout_secs, ctx, STATUS_RESERVE).await?;
    let ScriptRun {
        mut output,
        truncated,
        exit_code,
        signal,
        timed_out,
        cancelled,
        duration_ms,
        output_bytes,
        leftovers_killed,
        still_ran,
        cleanup_failed,
        failed,
    } = run;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    if leftovers_killed {
        output.push_str(&format!("{LEFT_RUNNING}]\n"));
    }
    if let Some(ran) = still_ran {
        output.push_str(&still_running(&ran));
    }
    if let Some(problem) = &cleanup_failed {
        output.push('[');
        output.push_str(problem);
        output.push_str("]\n");
    }
    output.push_str(&status_line(timed_out, cancelled, exit_code, signal, timeout_secs));
    let hint = match hints::of_its_own_doing(&input.command, exit_code, signal) {
        None => hints::after(&output, exit_code, &cwd).await,
        own => own,
    };
    if let Some(hint) = hint {
        output.push_str(&format!("\n[{hint}]"));
    }
    let metadata = json!({
        "exit_code": exit_code,
        "signal": signal,
        "timed_out": timed_out,
        "cancelled": cancelled,
        "duration_ms": duration_ms,
        "output_bytes": output_bytes,
        "cleanup_failed": cleanup_failed.is_some(),
    });
    let out = if failed { ToolOutput::error(output) } else { ToolOutput::ok(output) };
    Ok(out.with_metadata(metadata).truncated(truncated))
}

/// One finished command, as `shell`, `test` and `env` see it.
pub(crate) struct ScriptRun {
    /// Combined stdout and stderr, head and tail kept when larger than the cap.
    pub(crate) output: String,
    pub(crate) truncated: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) timed_out: bool,
    pub(crate) cancelled: bool,
    pub(crate) duration_ms: u64,
    pub(crate) output_bytes: u64,
    pub(crate) leftovers_killed: bool,
    /// What ran when its time was over, where that is known.
    pub(crate) still_ran: Option<String>,
    pub(crate) cleanup_failed: Option<String>,
    /// Timed out, cancelled, or a remote cleanup failed: not a normal exit.
    pub(crate) failed: bool,
}

impl ScriptRun {
    /// The closing line shown to the model.
    pub(crate) fn status_line(&self, timeout_secs: u64) -> String {
        status_line(self.timed_out, self.cancelled, self.exit_code, self.signal, timeout_secs)
    }
}

/// The line that says where a command stood when its time was over.
pub(crate) fn still_running(ran: &str) -> String {
    format!("[still running when the time was over: {ran}]\n")
}

fn status_line(
    timed_out: bool,
    cancelled: bool,
    exit_code: Option<i32>,
    signal: Option<i32>,
    timeout_secs: u64,
) -> String {
    if timed_out {
        format!("[timed out after {timeout_secs} s; the command and the processes it started were killed]")
    } else if cancelled {
        "[cancelled; the command and the processes it started were killed]".to_owned()
    } else {
        match (exit_code, signal) {
            (Some(code), _) => format!("[exit code: {code}]"),
            (None, Some(signal)) => format!("[killed by signal {signal}{}]", signal_name(signal)),
            (None, None) => "[exit status unknown]".to_owned(),
        }
    }
}

/// Runs `command` in `cwd` with the context's shell host (or this machine), keeping at most
/// `ctx.limits.max_bytes - reserve` bytes of its output. The caller composes the summary and
/// status line from the result.
pub(crate) async fn run_script(
    command: &str,
    cwd: &std::path::Path,
    timeout_secs: u64,
    ctx: &ToolCtx,
    reserve: usize,
) -> Result<ScriptRun, ToolError> {
    #[cfg(unix)]
    {
        run_unix(command, cwd, timeout_secs, ctx, reserve).await
    }
    #[cfg(not(unix))]
    {
        let _ = (command, cwd, timeout_secs, ctx, reserve);
        Err(ToolError::ShellUnsupported(std::env::consts::OS))
    }
}

#[cfg(unix)]
async fn run_unix(
    command: &str,
    cwd: &std::path::Path,
    timeout_secs: u64,
    ctx: &ToolCtx,
    reserve: usize,
) -> Result<ScriptRun, ToolError> {
    use crate::capture::HeadTail;
    use crate::process::{End, local_command, run};

    tracing::debug!(cwd = %cwd.display(), command = crate::capture::split_at_most(command, 200).0, "shell");
    let (cmd, remote) = if let Some(host) = &ctx.shell_host {
        let prepared = host.prepare(command, cwd).await.map_err(ToolError::Host)?;
        (prepared.command, prepared.remote)
    } else {
        let mut cmd = local_command(command, cwd);
        cmd.envs(ctx.env.iter().map(|(name, value)| (name, value)));
        (cmd, None)
    };
    let capture = HeadTail::new(ctx.limits.max_bytes.saturating_sub(reserve));
    let done = run(cmd, remote, std::time::Duration::from_secs(timeout_secs), capture, ctx).await?;
    let (output, truncated) = done.output;
    let exit_code = done.status.code();
    let signal = std::os::unix::process::ExitStatusExt::signal(&done.status);
    // A call whose processes may still run is not a success, whatever its exit code.
    let failed = done.end != End::Exited || done.cleanup_failed.is_some();
    let duration_ms = u64::try_from(done.duration.as_millis()).unwrap_or(u64::MAX);
    Ok(ScriptRun {
        output,
        truncated,
        exit_code,
        signal,
        timed_out: done.end == End::TimedOut,
        cancelled: done.end == End::Cancelled,
        duration_ms,
        output_bytes: done.output_bytes,
        leftovers_killed: done.leftovers_killed,
        still_ran: done.still_ran,
        cleanup_failed: done.cleanup_failed,
        failed,
    })
}

/// ` (SIGSEGV)` for a known signal number.
#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    nix::sys::signal::Signal::try_from(signal).map(|s| format!(" ({})", s.as_str())).unwrap_or_default()
}

#[cfg(not(unix))]
fn signal_name(_signal: i32) -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, run_err};

    #[tokio::test]
    async fn bad_input_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("shell", json!({"command": "  "}), &ctx).await;
        assert!(msg.contains("command is empty"), "{msg}");
        let msg = run_err("shell", json!({"command": "true", "timeout_secs": 0}), &ctx).await;
        assert!(msg.contains("timeout_secs must be at least 1"), "{msg}");
        let msg = run_err("shell", json!({"command": "true", "timeout": 5}), &ctx).await;
        assert!(msg.contains("unknown field `timeout`"), "{msg}");
    }

    #[tokio::test]
    async fn a_forbidden_working_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &["."]);
        let msg = run_err("shell", json!({"command": "true"}), &ctx).await;
        assert!(msg.contains("may not access"), "{msg}");
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn the_shell_needs_a_unix_worker() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("shell", json!({"command": "echo hi"}), &ctx).await;
        assert!(msg.starts_with("the shell tool needs a Unix worker"), "{msg}");
    }
}
