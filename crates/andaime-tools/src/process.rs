//! Running a `shell` command (Unix): the command leads its own process group, both output pipes
//! are read as data arrives, streamed to the call's sink and kept in bounded memory, and the
//! whole group is killed on timeout, on cancellation, and when the command leaves processes
//! behind. Nothing the command started outlives the call.
//!
//! A command from a [`crate::ShellHost`] may run elsewhere (in a container) through a local
//! client process. Its [`RemoteStop`] then stops the remote processes, and the local group is
//! only the client.

use crate::capture::{HeadTail, Utf8Stream};
use crate::ctx::{OutputSink, ToolCtx};
use crate::error::ToolError;
use crate::host::RemoteStop;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;
use tokio::time::{Instant, sleep_until};

/// The variables passed on from the worker's environment; nothing else reaches the command.
pub(crate) const ENV_ALLOWLIST: [&str; 10] =
    ["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR", "SHELL"];
/// `PATH` for the command when the worker has none.
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// After SIGTERM, how long the group has to exit before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// After the shell exits, how long processes it left behind may hold the output pipes open.
const EXIT_GRACE: Duration = Duration::from_secs(1);
/// After SIGKILL, how long to wait for the pipes to close (a process that moved to another
/// group can hold them forever).
const DRAIN: Duration = Duration::from_secs(2);
/// Bytes read from a pipe at a time.
const READ_CHUNK: usize = 8192;

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Exited,
    TimedOut,
    Cancelled,
}

/// A finished command.
#[derive(Debug)]
pub(crate) struct Finished {
    /// The output (stdout and stderr as they arrived), and whether its middle was dropped.
    pub(crate) output: (String, bool),
    pub(crate) status: ExitStatus,
    pub(crate) end: End,
    /// Processes the command left behind were killed.
    pub(crate) leftovers_killed: bool,
    /// What still ran when its time was over.
    pub(crate) still_ran: Option<String>,
    /// What the command left where it ran (a container) could not be confirmed gone.
    pub(crate) cleanup_failed: Option<String>,
    pub(crate) duration: Duration,
    /// Bytes the command wrote in all.
    pub(crate) output_bytes: u64,
}

/// Where a run is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Running,
    /// The shell exited; until the instant, wait for processes it left to close the pipes.
    Lingering(Instant),
    /// SIGTERM sent; SIGKILL at the instant.
    Terminating(Instant),
    /// SIGKILL sent; read what is left until the instant.
    Draining(Instant),
}

impl Phase {
    fn alarm(self) -> Option<Instant> {
        match self {
            Self::Running => None,
            Self::Lingering(at) | Self::Terminating(at) | Self::Draining(at) => Some(at),
        }
    }
}

/// The command's process group, whose id is the shell's pid. Dropping it kills the group, so a
/// call whose future is dropped part way leaves nothing running (and `kill_on_drop` kills the
/// shell).
struct Group {
    pgid: Pid,
    armed: bool,
}

impl Group {
    /// Sends `signal` to every process in the group and, unless it has been reaped (when its pid
    /// may name another process), to the shell by its pid: the shell can move itself to another
    /// group of the session, and it must not escape the kill.
    fn signal(&self, signal: Signal, shell_reaped: bool) {
        let report = |target: &str, result: nix::Result<()>| match result {
            // ESRCH: nothing left to signal.
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(e) => tracing::warn!(target, pid = %self.pgid, signal = signal.as_str(), error = %e, "cannot signal"),
        };
        report("group", killpg(self.pgid, signal));
        if !shell_reaped {
            report("shell", kill(self.pgid, signal));
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.armed {
            self.signal(Signal::SIGKILL, true);
        }
    }
}

/// The command that runs `command` on this machine with `/bin/bash -c` (or `/bin/sh -c`) in
/// `cwd`, with only the allowlisted environment.
pub(crate) fn local_command(command: &str, cwd: &Path) -> Command {
    let shell = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
    let mut cmd = Command::new(shell);
    cmd.arg("-c").arg(command).current_dir(cwd).env_clear();
    for name in ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    if std::env::var_os("PATH").is_none() {
        cmd.env("PATH", DEFAULT_PATH);
    }
    cmd.env("TERM", "dumb").env("NO_COLOR", "1");
    cmd
}

/// Stops a running command: its local process group, and its remote processes if it has any.
struct Stopper {
    group: Group,
    remote: Option<Box<dyn RemoteStop>>,
}

impl Stopper {
    fn terminate(&mut self, shell_reaped: bool) {
        match &mut self.remote {
            // The local process is only a client: stopping it would cut the output short while
            // the command keeps running remotely.
            Some(remote) => remote.signal(false),
            None => self.group.signal(Signal::SIGTERM, shell_reaped),
        }
    }

    fn kill(&mut self, shell_reaped: bool) {
        if let Some(remote) = &mut self.remote {
            remote.signal(true);
        }
        self.group.signal(Signal::SIGKILL, shell_reaped);
    }
}

/// Runs `cmd` (from [`local_command`] or a [`crate::ShellHost`]), at most for `timeout`.
/// `remote` stops what it runs elsewhere.
pub(crate) async fn run(
    mut cmd: Command,
    remote: Option<Box<dyn RemoteStop>>,
    timeout: Duration,
    mut capture: HeadTail,
    ctx: &ToolCtx,
) -> Result<Finished, ToolError> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|source| ToolError::Spawn { program: program.clone(), source })?;
    let pgid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .map(Pid::from_raw)
        .ok_or_else(|| ToolError::Internal("the shell has no process id".to_owned()))?;
    let mut stop = Stopper { group: Group { pgid, armed: true }, remote };
    tracing::debug!(pid = %pgid, %program, remote = stop.remote.is_some(), "shell started");

    let mut stdout = Pipe::new(child.stdout.take());
    let mut stderr = Pipe::new(child.stderr.take());
    let mut sink = ctx.output.as_ref();
    // A chunk read but not yet sent: reading pauses until the sink takes it.
    let mut pending: Option<String> = None;
    let mut output_bytes = 0u64;
    // `Some` once the shell has been reaped: `child.wait()` is polled only in the select below,
    // which returns as soon as it is ready, so an unreaped shell always has `None` here.
    let mut status: Option<ExitStatus> = None;
    let mut end = End::Exited;
    let mut leftovers_killed = false;
    let deadline = started + timeout;
    let mut phase = Phase::Running;

    loop {
        if status.is_some() && !stdout.is_open() && !stderr.is_open() && pending.is_none() {
            break;
        }
        let reading = pending.is_none();
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled(), if matches!(phase, Phase::Running | Phase::Lingering(_)) => {
                if phase == Phase::Running {
                    end = End::Cancelled;
                    stop.terminate(status.is_some());
                    phase = Phase::Terminating(Instant::now() + KILL_GRACE);
                } else {
                    stop.kill(status.is_some());
                    leftovers_killed = true;
                    phase = Phase::Draining(Instant::now() + DRAIN);
                }
            }
            () = sleep_until(deadline), if phase == Phase::Running => {
                end = End::TimedOut;
                if let Some(remote) = &mut stop.remote {
                    remote.look();
                }
                stop.terminate(status.is_some());
                phase = Phase::Terminating(Instant::now() + KILL_GRACE);
            }
            () = sleep_until_alarm(phase.alarm()) => match phase {
                Phase::Running => {}
                Phase::Lingering(_) => {
                    stop.kill(status.is_some());
                    leftovers_killed = true;
                    phase = Phase::Draining(Instant::now() + DRAIN);
                }
                Phase::Terminating(_) => {
                    stop.kill(status.is_some());
                    phase = Phase::Draining(Instant::now() + DRAIN);
                }
                Phase::Draining(_) => break,
            },
            permit = reserve(sink), if pending.is_some() => {
                if let Some(permit) = permit {
                    if let Some(chunk) = pending.take() {
                        permit.send(chunk);
                    }
                } else {
                    // Nobody watches any more; keep running without the sink.
                    sink = None;
                    pending = None;
                }
            }
            read = stdout.read(), if reading => {
                output_bytes += read.map_or(0, |n| n as u64);
                accept(stdout.decode(read), &mut capture, sink, &mut pending);
            }
            read = stderr.read(), if reading => {
                output_bytes += read.map_or(0, |n| n as u64);
                accept(stderr.decode(read), &mut capture, sink, &mut pending);
            }
            waited = child.wait(), if status.is_none() => {
                status = Some(waited.map_err(|e| ToolError::Internal(format!("waiting for the shell failed: {e}")))?);
                if phase == Phase::Running {
                    phase = Phase::Lingering(Instant::now() + EXIT_GRACE);
                }
            }
        }
    }

    // Whatever is left in the group (members that ignored SIGTERM, or that let go of the pipes
    // and kept running) is killed: nothing outlives the call.
    stop.group.signal(Signal::SIGKILL, status.is_some());
    let status = match status {
        Some(status) => status,
        // The shell was sent SIGKILL by its pid, so this returns.
        None => child.wait().await.map_err(|e| ToolError::Internal(format!("waiting for the shell failed: {e}")))?,
    };
    stop.group.armed = false;
    let (mut cleanup_failed, mut still_ran) = (None, None);
    if let Some(remote) = stop.remote.as_mut() {
        // Whatever the local client saw (a command can make its client exit at once), every
        // process left where the command ran is killed, and checked gone, before the call
        // returns.
        match remote.finish().await {
            Ok(killed) => leftovers_killed |= killed && end == End::Exited,
            Err(problem) => cleanup_failed = Some(problem),
        }
        still_ran = remote.ran();
    }
    // A character cut off when the drain gave up.
    capture.push(&stdout.decode(None));
    capture.push(&stderr.decode(None));
    let duration = started.elapsed();
    tracing::debug!(pid = %pgid, ?end, code = status.code(), elapsed_ms = duration.as_millis(), "shell finished");
    Ok(Finished {
        output: capture.finish(),
        status,
        end,
        leftovers_killed,
        still_ran,
        cleanup_failed,
        duration,
        output_bytes,
    })
}

/// Keeps `text` and queues it for the sink.
fn accept(text: String, capture: &mut HeadTail, sink: Option<&OutputSink>, pending: &mut Option<String>) {
    if text.is_empty() {
        return;
    }
    capture.push(&text);
    if sink.is_some() {
        *pending = Some(text);
    }
}

/// One of the command's output pipes, with its decoder.
struct Pipe<R> {
    /// `None` once the pipe reported its end.
    reader: Option<R>,
    text: Utf8Stream,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Pipe<R> {
    fn new(reader: Option<R>) -> Self {
        Self { reader, text: Utf8Stream::default(), buf: vec![0; READ_CHUNK] }
    }

    fn is_open(&self) -> bool {
        self.reader.is_some()
    }

    /// Waits for output: `Some(n)` bytes read, or `None` at the end (or on a read error). A
    /// closed pipe never becomes ready. Cancel-safe: nothing is lost if another event wins.
    async fn read(&mut self) -> Option<usize> {
        let Some(reader) = self.reader.as_mut() else {
            return std::future::pending().await;
        };
        match reader.read(&mut self.buf).await {
            Ok(0) => None,
            Ok(n) => Some(n),
            Err(e) => {
                tracing::debug!(error = %e, "reading command output failed");
                None
            }
        }
    }

    /// The text of what [`Pipe::read`] returned; at the end, closes the pipe and flushes the
    /// decoder.
    fn decode(&mut self, read: Option<usize>) -> String {
        if let Some(n) = read {
            self.text.push(self.buf.get(..n).unwrap_or_default())
        } else {
            self.reader = None;
            self.text.finish()
        }
    }
}

/// Room in the sink for one chunk (`None` once nobody listens). Without a sink, never ready.
async fn reserve(sink: Option<&OutputSink>) -> Option<tokio::sync::mpsc::Permit<'_, String>> {
    match sink {
        Some(sink) => sink.reserve().await,
        None => std::future::pending().await,
    }
}

/// Sleeps until `alarm`; without one, never wakes.
async fn sleep_until_alarm(alarm: Option<Instant>) {
    match alarm {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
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
        assert!(
            out.content.starts_with("[killed by signal ") && out.content.ends_with("(SIGUSR1)]"),
            "{}",
            out.content
        );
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
        let call =
            tokio::spawn(async move { run("shell", json!({"command": "echo started; sleep 1000"}), &ctx).await });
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
        let call = tokio::spawn(async move {
            run("shell", json!({"command": "trap '' TERM; echo ready; sleep 1000"}), &ctx).await
        });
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
        let call =
            tokio::spawn(async move { run("shell", json!({"command": command, "timeout_secs": 1}), &ctx).await });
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
}
