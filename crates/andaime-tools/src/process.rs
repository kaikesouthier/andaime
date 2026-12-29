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
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc::Permit;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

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

/// A running command: what it wrote so far, and how far its end is.
struct Run<'a> {
    // Dropped in this order: the pipes, then the group with a SIGKILL.
    stderr: Pipe<ChildStderr>,
    stdout: Pipe<ChildStdout>,
    stop: Stopper,
    capture: HeadTail,
    /// `None` once nobody watches.
    sink: Option<&'a OutputSink>,
    /// A chunk read but not yet sent: reading pauses until the sink takes it.
    pending: Option<String>,
    output_bytes: u64,
    /// `Some` once the shell has been reaped: `child.wait()` is polled only in the select of
    /// [`Run::watch`], which returns as soon as it is ready, so an unreaped shell always has
    /// `None` here.
    status: Option<ExitStatus>,
    end: End,
    leftovers_killed: bool,
    phase: Phase,
}

/// Runs `cmd` (from [`local_command`] or a [`crate::ShellHost`]), at most for `timeout`.
/// `remote` stops what it runs elsewhere.
pub(crate) async fn run(
    mut cmd: Command,
    remote: Option<Box<dyn RemoteStop>>,
    timeout: Duration,
    capture: HeadTail,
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
    let stop = Stopper { group: Group { pgid, armed: true }, remote };
    tracing::debug!(pid = %pgid, %program, remote = stop.remote.is_some(), "shell started");

    let mut run = Run::new(&mut child, stop, capture, ctx.output.as_ref());
    run.watch(&mut child, started + timeout, &ctx.cancel).await?;
    let status = run.reap(&mut child).await?;
    let (cleanup_failed, still_ran) = run.clean_up_remote().await;
    // A character cut off when the drain gave up.
    run.capture.push(&run.stdout.decode(None));
    run.capture.push(&run.stderr.decode(None));
    let (duration, end) = (started.elapsed(), run.end);
    tracing::debug!(pid = %pgid, ?end, code = status.code(), elapsed_ms = duration.as_millis(), "shell finished");
    Ok(Finished {
        output: run.capture.finish(),
        status,
        end,
        leftovers_killed: run.leftovers_killed,
        still_ran,
        cleanup_failed,
        duration,
        output_bytes: run.output_bytes,
    })
}

impl<'a> Run<'a> {
    fn new(child: &mut Child, stop: Stopper, capture: HeadTail, sink: Option<&'a OutputSink>) -> Self {
        Self {
            stdout: Pipe::new(child.stdout.take()),
            stderr: Pipe::new(child.stderr.take()),
            stop,
            capture,
            sink,
            pending: None,
            output_bytes: 0,
            status: None,
            end: End::Exited,
            leftovers_killed: false,
            phase: Phase::Running,
        }
    }

    /// Reads what the command writes until it has ended and its pipes are closed, or until they
    /// are given up. It is stopped at `deadline`, and when the call is cancelled.
    async fn watch(
        &mut self,
        child: &mut Child,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        while !self.is_over() {
            let reading = self.pending.is_none();
            tokio::select! {
                biased;
                () = cancel.cancelled(), if matches!(self.phase, Phase::Running | Phase::Lingering(_)) => {
                    self.cancelled();
                }
                () = sleep_until(deadline), if self.phase == Phase::Running => self.out_of_time(),
                () = sleep_until_alarm(self.phase.alarm()) => match self.phase {
                    Phase::Running => {}
                    Phase::Lingering(_) => self.kill_leftovers(),
                    Phase::Terminating(_) => self.kill(),
                    Phase::Draining(_) => break,
                },
                permit = reserve(self.sink), if self.pending.is_some() => self.hand_on(permit),
                read = self.stdout.read(), if reading => {
                    let text = self.stdout.decode(read);
                    self.accept(read, text);
                }
                read = self.stderr.read(), if reading => {
                    let text = self.stderr.decode(read);
                    self.accept(read, text);
                }
                waited = child.wait(), if self.status.is_none() => self.exited(waited)?,
            }
        }
        Ok(())
    }

    /// Whether the shell is reaped, both pipes are closed, and the sink has everything.
    fn is_over(&self) -> bool {
        self.status.is_some() && !self.stdout.is_open() && !self.stderr.is_open() && self.pending.is_none()
    }

    fn cancelled(&mut self) {
        if self.phase == Phase::Running {
            self.end = End::Cancelled;
            self.terminate();
        } else {
            self.kill_leftovers();
        }
    }

    fn out_of_time(&mut self) {
        self.end = End::TimedOut;
        if let Some(remote) = &mut self.stop.remote {
            remote.look();
        }
        self.terminate();
    }

    fn terminate(&mut self) {
        self.stop.terminate(self.status.is_some());
        self.phase = Phase::Terminating(Instant::now() + KILL_GRACE);
    }

    fn kill(&mut self) {
        self.stop.kill(self.status.is_some());
        self.phase = Phase::Draining(Instant::now() + DRAIN);
    }

    fn kill_leftovers(&mut self) {
        self.leftovers_killed = true;
        self.kill();
    }

    /// Sends the waiting chunk with the sink's `permit`.
    fn hand_on(&mut self, permit: Option<Permit<'_, String>>) {
        if let Some(permit) = permit {
            if let Some(chunk) = self.pending.take() {
                permit.send(chunk);
            }
        } else {
            // Nobody watches any more; keep running without the sink.
            self.sink = None;
            self.pending = None;
        }
    }

    /// Keeps the `text` of what was `read` and queues it for the sink.
    fn accept(&mut self, read: Option<usize>, text: String) {
        self.output_bytes += read.map_or(0, |n| n as u64);
        if text.is_empty() {
            return;
        }
        self.capture.push(&text);
        if self.sink.is_some() {
            self.pending = Some(text);
        }
    }

    fn exited(&mut self, waited: std::io::Result<ExitStatus>) -> Result<(), ToolError> {
        self.status = Some(waited.map_err(|e| wait_failed(&e))?);
        if self.phase == Phase::Running {
            self.phase = Phase::Lingering(Instant::now() + EXIT_GRACE);
        }
        Ok(())
    }

    /// Whatever is left in the group (members that ignored SIGTERM, or that let go of the pipes
    /// and kept running) is killed: nothing outlives the call.
    async fn reap(&mut self, child: &mut Child) -> Result<ExitStatus, ToolError> {
        self.stop.group.signal(Signal::SIGKILL, self.status.is_some());
        let status = match self.status {
            Some(status) => status,
            // The shell was sent SIGKILL by its pid, so this returns.
            None => child.wait().await.map_err(|e| wait_failed(&e))?,
        };
        self.stop.group.armed = false;
        Ok(status)
    }

    /// Whatever the local client saw (a command can make its client exit at once), every
    /// process left where the command ran is killed, and checked gone, before the call
    /// returns. Gives what could not be confirmed gone, and what still ran when the time was over.
    async fn clean_up_remote(&mut self) -> (Option<String>, Option<String>) {
        let Some(remote) = self.stop.remote.as_mut() else { return (None, None) };
        let mut cleanup_failed = None;
        match remote.finish().await {
            Ok(killed) => self.leftovers_killed |= killed && self.end == End::Exited,
            Err(problem) => cleanup_failed = Some(problem),
        }
        (cleanup_failed, remote.ran())
    }
}

fn wait_failed(e: &std::io::Error) -> ToolError {
    ToolError::Internal(format!("waiting for the shell failed: {e}"))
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
async fn reserve(sink: Option<&OutputSink>) -> Option<Permit<'_, String>> {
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
#[path = "process_tests.rs"]
mod tests;
