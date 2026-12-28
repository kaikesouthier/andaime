//! The `docker` CLI: how the worker makes, inspects and removes containers and images. Every
//! command gets its arguments as they are (no shell reads them), only the variables it needs, a
//! time limit, and a cap on the output kept. What every call asks goes to Docker's socket where it
//! can ([`crate::docker_api`]), without a process.

use crate::docker_api;
use crate::sandbox::SandboxError;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

/// For the commands that answer at once: `inspect`, `ps`, `version`, `pause`, `top`, `unpause`,
/// `tag`, and the signals sent into a container.
pub(crate) const QUICK: Duration = Duration::from_secs(15);
/// For `docker rm -f` and `docker rmi`.
const REMOVE: Duration = Duration::from_secs(60);
/// Bytes kept of each output stream of a Docker command.
pub(crate) const MAX_OUTPUT: usize = 256 * 1024;
/// Bytes of Docker's error output shown in an error.
const MAX_DETAIL: usize = 600;
/// The worker's variables the `docker` CLI gets; nothing else of its environment.
const DOCKER_ENV: [&str; 10] = [
    "PATH",
    "HOME",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "XDG_RUNTIME_DIR",
    "LANG",
    "LC_ALL",
];

/// The `docker` CLI.
#[derive(Clone, Debug)]
pub(crate) struct Docker {
    pub(crate) bin: PathBuf,
    /// Where Docker itself listens, for what [`docker_api`] can ask there.
    pub(crate) socket: Option<PathBuf>,
}

/// A finished Docker command.
#[derive(Debug)]
pub(crate) struct Ran {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Which part of a long output is kept.
#[derive(Clone, Copy)]
enum Keep {
    Start,
    End,
}

impl Ran {
    pub(crate) fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// The start of the error output, or the exit code when there is none.
    pub(crate) fn detail(&self) -> String {
        let err = self.stderr.trim();
        if err.is_empty() {
            return self.exit();
        }
        let mut cut = err.len().min(MAX_DETAIL);
        while !err.is_char_boundary(cut) {
            cut -= 1;
        }
        err.get(..cut).unwrap_or(err).to_owned()
    }

    /// The end of the error output, where a long command says what went wrong, or the exit code
    /// when there is none.
    pub(crate) fn last_words(&self) -> String {
        let err = self.stderr.trim();
        if err.is_empty() {
            return self.exit();
        }
        let mut from = err.len().saturating_sub(MAX_DETAIL);
        while !err.is_char_boundary(from) {
            from += 1;
        }
        err.get(from..).unwrap_or(err).to_owned()
    }

    fn exit(&self) -> String {
        match self.code {
            Some(code) => format!("exit code {code}"),
            None => "killed by a signal".to_owned(),
        }
    }
}

impl Docker {
    /// The command `bin`. Only the `docker` from `PATH` surely leads to the socket's Docker.
    pub(crate) fn new(bin: PathBuf) -> Self {
        let socket = if bin.as_os_str() == "docker" { docker_api::socket(|name| std::env::var_os(name)) } else { None };
        Self { bin, socket }
    }

    /// A `docker` command with only the variables it needs, no input, killed if dropped.
    pub(crate) fn command(&self) -> Command {
        let mut cmd = Command::new(andaime_tools::program(&self.bin));
        cmd.env_clear();
        for name in DOCKER_ENV {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.stdin(Stdio::null()).kill_on_drop(true);
        cmd
    }

    /// Runs `docker <args>` for at most [`QUICK`]; it must succeed.
    pub(crate) async fn run_ok(&self, what: &'static str, args: &[String]) -> Result<Ran, SandboxError> {
        let ran = self.run(what, args, QUICK).await?;
        if ran.ok() { Ok(ran) } else { Err(SandboxError::Docker { what, detail: ran.detail() }) }
    }

    /// Runs `docker <args>` for at most `timeout`, keeping the start of its output.
    pub(crate) async fn run(
        &self,
        what: &'static str,
        args: &[String],
        timeout: Duration,
    ) -> Result<Ran, SandboxError> {
        if let Some(socket) = &self.socket {
            let asked = tokio::time::timeout(timeout, docker_api::answer(socket, args)).await;
            if let Some(ran) = asked.map_err(|_| SandboxError::Timeout { what, timeout })? {
                return Ok(ran);
            }
        }
        self.run_keeping(what, args, timeout, Keep::Start).await
    }

    /// As [`Docker::run`], keeping the end of the output: for builds and installs, which say last
    /// why they failed.
    pub(crate) async fn run_long(
        &self,
        what: &'static str,
        args: &[String],
        timeout: Duration,
    ) -> Result<Ran, SandboxError> {
        self.run_keeping(what, args, timeout, Keep::End).await
    }

    async fn run_keeping(
        &self,
        what: &'static str,
        args: &[String],
        timeout: Duration,
        keep: Keep,
    ) -> Result<Ran, SandboxError> {
        let mut cmd = self.command();
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child =
            cmd.spawn().map_err(|source| SandboxError::Spawn { program: self.bin.display().to_string(), source })?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let work = async {
            let (out, err, status) = tokio::join!(read_capped(stdout, keep), read_capped(stderr, keep), child.wait());
            (out, err, status)
        };
        // On timeout the child is dropped with the future, which kills it.
        let (out, err, status) =
            tokio::time::timeout(timeout, work).await.map_err(|_| SandboxError::Timeout { what, timeout })?;
        let status =
            status.map_err(|source| SandboxError::Spawn { program: self.bin.display().to_string(), source })?;
        Ok(Ran {
            code: status.code(),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    }

    /// Removes the container, killing what runs in it, with its anonymous volumes. One that is
    /// not there is fine.
    pub(crate) async fn remove(&self, container: &str) -> Result<(), SandboxError> {
        let args = ["rm".to_owned(), "--force".to_owned(), "--volumes".to_owned(), container.to_owned()];
        let ran = self.run("rm", &args, REMOVE).await?;
        if ran.ok() || ran.stderr.contains("No such container") {
            tracing::info!(%container, "sandbox removed");
            Ok(())
        } else {
            Err(SandboxError::Docker { what: "rm", detail: ran.detail() })
        }
    }

    /// Removes the image `name` (or its name, when it has others). Never by force: Docker
    /// refuses while a container, even a stopped one, uses it.
    pub(crate) async fn remove_image(&self, name: &str) -> Result<(), SandboxError> {
        let ran = self.run("rmi", &["rmi".to_owned(), name.to_owned()], REMOVE).await?;
        if ran.ok() || ran.stderr.contains("No such image") {
            Ok(())
        } else {
            Err(SandboxError::Docker { what: "rmi", detail: ran.detail() })
        }
    }

    /// The names (or ids) of what `docker <args>` lists, one per line.
    pub(crate) async fn list(&self, what: &'static str, args: &[String]) -> Result<Vec<String>, SandboxError> {
        let ran = self.run_ok(what, args).await?;
        Ok(ran.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect())
    }
}

/// The first object of `docker inspect`'s JSON array.
pub(crate) fn parse_first(stdout: &str) -> Option<Value> {
    let mut v: Value = serde_json::from_str(stdout).ok()?;
    let first = v.as_array_mut()?.first_mut()?;
    Some(first.take())
}

/// Everything `reader` gives until its end; only [`MAX_OUTPUT`] bytes of it are kept, the rest is
/// read and dropped so the writer never blocks.
async fn read_capped<R: AsyncRead + Unpin>(reader: Option<R>, keep: Keep) -> Vec<u8> {
    let Some(mut reader) = reader else { return Vec::new() };
    let mut kept = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => match keep {
                Keep::Start => {
                    let room = MAX_OUTPUT.saturating_sub(kept.len()).min(n);
                    kept.extend_from_slice(buf.get(..room).unwrap_or_default());
                }
                Keep::End => {
                    kept.extend_from_slice(buf.get(..n).unwrap_or_default());
                    if kept.len() > 2 * MAX_OUTPUT {
                        kept.drain(..kept.len() - MAX_OUTPUT);
                    }
                }
            },
        }
    }
    let extra = kept.len().saturating_sub(MAX_OUTPUT);
    kept.drain(..extra);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn long_output_keeps_its_start_or_its_end() {
        let text: Vec<u8> = (0..700_000_u32).map(|i| b'a' + u8::try_from(i / 100_000).unwrap()).collect();
        let start = read_capped(Some(text.as_slice()), Keep::Start).await;
        assert_eq!((start.len(), start[0]), (MAX_OUTPUT, b'a'));
        let end = read_capped(Some(text.as_slice()), Keep::End).await;
        assert_eq!((end.len(), *end.last().unwrap()), (MAX_OUTPUT, b'g'));
        assert_eq!(read_capped(Some(&b"short"[..]), Keep::End).await, b"short");
    }

    #[test]
    fn an_error_shows_the_start_or_the_end_of_what_docker_said() {
        let ran = Ran { code: Some(1), stdout: String::new(), stderr: format!("first {} last", "é".repeat(2000)) };
        assert!(ran.detail().starts_with("first ") && ran.detail().len() <= MAX_DETAIL);
        assert!(ran.last_words().ends_with(" last") && ran.last_words().len() <= MAX_DETAIL);
        let silent = Ran { code: Some(3), stdout: String::new(), stderr: " \n".into() };
        assert_eq!((silent.detail(), silent.last_words()), ("exit code 3".to_owned(), "exit code 3".to_owned()));
    }
}
