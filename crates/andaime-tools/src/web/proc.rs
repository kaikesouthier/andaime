//! Running a web tool's program (curl, the browser's helper): through the call's
//! [`crate::ShellHost`] (the agent's container) or on this machine, with its output read in
//! bounded memory, and nothing it started left running afterwards.

use super::browser::Reach;
use crate::ctx::ToolCtx;
use crate::host::{Prepared, RemoteStop};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

/// The variables a program run on this machine keeps; nothing else of the worker's reaches it.
#[cfg(unix)]
const ENV: &[&str] = &["PATH", "HOME", "LANG", "TZ", "TMPDIR"];
/// Windows needs its system folders to open a socket.
#[cfg(not(unix))]
const ENV: &[&str] = &["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "USERPROFILE", "LANG"];
/// The most of a program's standard error kept.
const MAX_STDERR: usize = 64 * 1024;
/// After its input closes, how long the program has to exit before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// The process that runs `argv` for a call that needs `reach`: in the agent's sandbox when it has
/// one.
pub(crate) async fn prepare(argv: &[String], reach: Reach, ctx: &ToolCtx) -> Result<Prepared, String> {
    let proxy = ctx.web_proxy.as_deref().filter(|_| reach == Reach::Web);
    if let Some(host) = &ctx.shell_host {
        return match reach {
            Reach::Web => host.prepare_web(argv, proxy).await,
            Reach::Own => host.prepare_viewer(argv).await,
        };
    }
    let (program, args) = argv.split_first().ok_or_else(|| "nothing to run".to_owned())?;
    let mut command = Command::new(crate::program(program));
    command.args(args).current_dir(std::env::temp_dir()).env_clear();
    for name in ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(proxy) = proxy {
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            command.env(name, proxy);
        }
    }
    #[cfg(unix)]
    command.process_group(0);
    Ok(Prepared { command, remote: None })
}

/// A running program.
pub(crate) struct Proc {
    child: Child,
    remote: Option<Box<dyn RemoteStop>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    /// The local process group to kill at the end (Unix, on this machine).
    #[cfg(unix)]
    group: Option<nix::unistd::Pid>,
    ended: bool,
}

/// How a program ended.
#[derive(Debug)]
pub(crate) struct Ended {
    pub(crate) status: Option<ExitStatus>,
    pub(crate) stderr: String,
    /// What was left where it ran could not be confirmed gone.
    pub(crate) cleanup: Option<String>,
}

impl Ended {
    pub(crate) fn code(&self) -> Option<i32> {
        self.status.and_then(|s| s.code())
    }
}

impl Proc {
    /// Starts `prepared` with its standard output piped, its standard input piped if `input`
    /// (else empty), and its standard error kept in the background.
    pub(crate) fn spawn(prepared: Prepared, input: bool) -> Result<(Self, Option<ChildStdin>, ChildStdout), String> {
        let Prepared { mut command, remote } = prepared;
        command
            .stdin(if input { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let program = command.as_std().get_program().to_string_lossy().into_owned();
        let mut child = command.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{program} is not installed here"),
            _ => format!("could not start {program}: {e}"),
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| "the program has no output pipe".to_owned())?;
        let stderr = child.stderr.take().map(|e| tokio::spawn(read_capped(e, MAX_STDERR)));
        #[cfg(unix)]
        let group = if remote.is_none() {
            child.id().and_then(|id| i32::try_from(id).ok()).map(nix::unistd::Pid::from_raw)
        } else {
            None
        };
        let proc = Self {
            child,
            remote,
            stderr,
            #[cfg(unix)]
            group,
            ended: false,
        };
        Ok((proc, stdin, stdout))
    }

    /// Waits for the program to exit (killing it after a grace), then kills whatever it left:
    /// its local process group, or everything the web user runs in the container.
    pub(crate) async fn end(mut self) -> Ended {
        let status = if let Ok(status) = tokio::time::timeout(EXIT_GRACE, self.child.wait()).await {
            status.ok()
        } else {
            // Not reaped yet, so its group id still names its group.
            self.kill_group();
            let _ = self.child.start_kill();
            tokio::time::timeout(EXIT_GRACE, self.child.wait()).await.ok().and_then(Result::ok)
        };
        // Even after a normal exit, children it started in its group may outlive it (a web
        // program's shell helper, a detached child): the group is killed once the leader is reaped.
        self.kill_group();
        let stderr = match self.stderr.take() {
            Some(task) => tokio::time::timeout(EXIT_GRACE, task).await.ok().and_then(Result::ok).unwrap_or_default(),
            None => Vec::new(),
        };
        let mut cleanup = None;
        if let Some(remote) = self.remote.as_mut() {
            remote.signal(true);
            if let Err(e) = remote.finish().await {
                cleanup = Some(e);
            }
        }
        self.ended = true;
        Ended { status, stderr: String::from_utf8_lossy(&stderr).into_owned(), cleanup }
    }

    /// Kills it at once, and what it started.
    pub(crate) fn kill(&mut self) {
        self.kill_group();
        let _ = self.child.start_kill();
    }

    #[cfg_attr(not(unix), expect(clippy::unused_self, reason = "only Unix has process groups to kill"))]
    fn kill_group(&self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if !self.ended {
            // A call dropped part way: the child was never reaped, so its group is still its
            // own. (`kill_on_drop` kills the child; a remote stop kills on drop by itself.)
            self.kill_group();
        }
    }
}

/// Everything `reader` gives until its end, keeping the first `max` bytes and dropping the rest,
/// so the writer never blocks.
pub(crate) async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, max: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return kept,
            Ok(n) => {
                let room = max.saturating_sub(kept.len()).min(n);
                kept.extend_from_slice(buf.get(..room).unwrap_or_default());
            }
        }
    }
}

/// Reads `reader` until its end or past `max` bytes. Returns what was read and whether it went
/// past `max` (then reading stopped, and the rest was not read).
pub(crate) async fn read_up_to<R: AsyncRead + Unpin>(mut reader: R, max: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return (kept, false),
            Ok(n) => {
                kept.extend_from_slice(buf.get(..n).unwrap_or_default());
                if kept.len() > max {
                    kept.truncate(max);
                    return (kept, true);
                }
            }
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_background_child_is_killed_after_a_normal_exit() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30 & echo $!; exit 0"]).stdout(Stdio::piped()).process_group(0);
        let prepared = Prepared { command, remote: None };
        let (p, _stdin, mut stdout) = Proc::spawn(prepared, false).unwrap();
        let mut text = String::new();
        let mut buf = [0u8; 64];
        while !text.contains('\n') {
            let n = stdout.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            text.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        let pid: i32 = text.trim().parse().unwrap();
        let ended = p.end().await;
        assert!(ended.status.is_some_and(|s| s.success()));
        let mut gone = false;
        for _ in 0..100 {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "the background child {pid} survived its parent's normal exit");
    }
}
