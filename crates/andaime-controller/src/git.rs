//! The projects' git repositories, hosted by the controller.
//!
//! Each project has a bare repository at `<data_dir>/repos/<project>.git`. Workers clone and
//! push it over the worker port (mutual TLS) at `/v1/git/<project>.git`, through
//! `git http-backend`. A pre-receive hook lets them push only `task/*` and `gate/*` branches,
//! and the repository refuses deletes and rewrites, so a branch only grows. `main` moves only
//! when the controller merges a task: a compare-and-swap with `git update-ref`, so two merges
//! can never lose one another.

mod blobs;
mod lines;

pub use blobs::{Changed, Held, Listed};
pub use lines::Lines;

use crate::serve::Peer;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;

/// The branch the controller keeps; workers never push it.
pub const MAIN: &str = "main";
/// The folder in the data dir that holds the repositories.
pub const REPOS_DIR: &str = "repos";
/// A local git command gets this long.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
/// A clone, fetch or push gets this long.
const BACKEND_TIMEOUT: Duration = Duration::from_secs(1800);
/// The most a push may send.
const MAX_REQUEST_BYTES: u64 = 1 << 30;
/// Clones, fetches and pushes served at once; more wait.
const MAX_BACKENDS: usize = 16;
/// What git answers is passed on in pieces of up to so many bytes: all that a pipe holds. With small
/// ones a few checkouts of a large project keep a processor busy with nothing but reading.
const PIECE: usize = 64 * 1024;
/// The CGI header block of `git http-backend`, at most.
const MAX_CGI_HEAD: usize = 16 * 1024;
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

/// One commit of main, and the files it changed there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    pub commit: String,
    pub subject: String,
    pub files: Vec<String>,
}

/// What git calls a file without a byte, in a SHA-1 and in a SHA-256 repository.
const EMPTY_BLOBS: [&str; 2] =
    ["e69de29bb2d1d6434b8b29ae775ad8c2e48c5391", "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"];
/// Most empty files of one commit whose history [`Repos::emptied`] reads.
const EMPTY_LOOKED_UP: usize = 20;

/// The blobs before and after in one entry of git's raw format:
/// `:100644 100644 <before> <after> M`, and what follows.
fn raw_blobs(entry: &str) -> Option<(&str, &str)> {
    let mut fields = entry.strip_prefix(':')?.split([' ', '\t']).skip(2);
    Some((fields.next()?, fields.next()?))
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

    /// The commit a branch points at, or `None` if it does not exist.
    ///
    /// # Errors
    /// There is no repository, the branch name is not one Andaime uses, or git failed.
    pub async fn rev(&self, project: &str, branch: &str) -> Result<Option<String>, GitError> {
        if branch != MAIN && !valid_branch(branch) {
            return Err(GitError::BadBranch(branch.to_owned()));
        }
        let path = self.existing(project)?;
        let spec = format!("refs/heads/{branch}^{{commit}}");
        match self.run(Some(&path), &["rev-parse", "--quiet", "--verify", &spec]).await? {
            (true, out, _) => Ok(Some(out.trim().to_owned())),
            (false, _, _) => Ok(None),
        }
    }

    /// Whether the repository has the commit `id` (a full commit id).
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn has_commit(&self, project: &str, id: &str) -> Result<bool, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git {
                args: "rev-parse --verify".into(),
                message: format!("{id:?} is not a commit id"),
            });
        }
        let path = self.existing(project)?;
        let spec = format!("{id}^{{commit}}");
        Ok(self.run(Some(&path), &["rev-parse", "--quiet", "--verify", &spec]).await?.0)
    }

    /// The parents of the commit `id` (a full commit id), in order.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id or not a commit here, or git failed.
    pub async fn parents(&self, project: &str, id: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git {
                args: "rev-list --parents".into(),
                message: format!("{id:?} is not a commit id"),
            });
        }
        let path = self.existing(project)?;
        let out = self.git(Some(&path), &["rev-list", "--parents", "--max-count=1", id]).await?;
        // `<id> <parent>…`
        Ok(out.split_whitespace().skip(1).map(str::to_owned).collect())
    }

    /// Whether `ancestor` is `commit` or one of its ancestors.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn is_ancestor(&self, project: &str, ancestor: &str, commit: &str) -> Result<bool, GitError> {
        let path = self.existing(project)?;
        let (ok, _, err) = self.run(Some(&path), &["merge-base", "--is-ancestor", ancestor, commit]).await?;
        if !ok && !err.trim().is_empty() {
            return Err(GitError::Git { args: "merge-base --is-ancestor".into(), message: err.trim().to_owned() });
        }
        Ok(ok)
    }

    /// Moves `main` from `expected` to `new`, if it still points at `expected`. Returns false
    /// when it moved meanwhile. `new` must contain `expected`: main never loses a commit.
    ///
    /// # Errors
    /// There is no repository, `new` does not contain `expected`, or git failed.
    pub async fn move_main(&self, project: &str, new: &str, expected: &str) -> Result<bool, GitError> {
        let path = self.existing(project)?;
        if !self.is_ancestor(project, expected, new).await? {
            return Err(GitError::Git {
                args: "update-ref main".into(),
                message: format!("{new} does not contain main's {expected}"),
            });
        }
        let main = format!("refs/heads/{MAIN}");
        let (ok, _, err) = self.run(Some(&path), &["update-ref", "-m", "andaime: merge", &main, new, expected]).await?;
        if ok {
            return Ok(true);
        }
        if self.rev(project, MAIN).await?.as_deref() != Some(expected) {
            return Ok(false);
        }
        Err(GitError::Git { args: "update-ref main".into(), message: err.trim().to_owned() })
    }

    /// Puts `text` at `file`, a file at the top of the repository, on `main` as a commit of the
    /// owner's own. `expected` is what main points at, `None` for a repository without a commit.
    /// Returns main's new commit, `expected` when the file says that already, and `None` when main
    /// moved meanwhile.
    ///
    /// # Errors
    /// There is no repository, `file` is no plain name, or git failed.
    pub async fn put_file(
        &self,
        project: &str,
        expected: Option<&str>,
        (file, text): (&str, &str),
        message: &str,
    ) -> Result<Option<String>, GitError> {
        let bad = |message: String| GitError::Git { args: "commit-tree".into(), message };
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if file.is_empty() || file.starts_with(['.', '-']) || !file.chars().all(plain) {
            return Err(bad(format!("{file:?} is no plain file name")));
        }
        if let Some(id) = expected.filter(|id| !full_sha(id)) {
            return Err(bad(format!("{id:?} is not a commit id")));
        }
        let path = self.existing(project)?;
        let blob = self.feed_git(&path, &["hash-object", "-w", "--stdin"], text.as_bytes()).await?;
        // The tree of main with this one entry changed. The names are bytes, not always text.
        let mut tree = Vec::new();
        if let Some(id) = expected {
            let (ok, out, err) = self.run_bytes(Some(&path), &["ls-tree", "-z", "--full-tree", id]).await?;
            if !ok {
                return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
            }
            for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let name = entry.iter().position(|b| *b == b'\t').and_then(|at| entry.get(at + 1..));
                if name != Some(file.as_bytes()) {
                    tree.extend_from_slice(entry);
                    tree.push(0);
                }
            }
        }
        tree.extend_from_slice(format!("100644 blob {blob}\t{file}\0").as_bytes());
        let tree = self.feed_git(&path, &["mktree", "-z"], &tree).await?;
        self.owners_commit(project, expected, &tree, message).await
    }

    /// Puts `owned`, files and folders, on `main` as they were in the commit `from`, as a commit of the owner's own:
    /// what was changed in them since goes, and so does what was added. `expected` is what main points at. Returns
    /// main's new commit, `expected` when nothing differs, and `None` when main moved meanwhile.
    ///
    /// # Errors
    /// There is no repository, main does not hold `from`, `from` holds nothing at one of the paths, or git failed.
    pub async fn put_back(
        &self,
        project: &str,
        expected: &str,
        from: &str,
        owned: &[String],
    ) -> Result<Option<String>, GitError> {
        let bad = |message: String| GitError::Git { args: "read-tree".into(), message };
        if !full_sha(from) || !full_sha(expected) || !self.is_ancestor(project, from, expected).await? {
            return Err(bad(format!("{from:?} is not the full id of a commit on main")));
        }
        let path = self.existing(project)?;
        // The files of main without the owner's, and of the owner's those that were there then. The names are
        // bytes, not always text.
        let (mut files, mut found) = (Vec::new(), vec![false; owned.len()]);
        for (id, then) in [(expected, false), (from, true)] {
            let (ok, out, err) = self.run_bytes(Some(&path), &["ls-tree", "-r", "-z", "--full-tree", id]).await?;
            if !ok {
                return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
            }
            for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let name =
                    entry.iter().position(|b| *b == b'\t').and_then(|at| entry.get(at + 1..)).unwrap_or_default();
                let name = String::from_utf8_lossy(name);
                let mut theirs = false;
                for (own, found) in owned.iter().zip(&mut found) {
                    if lies_in(&name, own) {
                        theirs = true;
                        *found |= then;
                    }
                }
                if theirs == then {
                    files.extend_from_slice(entry);
                    files.push(0);
                }
            }
        }
        if let Some((own, _)) = owned.iter().zip(&found).find(|(_, found)| !**found) {
            return Err(bad(format!("there is no `{own}` in {from}")));
        }
        let index = path.join(format!("owners-index-{}", ulid::Ulid::new()));
        let tree = async {
            self.feed_git_at(&path, Some(&index), &["update-index", "-z", "--index-info"], &files).await?;
            self.feed_git_at(&path, Some(&index), &["write-tree"], b"").await
        };
        let tree = tree.await;
        let _ = tokio::fs::remove_file(&index).await;
        self.owners_commit(project, Some(expected), &tree?, "The owner's files, as they were").await
    }

    /// Makes `tree` main's next commit, the owner's own; see [`Repos::put_file`] for what it returns.
    async fn owners_commit(
        &self,
        project: &str,
        expected: Option<&str>,
        tree: &str,
        message: &str,
    ) -> Result<Option<String>, GitError> {
        let path = self.existing(project)?;
        if let Some(id) = expected
            && self.tree(project, id).await? == tree
        {
            return Ok(Some(id.to_owned()));
        }
        let mut args = vec!["commit-tree", tree, "-m", message];
        args.extend(expected.map(|id| ["-p", id]).into_iter().flatten());
        let commit = self.feed_git(&path, &args, b"").await?;
        let zero = "0".repeat(commit.len());
        let main = format!("refs/heads/{MAIN}");
        let args = ["update-ref", "-m", "andaime: the owner's file", &main, &commit, expected.unwrap_or(&zero)];
        let (ok, _, err) = self.run(Some(&path), &args).await?;
        if ok {
            return Ok(Some(commit));
        }
        if self.rev(project, MAIN).await?.as_deref() != expected {
            return Ok(None);
        }
        Err(GitError::Git { args: "update-ref main".into(), message: err.trim().to_owned() })
    }

    /// The text of `file` in the commit `id`, or `None` when it has no such file.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, git failed, or the file is no text or
    /// holds more than `max` bytes.
    pub async fn text(&self, project: &str, id: &str, file: &str, max: usize) -> Result<Option<String>, GitError> {
        let bad = |message: String| GitError::Git { args: "cat-file".into(), message };
        let path = self.existing(project)?;
        if self.present(project, id, &[file.to_owned()]).await?.is_empty() {
            return Ok(None);
        }
        let spec = format!("{id}:{file}");
        let size = self.git(Some(&path), &["cat-file", "-s", &spec]).await?;
        if size.trim().parse::<usize>().map_or(true, |n| n > max) {
            return Err(bad(format!("{file} holds more than {max} bytes")));
        }
        let (ok, out, err) = self.run_bytes(Some(&path), &["cat-file", "blob", &spec]).await?;
        if !ok {
            return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
        }
        String::from_utf8(out).map(Some).map_err(|_| bad(format!("{file} is no text")))
    }

    /// Every branch whose name starts with `prefix` (such as `gate/`), short names, sorted.
    ///
    /// # Errors
    /// There is no repository, the prefix does not start a name Andaime uses, or git failed.
    pub async fn branches(&self, project: &str, prefix: &str) -> Result<Vec<String>, GitError> {
        let trimmed = prefix.trim_end_matches(['.', '-', '_']);
        if !(matches!(prefix, "gate/" | "task/") || valid_branch(trimmed)) {
            return Err(GitError::BadBranch(prefix.to_owned()));
        }
        let path = self.existing(project)?;
        let pattern = format!("refs/heads/{prefix}*");
        let listed = self.git(Some(&path), &["for-each-ref", "--format=%(refname:strip=2)", &pattern]).await?;
        let mut branches: Vec<String> =
            listed.lines().filter(|b| b.starts_with(prefix) && valid_branch(b)).map(str::to_owned).collect();
        branches.sort();
        branches.dedup();
        Ok(branches)
    }

    /// Deletes a `task/*` or `gate/*` branch, if it exists.
    ///
    /// # Errors
    /// There is no repository, the name is not one Andaime uses, or git failed.
    pub async fn delete_branch(&self, project: &str, branch: &str) -> Result<(), GitError> {
        if !valid_branch(branch) {
            return Err(GitError::BadBranch(branch.to_owned()));
        }
        let path = self.existing(project)?;
        let r = format!("refs/heads/{branch}");
        self.git(Some(&path), &["update-ref", "-d", &r]).await.map(drop)
    }

    /// Deletes every `task/*` or `gate/*` branch whose name starts with `prefix` (such as
    /// `gate/T-001.12.`). Returns how many it deleted.
    ///
    /// # Errors
    /// There is no repository, the prefix does not start a name Andaime uses, or git failed.
    pub async fn delete_branches(&self, project: &str, prefix: &str) -> Result<usize, GitError> {
        // No glob characters, and the part after `task/` or `gate/` is a plain id.
        if !valid_branch(prefix.trim_end_matches(['.', '-', '_'])) {
            return Err(GitError::BadBranch(prefix.to_owned()));
        }
        let path = self.existing(project)?;
        let pattern = format!("refs/heads/{prefix}*");
        let listed = self.git(Some(&path), &["for-each-ref", "--format=%(refname:strip=2)", &pattern]).await?;
        let mut deleted = 0;
        for branch in listed.lines().filter(|b| b.starts_with(prefix) && valid_branch(b)) {
            self.delete_branch(project, branch).await?;
            deleted += 1;
        }
        Ok(deleted)
    }

    /// Files changed between two commits, for the audit lens and the task's lease check.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn changed_files(&self, project: &str, from: &str, to: &str) -> Result<Vec<String>, GitError> {
        let path = self.existing(project)?;
        let range = format!("{from}...{to}");
        let out = self.git(Some(&path), &["diff", "--name-only", "-z", "--no-renames", &range]).await?;
        Ok(out.split('\0').filter(|name| !name.is_empty()).map(str::to_owned).collect())
    }

    /// Files changed on the way to `to` that `from` does not have in the same form by now: what a merge of `to`
    /// would change there. A file that was copied from the newer `from` is none of them.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn new_to(&self, project: &str, from: &str, to: &str) -> Result<Vec<String>, GitError> {
        let mut files = self.changed_files(project, from, to).await?;
        if !files.is_empty() {
            let path = self.existing(project)?;
            let out = self.git(Some(&path), &["diff", "--name-only", "-z", "--no-renames", from, to, "--"]).await?;
            let differ: HashSet<&str> = out.split('\0').collect();
            files.retain(|file| differ.contains(file.as_str()));
        }
        Ok(files)
    }

    /// What came onto main after the commit `from` up to `to`, the newest first: at most `most`, and how
    /// many there are in all.
    ///
    /// # Errors
    /// There is no repository, a commit id is not a full one, or git failed.
    pub async fn landed(
        &self,
        project: &str,
        (from, to): (&str, &str),
        most: usize,
    ) -> Result<(Vec<Landed>, usize), GitError> {
        if let Some(bad) = [from, to].into_iter().find(|id| !full_sha(id)) {
            return Err(GitError::Git { args: "log".into(), message: format!("{bad:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let range = format!("{from}..{to}");
        let count = self.git(Some(&path), &["rev-list", "--count", "--first-parent", &range]).await?;
        let most = format!("--max-count={most}");
        // A merge is compared with what main was before it.
        let names = ["-c", "core.quotepath=off", "log", "--first-parent", "-m", "--name-only", "--no-renames"];
        let out = self.git(Some(&path), &[&names[..], &["--format=%x01%H %s", &most, &range]].concat()).await?;
        let one = |text: &str| {
            let mut lines = text.lines();
            let (commit, subject) = lines.next()?.split_once(' ')?;
            let files = lines.filter(|l| !l.is_empty()).map(str::to_owned).collect();
            Some(Landed { commit: commit.to_owned(), subject: subject.to_owned(), files })
        };
        Ok((out.split('\u{1}').filter_map(one).collect(), count.trim().parse().unwrap_or(0)))
    }

    /// The files that are empty in the commit `to` and had content before it: on `from`, or in a
    /// commit made since. Each comes with a commit that still has the content (`<id>~1`).
    ///
    /// # Errors
    /// There is no repository, a commit id is not a full one, or git failed.
    pub async fn emptied(&self, project: &str, from: &str, to: &str) -> Result<Vec<(String, String)>, GitError> {
        if let Some(bad) = [from, to].into_iter().find(|id| !full_sha(id)) {
            return Err(GitError::Git { args: "diff".into(), message: format!("{bad:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let range = format!("{from}...{to}");
        let out = self.git(Some(&path), &["diff", "--raw", "-z", "--no-abbrev", "--no-renames", &range]).await?;
        let mut parts = out.split('\0');
        let mut empty = Vec::new();
        while let (Some(entry), Some(name)) = (parts.next(), parts.next()) {
            if raw_blobs(entry).is_some_and(|(_, new)| EMPTY_BLOBS.contains(&new)) {
                empty.push(name);
            }
        }
        let range = format!("{from}..{to}");
        let mut emptied = Vec::new();
        for name in empty.into_iter().take(EMPTY_LOOKED_UP) {
            let only = format!(":(literal){name}");
            let args = ["log", "--format=%H", "--raw", "--no-abbrev", "--no-renames", &range, "--", &only];
            let log = self.git(Some(&path), &args).await?;
            let mut commit = "";
            for line in log.lines() {
                if full_sha(line) {
                    commit = line;
                } else if let Some((old, new)) = raw_blobs(line)
                    && EMPTY_BLOBS.contains(&new)
                    && !EMPTY_BLOBS.contains(&old)
                    && old.contains(|c| c != '0')
                {
                    emptied.push((name.to_owned(), format!("{commit}~1")));
                    break;
                }
            }
        }
        Ok(emptied)
    }

    /// Which of `paths` (relative file or folder names, taken literally) the commit `id` has.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn present(&self, project: &str, id: &str, paths: &[String]) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "ls-tree".into(), message: format!("{id:?} is not a commit id") });
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let path = self.existing(project)?;
        let mut args = vec!["ls-tree", "--name-only", "-z", "--full-tree", id, "--"];
        args.extend(paths.iter().map(String::as_str));
        let out = self.git(Some(&path), &args).await?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    /// The paths of the files below `folder` in the commit `id`, or of all where it is empty.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn names(&self, project: &str, id: &str, folder: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "ls-tree".into(), message: format!("{id:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let below = format!("{}/", folder.trim_end_matches('/'));
        let mut args = vec!["ls-tree", "-r", "--name-only", "-z", "--full-tree", id];
        if !folder.is_empty() {
            args.extend(["--", &below]);
        }
        let out = self.git(Some(&path), &args).await?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    /// The names of the files and folders at the top of the commit `id`.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn top(&self, project: &str, id: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "ls-tree".into(), message: format!("{id:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let out = self.git(Some(&path), &["ls-tree", "--name-only", "-z", "--full-tree", id]).await?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    /// The files below `folder` in the commit `id`, by their path below it.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, git failed, or they hold more than
    /// `max` bytes together.
    pub async fn files(
        &self,
        project: &str,
        id: &str,
        folder: &str,
        max: usize,
    ) -> Result<BTreeMap<String, Vec<u8>>, GitError> {
        let bad = |message: String| GitError::Git { args: "ls-tree".into(), message };
        if !full_sha(id) {
            return Err(bad(format!("{id:?} is not a commit id")));
        }
        let path = self.existing(project)?;
        let below = format!("{}/", folder.trim_end_matches('/'));
        let args = ["ls-tree", "-r", "-l", "-z", "--full-tree", id, "--", &below];
        let list = self.git(Some(&path), &args).await?;
        let mut blobs = Vec::new();
        let mut all = 0usize;
        for entry in list.split('\0').filter(|e| !e.is_empty()) {
            let Some((about, name)) = entry.split_once('\t') else { continue };
            let mut about = about.split_whitespace();
            let (Some(_), Some("blob"), Some(blob)) = (about.next(), about.next(), about.next()) else { continue };
            all = all.saturating_add(about.next().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX));
            if let Some(name) = name.strip_prefix(&below) {
                blobs.push((name.to_owned(), blob.to_owned()));
            }
        }
        if all > max {
            return Err(bad(format!("the files in {folder} hold more than {max} bytes")));
        }
        let mut files = BTreeMap::new();
        for (name, blob) in blobs {
            let (ok, out, err) = self.run_bytes(Some(&path), &["cat-file", "blob", &blob]).await?;
            if !ok {
                return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
            }
            files.insert(name, out);
        }
        Ok(files)
    }

    /// The tree OID of the commit `id` (a full commit id).
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn tree(&self, project: &str, commit: &str) -> Result<String, GitError> {
        if !full_sha(commit) {
            return Err(GitError::Git {
                args: "rev-parse --verify".into(),
                message: format!("{commit:?} is not a commit id"),
            });
        }
        let path = self.existing(project)?;
        let spec = format!("{commit}^{{tree}}");
        let out = self.git(Some(&path), &["rev-parse", "--verify", &spec]).await?;
        Ok(out.trim().to_owned())
    }

    /// The merge-base of two commits (full ids), or `None` when they share no history.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn merge_base(&self, project: &str, a: &str, b: &str) -> Result<Option<String>, GitError> {
        for id in [a, b] {
            if !full_sha(id) {
                return Err(GitError::Git { args: "merge-base".into(), message: format!("{id:?} is not a commit id") });
            }
        }
        let path = self.existing(project)?;
        let (ok, out, err) = self.run(Some(&path), &["merge-base", a, b]).await?;
        if ok {
            return Ok(Some(out.trim().to_owned()));
        }
        if err.trim().is_empty() {
            Ok(None)
        } else {
            Err(GitError::Git { args: "merge-base".into(), message: err.trim().to_owned() })
        }
    }

    /// The files in which the commits `ours` and `theirs` (full ids) conflict when they are merged. No
    /// branch moves, and nothing is checked out.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn conflicts(&self, project: &str, ours: &str, theirs: &str) -> Result<Vec<String>, GitError> {
        let failed = |message: String| GitError::Git { args: "merge-tree".into(), message };
        if let Some(id) = [ours, theirs].into_iter().find(|id| !full_sha(id)) {
            return Err(failed(format!("{id:?} is not a commit id")));
        }
        let path = self.existing(project)?;
        let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", ours, theirs];
        let (merged, out, err) = self.run(Some(&path), &args).await?;
        if merged {
            return Ok(Vec::new());
        }
        // Where it does not merge git fails too, but says the tree it got to and then the files.
        let mut said = out.split('\0');
        if !said.next().is_some_and(full_sha) {
            return Err(failed(err.trim().to_owned()));
        }
        Ok(said.take_while(|name| !name.is_empty()).map(str::to_owned).collect())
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

    /// Serves one smart-HTTP request (`info/refs`, `git-upload-pack`, `git-receive-pack`) for
    /// `worker` through `git http-backend`. Anything else is 404: the dumb protocol is off.
    pub async fn http(&self, req: GitRequest) -> Response {
        let Some(path_info) = smart_path(&req.method, &req.path, req.query.as_deref()) else {
            return (StatusCode::NOT_FOUND, "not a git smart-HTTP path").into_response();
        };
        let project =
            path_info.trim_start_matches('/').split_once(".git/").map(|(p, _)| p.to_owned()).unwrap_or_default();
        if self.existing(&project).is_err() {
            return (StatusCode::NOT_FOUND, "no such repository").into_response();
        }
        let Ok(permit) = Arc::clone(&self.backends).acquire_owned().await else {
            return (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response();
        };
        let mut cmd = self.command(None);
        cmd.arg("http-backend")
            .stdin(Stdio::piped())
            .env("GIT_PROJECT_ROOT", &self.root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", &path_info)
            .env("REQUEST_METHOD", req.method.as_str())
            .env("QUERY_STRING", req.query.as_deref().unwrap_or(""))
            .env("REMOTE_USER", &req.worker)
            .env("REMOTE_ADDR", req.peer.addr.ip().to_string());
        for (header, var) in [
            ("content-type", "CONTENT_TYPE"),
            ("content-length", "CONTENT_LENGTH"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
            ("git-protocol", "GIT_PROTOCOL"),
        ] {
            if let Some(v) = req.headers.get(header).and_then(|v| v.to_str().ok()).filter(|v| v.len() <= 256) {
                cmd.env(var, v);
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "could not start git http-backend");
                return (StatusCode::INTERNAL_SERVER_ERROR, "git is not available").into_response();
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "git http-backend has no pipes").into_response();
        };
        tokio::spawn(feed(req.body, stdin));
        let worker = req.worker.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut err = Vec::new();
            let mut stderr = stderr.take(u64::try_from(MAX_STDERR).unwrap_or(u64::MAX));
            let read = async {
                let _ = stderr.read_to_end(&mut err).await;
                child.wait().await
            };
            match tokio::time::timeout(BACKEND_TIMEOUT, read).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => {
                    let message = String::from_utf8_lossy(&err);
                    tracing::warn!(%worker, %status, error = %message.trim(), "git http-backend failed");
                }
                Ok(Err(e)) => tracing::warn!(%worker, error = %e, "could not wait for git http-backend"),
                Err(_) => {
                    tracing::warn!(%worker, "git http-backend took too long; stopping it");
                    let _ = child.kill().await;
                }
            }
        });
        let mut out = BufReader::new(stdout);
        match cgi_head(&mut out).await {
            Ok((status, headers)) => {
                let mut res = Response::new(Body::from_stream(ReaderStream::with_capacity(out, PIECE)));
                *res.status_mut() = status;
                *res.headers_mut() = headers;
                res
            }
            Err(e) => {
                tracing::warn!(error = %e, "git http-backend answered badly");
                (StatusCode::BAD_GATEWAY, "git http-backend answered badly").into_response()
            }
        }
    }
}

/// One request for the git backend.
pub struct GitRequest {
    pub worker: String,
    pub peer: Peer,
    pub method: Method,
    /// After `/v1/git`: `/<project>.git/info/refs`.
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
    pub body: Body,
}

/// The `PATH_INFO` for a smart-HTTP request, or `None` for anything else.
fn smart_path(method: &Method, path: &str, query: Option<&str>) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    let (project, action) = rest.split_once(".git/")?;
    if !valid_project(project) {
        return None;
    }
    let ok = match action {
        "info/refs" => {
            *method == Method::GET && matches!(query, Some("service=git-upload-pack" | "service=git-receive-pack"))
        }
        "git-upload-pack" | "git-receive-pack" => *method == Method::POST,
        _ => false,
    };
    ok.then(|| format!("/{project}.git/{action}"))
}

/// Copies the request body into git's input, up to [`MAX_REQUEST_BYTES`].
async fn feed(body: Body, mut stdin: tokio::process::ChildStdin) {
    let mut stream = body.into_data_stream();
    let mut sent: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else { return };
        sent = sent.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if sent > MAX_REQUEST_BYTES {
            tracing::warn!("a push was larger than {MAX_REQUEST_BYTES} bytes; cut off");
            return;
        }
        if stdin.write_all(&chunk).await.is_err() {
            return;
        }
    }
    let _ = stdin.shutdown().await;
}

/// Reads the CGI header block: the status and the headers to pass on.
async fn cgi_head<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> std::io::Result<(StatusCode, HeaderMap)> {
    let bad = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_owned());
    let mut status = StatusCode::OK;
    let mut headers = HeaderMap::new();
    let mut read = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).await?;
        read += n;
        if n == 0 {
            return Err(bad("the header block ended early"));
        }
        if read > MAX_CGI_HEAD {
            return Err(bad("the header block is too long"));
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            return Ok((status, headers));
        }
        let (name, value) = l.split_once(':').ok_or_else(|| bad("a header line has no colon"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            let code = value.split_whitespace().next().unwrap_or_default();
            status =
                code.parse::<u16>().ok().and_then(|c| StatusCode::from_u16(c).ok()).ok_or_else(|| bad("bad status"))?;
        } else {
            let name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| bad("bad header name"))?;
            let value = HeaderValue::from_str(value).map_err(|_| bad("bad header value"))?;
            headers.append(name, value);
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
mod tests {
    use super::*;

    #[test]
    fn names_are_checked() {
        for ok in ["linkshort", "rack-holm_2", "a.b"] {
            assert!(valid_project(ok), "{ok}");
        }
        for bad in ["", ".git", "a/b", "a b", "..", &"x".repeat(65)] {
            assert!(!valid_project(bad), "{bad:?}");
        }
        for ok in ["task/T-001", "gate/T-001.2"] {
            assert!(valid_branch(ok), "{ok}");
        }
        for bad in ["main", "task/", "task/a/b", "task/..x", "task/-x", "feature/x", "gate/a b"] {
            assert!(!valid_branch(bad), "{bad:?}");
        }
    }

    /// By its name alone it would be started by a copy of the whole controller, many times a second.
    #[cfg(unix)]
    #[test]
    fn git_is_started_by_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let git = Repos::new(dir.path()).unwrap().command(None);
        assert!(Path::new(git.as_std().get_program()).is_absolute(), "{git:?}");
    }

    #[test]
    fn full_commit_ids_are_told_from_anything_else() {
        assert!(full_sha(&"a".repeat(40)) && full_sha(&"0123456789abcdef".repeat(4)));
        for bad in ["", "abc1234", &"A".repeat(40), &"g".repeat(40), &"a".repeat(41), "--all", "HEAD~1"] {
            assert!(!full_sha(bad), "{bad:?}");
        }
    }

    #[test]
    fn only_smart_http_paths_are_served() {
        let get = Method::GET;
        let post = Method::POST;
        assert_eq!(
            smart_path(&get, "/p.git/info/refs", Some("service=git-upload-pack")).as_deref(),
            Some("/p.git/info/refs")
        );
        assert!(smart_path(&get, "/p.git/info/refs", Some("service=git-receive-pack")).is_some());
        assert!(smart_path(&post, "/p.git/git-receive-pack", None).is_some());
        assert!(smart_path(&get, "/p.git/info/refs", None).is_none(), "the dumb protocol is off");
        assert!(smart_path(&get, "/p.git/HEAD", None).is_none());
        assert!(smart_path(&get, "/p.git/objects/ab/cd", None).is_none());
        assert!(smart_path(&get, "/p.git/git-upload-pack", None).is_none(), "wrong method");
        assert!(smart_path(&post, "/../x.git/git-upload-pack", None).is_none());
        assert!(smart_path(&post, "/a/b.git/git-upload-pack", None).is_none());
    }

    #[tokio::test]
    async fn the_cgi_head_gives_the_status_and_headers() {
        let text = b"Status: 403 Forbidden\r\nContent-Type: text/plain\r\nExpires: never\r\n\r\nbody";
        let mut r = BufReader::new(&text[..]);
        let (status, headers) = cgi_head(&mut r).await.unwrap();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers["content-type"], "text/plain");
        let mut rest = String::new();
        r.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "body");
        let mut r = BufReader::new(&b"Content-Type: x\n\n"[..]);
        assert_eq!(cgi_head(&mut r).await.unwrap().0, StatusCode::OK);
        let mut r = BufReader::new(&b"Content-Type: x\n"[..]);
        assert!(cgi_head(&mut r).await.is_err(), "no blank line");
        let mut r = BufReader::new(&b"nonsense\n\n"[..]);
        assert!(cgi_head(&mut r).await.is_err());
    }
}
