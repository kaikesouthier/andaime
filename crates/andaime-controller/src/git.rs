//! The projects' git repositories, hosted by the controller.
//!
//! Each project has a bare repository at `<data_dir>/repos/<project>.git`. Workers clone and
//! push it over the worker port (mutual TLS) at `/v1/git/<project>.git`, through
//! `git http-backend`. A pre-receive hook lets them push only `task/*` and `gate/*` branches,
//! and the repository refuses deletes and rewrites, so a branch only grows. `main` moves only
//! when the controller merges a task: a compare-and-swap with `git update-ref`, so two merges
//! can never lose one another.

mod blobs;
mod branches;
mod changes;
mod commits;
mod files;
mod lines;
mod owners;
mod serve;
mod undone;

pub use self::blobs::{Changed, Held, Listed};
pub use self::changes::Landed;
pub use self::lines::Lines;
pub use self::serve::GitRequest;
pub use self::undone::Undone;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

/// The branch the controller keeps; workers never push it.
pub const MAIN: &str = "main";
/// The folder in the data dir that holds the repositories.
pub const REPOS_DIR: &str = "repos";
/// A local git command gets this long.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
/// Clones, fetches and pushes served at once; more wait.
const MAX_BACKENDS: usize = 16;
/// What is kept of a failing git command's error output.
const MAX_STDERR: usize = 8 * 1024;

/// Refuses every push except to `task/*` and `gate/*` branches, and every delete. Runs under
/// any POSIX sh (Git for Windows ships one).
const PRE_RECEIVE: &str = r#"#!/bin/sh
# Installed by Andaime. Workers push only task/* and gate/* branches; only the controller
# moves main. Rewrites and deletes are refused by the repository's configuration as well.
while read -r old new ref; do
    case "$ref" in
        refs/heads/task/*|refs/heads/gate/*) ;;
        *) echo "andaime: pushing $ref is not allowed: push a task/<id> or gate/<id> branch" >&2; exit 1 ;;
    esac
    case "$new" in
        *[!0]*) ;;
        *) echo "andaime: deleting $ref is not allowed" >&2; exit 1 ;;
    esac
done
exit 0
"#;

/// Why a repository operation failed.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("`{0}` cannot name a repository: use letters, digits, `.`, `_` and `-`")]
    BadName(String),
    #[error("`{0}` is not a branch name Andaime uses")]
    BadBranch(String),
    #[error("the repository of `{0}` does not exist: run `andaime repo init`")]
    NoRepo(String),
    #[error("the repository of `{0}` already has a main branch")]
    HasMain(String),
    #[error("git {args}: {message}")]
    Git { args: String, message: String },
    #[error("git {0} took longer than {1} s")]
    Timeout(String, u64),
    #[error("git could not be run (is it installed?): {0}")]
    Spawn(std::io::Error),
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
}

/// A project name usable as a repository name: what [`Repos`] accepts.
#[must_use]
pub fn valid_project(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A branch Andaime makes: `task/<id>` or `gate/<id>`, with a plain id.
#[must_use]
pub fn valid_branch(branch: &str) -> bool {
    let id = branch.strip_prefix("task/").or_else(|| branch.strip_prefix("gate/"));
    id.is_some_and(|id| {
        (1..=96).contains(&id.len())
            && !id.starts_with(['.', '-'])
            && !id.contains("..")
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

/// A full commit id as git prints it: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
#[must_use]
pub fn full_sha(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `file` is `own` or lies in the folder `own`, written with or without a `/` at its end.
pub(crate) fn lies_in(file: &str, own: &str) -> bool {
    file.strip_prefix(own.trim_end_matches('/')).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The repositories, and the `git` that serves them.
#[derive(Debug)]
pub struct Repos {
    root: PathBuf,
    /// HOME for git: an empty folder, so no user's global configuration applies.
    home: PathBuf,
    backends: Arc<Semaphore>,
}

impl Repos {
    /// The repositories under `<data_dir>/repos`. Creates the folder.
    ///
    /// # Errors
    /// The folder cannot be created.
    pub fn new(data_dir: &Path) -> Result<Self, GitError> {
        let root = data_dir.join(REPOS_DIR);
        let home = root.join(".home");
        std::fs::create_dir_all(&home).map_err(|source| GitError::Io { path: home.clone(), source })?;
        // git http-backend wants an absolute project root; `absolute`, unlike `canonicalize`,
        // gives a path git understands on Windows too (no `\\?\` prefix).
        let root = std::path::absolute(&root).map_err(|source| GitError::Io { path: root.clone(), source })?;
        let home = root.join(".home");
        Ok(Self { root, home, backends: Arc::new(Semaphore::new(MAX_BACKENDS)) })
    }

    /// The bare repository's path for `project`.
    ///
    /// # Errors
    /// The name is not a valid repository name.
    pub fn path(&self, project: &str) -> Result<PathBuf, GitError> {
        if !valid_project(project) {
            return Err(GitError::BadName(project.to_owned()));
        }
        Ok(self.root.join(format!("{project}.git")))
    }

    /// Moves the project's repository to `to`, so that nothing finds it and its name is free. There may
    /// be none.
    ///
    /// # Errors
    /// The name is not valid, or the folder cannot be moved.
    pub fn take_away(&self, project: &str, to: &Path) -> Result<(), GitError> {
        let path = self.path(project)?;
        match std::fs::rename(&path, to) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.exists() => Ok(()),
            moved => moved.map_err(|source| GitError::Io { path, source }),
        }
    }

    fn existing(&self, project: &str) -> Result<PathBuf, GitError> {
        let path = self.path(project)?;
        if path.join("HEAD").is_file() { Ok(path) } else { Err(GitError::NoRepo(project.to_owned())) }
    }

    /// Creates the project's bare repository, or brings an existing one's settings and hook up
    /// to date. Idempotent.
    ///
    /// # Errors
    /// The name is not valid, or git failed.
    pub async fn init(&self, project: &str) -> Result<PathBuf, GitError> {
        let path = self.path(project)?;
        if !path.join("HEAD").is_file() {
            let p = path.to_string_lossy().into_owned();
            self.git(None, &["init", "--quiet", "--bare", "--initial-branch", MAIN, &p]).await?;
        }
        for (key, value) in [
            ("http.receivepack", "true"),
            ("http.uploadpack", "true"),
            ("receive.denyDeletes", "true"),
            ("receive.denyNonFastForwards", "true"),
            ("receive.fsckObjects", "true"),
            ("core.logAllRefUpdates", "true"),
            ("uploadpack.allowAnySHA1InWant", "false"),
            // As durable as the store (`synchronous = FULL`): main and the objects it names are
            // on disk before the store says a task merged. Git's default leaves refs and loose
            // objects (small pushes arrive as loose objects) to the page cache.
            ("core.fsync", "all"),
            ("core.fsyncMethod", "fsync"),
            // What git may hold in memory to pack a fetch: many workers fetch at the same moment
            // (after a restart, all of them), and with git's defaults each fetch alone can take
            // gigabytes when the history holds large files. Those are sent as they are.
            ("pack.threads", "1"),
            ("pack.windowMemory", "48m"),
            ("pack.deltaCacheSize", "32m"),
            ("core.bigFileThreshold", "4m"),
            ("core.packedGitLimit", "256m"),
            ("core.packedGitWindowSize", "16m"),
        ] {
            self.git(Some(&path), &["config", key, value]).await?;
        }
        let hook = path.join("hooks").join("pre-receive");
        write_hook(&hook, PRE_RECEIVE)?;
        Ok(path)
    }

    /// Puts the current commit of the git checkout at `from` on the project's empty `main`.
    /// Returns the commit.
    ///
    /// # Errors
    /// There is no repository, `main` exists already, `from` has no commit, or git failed.
    pub async fn import(&self, project: &str, from: &Path) -> Result<String, GitError> {
        let path = self.existing(project)?;
        if self.rev(project, MAIN).await?.is_some() {
            return Err(GitError::HasMain(project.to_owned()));
        }
        let from = from.to_string_lossy().into_owned();
        // The checkout may belong to another user (the owner's, not the controller's): trust it
        // for this one read, or git refuses it as "dubious ownership".
        let trust = format!("safe.directory={from}");
        self.git(Some(&path), &["-c", &trust, "fetch", "--quiet", "--no-tags", &from, "HEAD"]).await?;
        let commit = self.git(Some(&path), &["rev-parse", "--verify", "FETCH_HEAD^{commit}"]).await?;
        let commit = commit.trim().to_owned();
        let zero = "0".repeat(commit.len());
        let main = format!("refs/heads/{MAIN}");
        self.git(Some(&path), &["update-ref", "-m", "andaime: import", &main, &commit, &zero]).await?;
        Ok(commit)
    }

    fn command(&self, dir: Option<&Path>) -> Command {
        let mut cmd = Command::new(andaime_tools::program("git"));
        cmd.env_clear();
        for key in ["PATH", "SYSTEMROOT", "TEMP", "TMP", "LANG"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        cmd.env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = dir {
            cmd.arg("-C").arg(dir);
        }
        cmd
    }

    /// Runs git; returns whether it succeeded, its output and its error output.
    async fn run(&self, dir: Option<&Path>, args: &[&str]) -> Result<(bool, String, String), GitError> {
        let (ok, out, err) = self.run_bytes(dir, args).await?;
        let mut err = String::from_utf8_lossy(&err).into_owned();
        if let Some((cut, _)) = err.char_indices().find(|(i, _)| *i >= MAX_STDERR) {
            err.truncate(cut);
        }
        Ok((ok, String::from_utf8_lossy(&out).into_owned(), err))
    }

    /// Runs git and returns its raw output bytes; used where binary output matters (a patch's
    /// digest later).
    async fn run_bytes(&self, dir: Option<&Path>, args: &[&str]) -> Result<(bool, Vec<u8>, Vec<u8>), GitError> {
        let mut cmd = self.command(dir);
        cmd.args(args);
        self.finish(cmd, args, b"").await
    }

    /// Runs git with `input` to read, as the owner where it makes a commit, and returns the one
    /// line it answers with.
    async fn feed_git(&self, dir: &Path, args: &[&str], input: &[u8]) -> Result<String, GitError> {
        self.feed_git_at(dir, None, args, input).await
    }

    /// As [`Repos::feed_git`], with the file `index` as git's index.
    async fn feed_git_at(
        &self,
        dir: &Path,
        index: Option<&Path>,
        args: &[&str],
        input: &[u8],
    ) -> Result<String, GitError> {
        let mut cmd = self.command(Some(dir));
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.args(args).stdin(Stdio::piped());
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), "owner").env(format!("GIT_{who}_EMAIL"), "owner@andaime.invalid");
        }
        match self.finish(cmd, args, input).await? {
            (true, out, _) => Ok(String::from_utf8_lossy(&out).trim().to_owned()),
            (false, _, err) => Err(GitError::Git {
                args: args.first().copied().unwrap_or_default().to_owned(),
                message: String::from_utf8_lossy(&err).trim().to_owned(),
            }),
        }
    }

    async fn finish(
        &self,
        mut cmd: Command,
        args: &[&str],
        input: &[u8],
    ) -> Result<(bool, Vec<u8>, Vec<u8>), GitError> {
        let mut child = cmd.spawn().map_err(GitError::Spawn)?;
        let stdin = child.stdin.take();
        let feed = async {
            if let Some(mut stdin) = stdin {
                // Git that ends early says why itself.
                let _ = stdin.write_all(input).await;
            }
        };
        // Both at once: git that answers while it reads would wait for a reader, and this for git.
        let fed = async { tokio::join!(feed, child.wait_with_output()).1 };
        let out = tokio::time::timeout(GIT_TIMEOUT, fed)
            .await
            .map_err(|_| GitError::Timeout(args.join(" "), GIT_TIMEOUT.as_secs()))?
            .map_err(GitError::Spawn)?;
        Ok((out.status.success(), out.stdout, out.stderr))
    }

    /// Runs git and returns its output; a failure is an error with git's message.
    async fn git(&self, dir: Option<&Path>, args: &[&str]) -> Result<String, GitError> {
        match self.run(dir, args).await? {
            (true, out, _) => Ok(out),
            (false, _, err) => Err(GitError::Git { args: args.join(" "), message: err.trim().to_owned() }),
        }
    }
}

fn write_hook(path: &Path, text: &str) -> Result<(), GitError> {
    let io = |source| GitError::Io { path: path.to_owned(), source };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    std::fs::write(path, text).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(io)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
