use super::*;
use crate::OutputLimits;
use crate::testutil::{ctx_in, ctx_with, run, run_err, run_ok};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[tokio::test]
async fn output_and_exit_code_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("shell", json!({"command": "echo out; echo err >&2; exit 3"}), &ctx).await;
    assert!(out.content.contains("out\n") && out.content.contains("err\n"), "{}", out.content);
    assert!(out.content.ends_with("\n[exit code: 3]"), "{}", out.content);
    assert!(!out.truncated);
    assert_eq!(out.metadata["exit_code"], 3);
    assert_eq!(out.metadata["timed_out"], false);
    assert_eq!(out.metadata["output_bytes"], 8);
    assert!(out.metadata["duration_ms"].is_u64());
}

#[tokio::test]
async fn a_death_by_signal_is_reported_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("shell", json!({"command": "kill -USR1 $$"}), &ctx).await;
    assert!(out.content.starts_with("[killed by signal ") && out.content.ends_with("(SIGUSR1)]"), "{}", out.content);
    assert!(out.metadata["exit_code"].is_null());
}

#[tokio::test]
async fn commands_run_in_the_working_directory_with_empty_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    // `cat` sees the end of its input at once instead of waiting for it.
    let out = run_ok("shell", json!({"command": "pwd; cat; echo done"}), &ctx).await;
    assert_eq!(out.content, format!("{}\ndone\n[exit code: 0]", ctx.cwd.display()));
}

#[tokio::test]
async fn only_allowlisted_variables_reach_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("shell", json!({"command": "env"}), &ctx).await;
    // What the shell sets for itself, besides what is passed on.
    let shell_own = ["PWD", "OLDPWD", "SHLVL", "_"];
    let allowed = |name: &str| ENV_ALLOWLIST.contains(&name) || ["TERM", "NO_COLOR"].contains(&name);
    let names: Vec<&str> = out.content.lines().filter_map(|l| l.split_once('=').map(|(name, _)| name)).collect();
    for name in &names {
        assert!(allowed(name) || shell_own.contains(name), "{name} leaked into the command's environment");
    }
    assert!(out.content.contains("\nTERM=dumb\n") || out.content.starts_with("TERM=dumb\n"));
    assert!(out.content.contains("NO_COLOR=1\n"));
    assert!(names.contains(&"PATH"));
    // This test process has variables of its own (cargo sets several); none of them got through.
    let own: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| !allowed(name) && !shell_own.contains(&name.as_str()))
        .collect();
    assert!(!own.is_empty(), "the test needs a variable outside the allowlist");
    assert!(own.iter().all(|name| !names.contains(&name.as_str())));
}

#[tokio::test]
async fn output_streams_to_the_sink_while_the_command_runs() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    let (tx, mut rx) = mpsc::channel(4);
    ctx.output = Some(OutputSink::new(tx));
    let fifo = ctx.cwd.join("go");
    // The command blocks on the fifo until the test has seen its first line.
    let call = tokio::spawn(async move {
        run("shell", json!({"command": "mkfifo go && echo first && read x < go && echo second"}), &ctx).await
    });
    assert_eq!(rx.recv().await.as_deref(), Some("first\n"));
    std::fs::write(&fifo, "x\n").unwrap();
    assert_eq!(rx.recv().await.as_deref(), Some("second\n"));
    let out = call.await.unwrap();
    assert_eq!(out.content, "first\nsecond\n[exit code: 0]");
    assert_eq!(rx.recv().await, None, "the sink closes with the call");
}

#[tokio::test]
async fn a_closed_sink_does_not_stop_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    ctx.output = Some(OutputSink::new(tx));
    let out = run_ok("shell", json!({"command": "seq 1 1000"}), &ctx).await;
    assert!(out.content.ends_with("1000\n[exit code: 0]"));
}

#[tokio::test]
async fn long_output_keeps_its_head_and_tail() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_with(dir.path(), OutputLimits { max_bytes: 2000, ..OutputLimits::default() });
    let out = run_ok("shell", json!({"command": "seq 1 100000"}), &ctx).await;
    assert!(out.truncated);
    assert!(out.content.len() <= 2000, "{}", out.content.len());
    assert!(out.content.starts_with("1\n2\n3\n"), "{}", out.content);
    assert!(out.content.contains("bytes of output omitted"), "{}", out.content);
    assert!(out.content.ends_with("99999\n100000\n[exit code: 0]"), "{}", out.content);
    assert_eq!(out.metadata["output_bytes"], 588_895);
}

#[tokio::test]
async fn a_shell_that_cannot_start_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    ctx.cwd = ctx.cwd.join("missing");
    let msg = run_err("shell", json!({"command": "true"}), &ctx).await;
    assert!(msg.starts_with("could not start /bin/"), "{msg}");
}

#[tokio::test]
async fn cancelling_kills_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    let (tx, mut rx) = mpsc::channel(4);
    ctx.output = Some(OutputSink::new(tx));
    let cancel = ctx.cancel.clone();
    let call = tokio::spawn(async move { run("shell", json!({"command": "echo started; sleep 1000"}), &ctx).await });
    assert_eq!(rx.recv().await.as_deref(), Some("started\n"));
    cancel.cancel();
    let out = call.await.unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, "started\n[cancelled; the command and the processes it started were killed]");
    assert_eq!(out.metadata["cancelled"], true);
}

#[tokio::test(start_paused = true)]
async fn a_command_that_ignores_sigterm_is_killed_after_the_grace() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    let (tx, rx) = mpsc::channel(4);
    ctx.output = Some(OutputSink::new(tx));
    let cancel = ctx.cancel.clone();
    let call =
        tokio::spawn(
            async move { run("shell", json!({"command": "trap '' TERM; echo ready; sleep 1000"}), &ctx).await },
        );
    // While a blocking task runs the paused clock stands still, so nothing times out before
    // the command is ready.
    let (first, _rx) = first_chunk(rx).await;
    assert_eq!(first.as_deref(), Some("ready\n"));
    cancel.cancel();
    // SIGTERM is ignored; the clock then jumps over the grace period and SIGKILL ends it.
    let out = call.await.unwrap();
    assert!(out.is_error);
    assert!(out.content.ends_with("[cancelled; the command and the processes it started were killed]"));
}

/// The first chunk from `rx`, waited for on a blocking thread (see the tests that use it).
async fn first_chunk(mut rx: mpsc::Receiver<String>) -> (Option<String>, mpsc::Receiver<String>) {
    tokio::task::spawn_blocking(move || (rx.blocking_recv(), rx)).await.unwrap()
}

/// Whether `pid` is a live process: listed in /proc, and neither a zombie nor exiting.
/// (`kill(pid, 0)` cannot tell: it succeeds for a zombie its new parent has not reaped yet.)
/// A process that has closed its files, as one holding a pipe has once the pipe reports its
/// end, is at least exiting.
#[cfg(target_os = "linux")]
fn alive(pid: i32) -> bool {
    const PF_EXITING: u64 = 0x4;
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    // The fields after the command name, which is in parentheses and may contain anything.
    let fields: Vec<&str> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
    let (state, flags) = (fields[0], fields[6].parse::<u64>().unwrap());
    !matches!(state, "Z" | "X" | "x") && flags & PF_EXITING == 0
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_timeout_kills_the_whole_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    let (tx, rx) = mpsc::channel(4);
    ctx.output = Some(OutputSink::new(tx));
    let call = tokio::spawn(async move {
        run("shell", json!({"command": "sleep 1000 & echo $!; wait", "timeout_secs": 5}), &ctx).await
    });
    // The clock stands still until the grandchild has reported its pid...
    let (first, _rx) = first_chunk(rx).await;
    let grandchild: i32 = first.unwrap().trim().parse().unwrap();
    assert!(alive(grandchild));
    // ...then jumps to the deadline, and the kill runs on real time.
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    let out = call.await.unwrap();
    assert!(out.is_error);
    assert!(out.content.ends_with("[timed out after 5 s; the command and the processes it started were killed]"));
    assert_eq!(out.metadata["timed_out"], true);
    assert!(!alive(grandchild), "the grandchild survived the timeout");
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_shell_that_leaves_its_group_is_still_killed() {
    if !Path::new("/usr/bin/perl").exists() {
        eprintln!("skipped: the test needs /usr/bin/perl to call setpgid");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ctx_in(dir.path(), &[]);
    let (tx, rx) = mpsc::channel(4);
    ctx.output = Some(OutputSink::new(tx));
    // The shell becomes perl, which moves itself into this test's process group: signals to
    // the command's group no longer reach it.
    let command =
        r#"exec /usr/bin/perl -e '$| = 1; setpgrp(0, getpgrp(getppid())) or die $!; print "$$\n"; sleep 1000'"#;
    let call = tokio::spawn(async move { run("shell", json!({"command": command, "timeout_secs": 1}), &ctx).await });
    let (first, _rx) = first_chunk(rx).await;
    let first = first.unwrap();
    let pid: i32 = first.trim().parse().unwrap_or_else(|e| panic!("{first:?}: {e}"));
    assert!(alive(pid));
    // The clock runs through the timeout and the grace period; the kill by pid ends it.
    let out = call.await.unwrap();
    assert!(out.is_error);
    assert!(out.content.ends_with("[timed out after 1 s; the command and the processes it started were killed]"));
    assert!(!alive(pid), "the shell survived");
}

/// A host that runs commands locally but stops them "remotely", recording what it was asked.
#[derive(Debug, Default)]
struct FakeHost {
    log: Arc<Mutex<Vec<String>>>,
}

struct FakeStop {
    log: Arc<Mutex<Vec<String>>>,
    /// What `finish` reports: `leftovers`, `stuck`, or nothing left.
    after: String,
}

#[async_trait::async_trait]
impl crate::ShellHost for FakeHost {
    async fn prepare(&self, script: &str, cwd: &Path) -> Result<crate::Prepared, String> {
        if script == "refuse" {
            return Err("the sandbox has no room".to_owned());
        }
        let mut command = local_command(script, cwd);
        command.env("VIA_HOST", "yes");
        let after = script.split_once("# after: ").map(|(_, after)| after.to_owned()).unwrap_or_default();
        Ok(crate::Prepared { command, remote: Some(Box::new(FakeStop { log: Arc::clone(&self.log), after })) })
    }
}

#[async_trait::async_trait]
impl RemoteStop for FakeStop {
    fn look(&mut self) {
        self.log.lock().unwrap().push("look".to_owned());
    }

    fn signal(&mut self, kill: bool) {
        self.log.lock().unwrap().push(if kill { "kill" } else { "term" }.to_owned());
    }

    fn ran(&mut self) -> Option<String> {
        let looked = self.log.lock().unwrap().iter().any(|did| did == "look");
        looked.then(|| "sleep 1000 (1 s)".to_owned())
    }

    async fn finish(&mut self) -> Result<bool, String> {
        self.log.lock().unwrap().push("finish".to_owned());
        match self.after.as_str() {
            "leftovers" => Ok(true),
            "stuck" => Err("the sandbox's processes could not be confirmed stopped".to_owned()),
            _ => Ok(false),
        }
    }
}

fn hosted(dir: &Path) -> (ToolCtx, Arc<Mutex<Vec<String>>>) {
    let mut ctx = ctx_in(dir, &[]);
    let host = FakeHost::default();
    let log = Arc::clone(&host.log);
    ctx.shell_host = Some(Arc::new(host));
    (ctx, log)
}

#[tokio::test]
async fn a_host_runs_the_command_and_checks_what_it_left_even_after_a_clean_exit() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, log) = hosted(dir.path());
    let out = run_ok("shell", json!({"command": "echo $VIA_HOST; exit 4"}), &ctx).await;
    assert_eq!(out.content, "yes\n[exit code: 4]");
    assert_eq!(*log.lock().unwrap(), ["finish"], "no signal, but the remains are always checked");
    // The command's client exited by itself, yet the host found processes and killed them.
    let out = run_ok("shell", json!({"command": "true # after: leftovers"}), &ctx).await;
    assert_eq!(out.content, "[processes the command left running in the background were killed]\n[exit code: 0]");
}

#[tokio::test]
async fn a_call_whose_remains_cannot_be_confirmed_gone_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _log) = hosted(dir.path());
    let out = run("shell", json!({"command": "echo partial; true # after: stuck"}), &ctx).await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(
        out.content, "partial\n[the sandbox's processes could not be confirmed stopped]\n[exit code: 0]",
        "the output is kept, and the call fails"
    );
    assert_eq!(out.metadata["cleanup_failed"], true);
}

#[tokio::test]
async fn a_host_that_cannot_run_the_command_is_an_error_for_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, log) = hosted(dir.path());
    assert_eq!(run_err("shell", json!({"command": "refuse"}), &ctx).await, "the sandbox has no room");
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_timeout_stops_a_hosted_command_remotely_then_kills_it() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, log) = hosted(dir.path());
    let out = run("shell", json!({"command": "sleep 1000", "timeout_secs": 1}), &ctx).await;
    assert!(out.is_error);
    assert_eq!(
        out.content,
        "[still running when the time was over: sleep 1000 (1 s)]\n\
             [timed out after 1 s; the command and the processes it started were killed]"
    );
    // SIGTERM goes only to the remote side (the local client keeps the output flowing);
    // SIGKILL to both, and the remains are cleaned up before the call returns.
    assert_eq!(*log.lock().unwrap(), ["look", "term", "kill", "finish"]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn processes_left_running_in_the_background_are_killed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("shell", json!({"command": "sleep 1000 & echo $!"}), &ctx).await;
    let leftover: i32 = out.content.lines().next().unwrap().parse().unwrap();
    assert!(
        out.content.ends_with("[processes the command left running in the background were killed]\n[exit code: 0]")
    );
    assert!(!alive(leftover), "the background process survived");
}
