//! The `repo` tool: the controller's hands in a worker's git checkouts. Models never call it;
//! the controller does, to give an agent its task's branch, to save and push the agent's work,
//! and to build the merge gate's tree.
//!
//! It talks to the controller's repositories over the worker port with the worker's own
//! certificate (mutual TLS). Git dials the controller by the certificate's fixed name,
//! pinned to the controller's address, the same way the control channel verifies it.
//!
//! **Git never reads anything an agent can write but the files it commits.** A checkout's work
//! tree (`<cwd>/<dir>`) is the agent's, but its git directory is the worker's, in
//! `<data_dir>/git-dirs` ([`GIT_DIRS`]), named after a hash of the work tree's full path (so two
//! checkouts never share one, whatever the call's `cwd`), and in the folder of the agent whose
//! folder holds the work tree (`agents/<agent>/`, which that agent's sandbox alone mounts,
//! read-only). Tools may not touch them. Every command names both (`--git-dir`, `--work-tree`),
//! so git never looks for a repository in the work tree: a `.git` folder, file or link an agent
//! makes there, with its config, hooks, attributes or alternates, is never read, and nor is
//! anything it points at. Nor is any configuration but the git directory's and the command
//! line's: no system or global file, and `HOME` leads nowhere. The git directory itself must
//! hold only what the worker's git writes there ([`Git::check_git_dir`]): no `commondir`,
//! alternates or grafts, and in its configuration nothing but the repository's format, its one
//! remote and branches' upstreams, so no filter, diff or merge driver, include or other URL.
//! A new git directory starts from the worker's own copy of the project's repository, which no
//! sandbox sees ([`store`]).
//! Git's output is read as it comes, and only so much of it: past [`MAX_READ`] bytes git is
//! stopped.
//!
//! The work tree must be a real folder (no link on the way), inside the agent's folder when the
//! call names the agent's sandbox (the executor then also holds the agent's lock, so none of its
//! processes runs meanwhile), and never in the worker's data directory. Git goes to its work
//! tree by name, so a check of the name says nothing about where git went if the agent's
//! processes can rename what is there: on Linux a checkout in an agent's folder (or any checkout
//! of a call confined to one) is held out of the agent's reach while git runs on it
//! ([`hold`]), moved by a folder opened without following links, checked to be the same folder
//! around every git command, and moved back at the end of the call. On top of that, every
//! command turns off what could start a program or reach another repository: hooks, fsmonitor,
//! attributes files, submodules, protocols other than the controller's, credential helpers and
//! signing. `checkout` writes a `.git` file into the work tree that points at the git directory,
//! so an agent's own read-only git (`status`, `diff`, `log`) works. For a call that names the
//! agent's sandbox it gives the path in the container ([`CONTAINER_GIT_DIRS`]): no path of the
//! worker's shows.
//!
//! Actions (input `action`):
//! - `checkout {project, dir, branch, base}`: make the git directory if needed, fetch, and put
//!   `dir` on `branch`: the local branch if there is one (it may hold work not pushed yet), else
//!   the pushed branch, else a new branch from `base`. A local branch behind the pushed one is
//!   brought up to it, its own commits and uncommitted changes kept; `pushed` says how that
//!   went ([`Git::catch_up`]). A folder that already holds files but
//!   has no git directory yet (a checkout from before, whose `.git` is deleted unread) keeps its
//!   files: the branch is set without touching them, and they show as changes (`kept: true`).
//! - `commit {dir, branch, message, author}`: stage everything but the crash dumps of the agent's
//!   programs (`left_out` names them) and new or changed files over `max_file_bytes` (`too_big`
//!   names them with their sizes, `too_big_count` tells how many there are: [`left_out`]), refuse
//!   leftover conflict markers, commit if anything changed, and push `branch`.
//! - `sync {dir, base}`: merge the latest `base` into the branch. On conflicts the merge is
//!   left in progress for the agent to resolve; `commit` concludes it.
//! - `merge {project, dir, branch, into, gate_branch, message}`: a clean checkout of `into`
//!   with `branch` merged in (no fast-forward), pushed as `gate_branch`. On conflicts the
//!   merge is aborted and the files are listed.
//! - `diff {dir, base, head, max_bytes}`: what `head` changes from `base` (two commits in the
//!   checkout at `dir`, such as the gate's merge and main before it), for the audit lens: the
//!   files, a stat, and the patch cut to `max_bytes`.
//! - `clean_gate {dir, min_age_secs}`: guarded removal of one gate, baseline or preflight
//!   checkout and its git directory (the controller's cleanup).
//! - `sweep_gates {min_age_secs}`: operator action (through `andaime exec <worker> repo ...` or
//!   `POST /api/workers/<id>/exec`) that applies the same guarded cleanup to every old checkout
//!   under the gate roots, skipping any directory a running call uses.
//!
//! The answer is a JSON object. Conflicts are an answer, not an error. In all of these merges the JSON
//! files that git cannot merge are merged by key ([`json`]): only what does not fit then is a conflict.

use andaime_core::{ToolOutput, ToolSpec};
use andaime_pki::WorkerFiles;
use andaime_tools::{Tool, ToolCtx};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::sync::CancellationToken;

/// What is kept of git's output, per stream.
const MAX_OUTPUT: usize = 16 * 1024;
/// The most bytes of output (both streams) git may write in one command before it is stopped:
/// what is kept is far less, and reading on would only cost time.
const MAX_READ: u64 = 64 << 20;
/// The patch a `diff` returns when the call sets no size.
const DEFAULT_DIFF_BYTES: usize = 32 * 1024;
/// The largest patch a `diff` returns: its answer must stay within the worker's output limit
/// (64 KiB), escaping included.
const MAX_DIFF_BYTES: usize = 40 * 1024;
/// The largest `diff` answer, as JSON.
const MAX_DIFF_ANSWER: usize = 60 * 1024;
/// The largest configuration a checkout's git directory may hold, as `git config --list`
/// prints it: a few hundred bytes, and a hundred more for each branch checked out in it.
const MAX_CONFIG: usize = 1 << 20;

#[path = "repo_hold.rs"]
mod hold;
#[path = "repo_json.rs"]
mod json;
#[path = "repo_left_out.rs"]
mod left_out;
#[path = "repo_store.rs"]
mod store;

use json::Merged;

/// The folder in the worker's data directory that holds the checkouts' git directories.
pub const GIT_DIRS: &str = "git-dirs";
/// Where an agent's sandbox mounts its git directories ([`agent_git_dirs`]), read-only.
pub const CONTAINER_GIT_DIRS: &str = "/run/andaime-git";

/// The git directories of the checkouts in the folder of `agent` (`agents/<agent>` in the
/// workspace): what its sandbox mounts read-only.
#[must_use]
pub fn agent_git_dirs(data_dir: &Path, agent: &str) -> PathBuf {
    data_dir.join(GIT_DIRS).join("agents").join(agent)
}

/// The git directory of the checkout `work` of the worker with this data directory and workspace
/// (all full, real paths). It need not be there.
#[must_use]
pub(crate) fn git_dir_of(data_dir: &Path, workspace: &Path, work: &Path) -> PathBuf {
    git_dir_for_sync(&plain(workspace), &data_dir.join(GIT_DIRS), &plain(work))
}

/// Moves checkouts left held in `workspace` by an earlier call or an earlier worker run back
/// into their agents' folders. Returns how many went back.
///
/// # Errors
/// The workspace's held folder cannot be read. A checkout that cannot be put back stays held
/// and is logged.
pub fn restore_held(workspace: &Path) -> std::io::Result<usize> {
    hold::restore_stranded(&plain(workspace))
}

/// A hash of the work tree `work` (a full, real path): the same however the path is spelled
/// (`a/b` or `a\b`), since its parts are hashed.
fn work_tree_hash(work: &Path) -> String {
    use sha2::Digest as _;
    let parts: Vec<_> = work.components().map(|c| c.as_os_str().to_string_lossy()).collect();
    let digest = sha2::Sha256::digest(parts.join("/").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The name of the git directory of the work tree `work` (a full, real path).
fn git_dir_name(work: &Path) -> String {
    format!("{}.git", work_tree_hash(work))
}

/// How the name of a git directory ends while it is made ([`RepoTool::prepare`]).
const HALF_MADE: &str = "git.partial";
/// Where those of an earlier run lie until they are removed, in [`GIT_DIRS`].
const LEFT_HALF_MADE: &str = "half-made";

/// Takes away the git directories an earlier run of the worker left half made: a checkout that was cut
/// short leaves up to a whole copy of its repository, and nobody asks for it again. For the
/// worker's start, before any call: then nobody makes one. The names are free at once; the folder this
/// returns, if any, is to be removed when there is time.
#[must_use]
pub fn set_half_made_aside(data_dir: &Path) -> Option<PathBuf> {
    let root = data_dir.join(GIT_DIRS);
    let aside = root.join(LEFT_HALF_MADE);
    let folders = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok);
        entries.filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir())).map(|e| e.path()).collect::<Vec<_>>()
    };
    let agents = folders(&root.join("agents"));
    let all = std::iter::once(root).chain(agents).flat_map(|dir| folders(&dir));
    let suffix = format!(".{HALF_MADE}");
    let half = all.filter(|dir| dir.file_name().is_some_and(|name| name.to_string_lossy().ends_with(&suffix)));
    for (n, dir) in half.enumerate() {
        // Some may be there from a start before.
        let to = aside.join(format!("{}-{n}", std::process::id()));
        if let Err(error) = std::fs::create_dir_all(&aside).and_then(|()| std::fs::rename(&dir, to)) {
            tracing::warn!(%error, dir = %dir.display(), "a half-made git directory stays");
        }
    }
    aside.is_dir().then_some(aside)
}

/// The `repo` tool of one worker.
#[derive(Debug)]
pub struct RepoTool {
    files: WorkerFiles,
    /// The controller's worker port, as the worker was configured: `host[:port]`.
    controller: String,
    /// Where the checkouts' git directories are ([`GIT_DIRS`]).
    git_dirs: PathBuf,
    /// The worker's copy of each project's repository, which new git directories are made from.
    stores: store::Stores,
    /// The workspace, real and without the `\\?\` prefix: its `agents/<agent>` folders are the
    /// agents'.
    workspace: PathBuf,
    /// The checkouts this worker's calls hold now ([`hold`]).
    claims: hold::Claims,
    /// Tests only: where the repositories are, instead of the controller.
    remote_base: Option<String>,
}

impl RepoTool {
    /// A tool using the identity in `data_dir` to reach `controller`, for checkouts in
    /// `workspace`.
    ///
    /// # Errors
    /// Its folders in `data_dir` cannot be created, or the workspace does not exist.
    pub fn new(data_dir: &Path, workspace: &Path, controller: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(data_dir.join(GIT_DIRS))?;
        // Canonical, as the sandboxes mount it: the `.git` files name it, in the containers too.
        let git_dirs = std::fs::canonicalize(data_dir.join(GIT_DIRS))?;
        std::fs::create_dir_all(workspace)?;
        let workspace = plain(&std::fs::canonicalize(workspace)?);
        let claims = hold::claims_for(&workspace);
        Ok(Self {
            files: WorkerFiles::in_dir(data_dir),
            controller: controller.to_owned(),
            stores: store::Stores::beside(&git_dirs),
            git_dirs,
            workspace,
            claims,
            remote_base: None,
        })
    }

    /// The same tool with the repositories in the folder `base` instead of at the controller.
    #[cfg(test)]
    #[cfg(target_os = "linux")]
    pub(crate) fn with_remote(mut self, base: &str) -> Self {
        self.remote_base = Some(base.to_owned());
        self
    }

    /// Moves checkouts left held in this worker's workspace by an earlier call or run back into
    /// their agents' folders.
    ///
    /// # Errors
    /// The workspace's held folder cannot be read.
    pub fn restore_held(&self) -> std::io::Result<usize> {
        hold::restore_stranded(&self.workspace)
    }

    /// The agent whose folder (`agents/<agent>` in the workspace) holds the work tree `work`.
    fn agent_of<'w>(&self, work: &'w Path) -> Option<&'w std::ffi::OsStr> {
        let rest = work.strip_prefix(self.workspace.join("agents")).ok()?;
        match rest.components().next() {
            Some(Component::Normal(agent)) => Some(agent),
            _ => None,
        }
    }

    /// The git directory of the work tree `work` (a full, real path): in its agent's folder of
    /// git directories when an agent's folder holds it.
    fn git_dir_for(&self, work: &Path) -> PathBuf {
        let name = git_dir_name(work);
        match self.agent_of(work) {
            Some(agent) => self.git_dirs.join("agents").join(agent).join(name),
            None => self.git_dirs.join(name),
        }
    }

    /// Removes one gate checkout tree and its git directory, guarded: only the gate roots are
    /// accepted, links and escapes are refused, a directory any running call uses is refused,
    /// and the tree must be at least `min_age_secs` old (0 disables the age check).
    async fn clean_gate(&self, dir: &str, min_age_secs: u32, ctx: &ToolCtx) -> Result<Value, String> {
        let rel = relative_dir(dir)?;
        gate_clean_shape(rel)?;
        let workspace = plain(&self.workspace);
        let work = workspace.join(rel);
        let real = ctx.guard.resolve(&ctx.cwd, dir).map_err(|e| format!("`{dir}` cannot be used: {e}"))?;
        if plain(&real) != work {
            return Err(format!(
                "`{dir}` must be a real folder in the workspace, not a link (it leads to {})",
                real.display()
            ));
        }
        check_no_links(&workspace, rel)?;
        if ctx.live_overlaps(dir) {
            return Err(format!("`{dir}` is in use by a running call"));
        }
        let meta = match tokio::fs::symlink_metadata(&work).await {
            Ok(meta) => meta,
            // A checkout that was cut short may have come as far as its git directory only.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.remove_gate(work).await?;
                return Ok(json!({"cleaned": false, "existed": false}));
            }
            Err(e) => return Err(format!("cannot read {}: {e}", work.display())),
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("`{dir}` is not a real folder"));
        }
        if min_age_secs > 0 {
            let modified = meta.modified().map_err(|e| format!("cannot read {}'s time: {e}", work.display()))?;
            let age = std::time::SystemTime::now().duration_since(modified).unwrap_or_default();
            if age < Duration::from_secs(u64::from(min_age_secs)) {
                return Err(format!("`{dir}` is younger than the {min_age_secs} s grace period"));
            }
        }
        self.remove_gate(work).await?;
        Ok(json!({"cleaned": true, "existed": true}))
    }

    /// [`remove_gate_checkout`] of `work`.
    async fn remove_gate(&self, work: PathBuf) -> Result<(), String> {
        let (workspace, git_dirs) = (plain(&self.workspace), plain(&self.git_dirs));
        // Ends with this call, whatever ends it: the folder can be a new checkout's by then.
        let ended = CancellationToken::new();
        let _ends = ended.clone().drop_guard();
        tokio::task::spawn_blocking(move || remove_gate_checkout(&workspace, &git_dirs, &work, &ended))
            .await
            .map_err(|e| e.to_string())?
    }

    /// Removes what the worker has of a deleted project (see [`Action::Forget`]).
    async fn forget(&self, project: Option<&str>, agents: Option<&str>, ctx: &ToolCtx) -> Result<Value, String> {
        let mut dirs: Vec<String> = Vec::new();
        if let Some(project) = project {
            if !valid_project(project) {
                return Err(format!("`{project}` is not a project name"));
            }
            dirs.extend(PROJECT_ROOTS.iter().map(|root| format!("{root}/{project}")));
        }
        let (workspace, git_dirs) = (plain(&self.workspace), plain(&self.git_dirs));
        let mut names = std::collections::BTreeSet::new();
        if let Some(prefix) = agents {
            if !(prefix.is_empty() || prefix.strip_suffix('_').is_some_and(|p| valid_agent_name(p) && !p.contains('_')))
            {
                return Err(format!("`{prefix}` does not go before the names of a project's agents"));
            }
            for root in [workspace.join("agents"), git_dirs.join("agents")] {
                let Ok(mut entries) = tokio::fs::read_dir(root).await else { continue };
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let Ok(name) = entry.file_name().into_string() else { continue };
                    let plainly = name.strip_prefix(prefix).is_some_and(|n| !n.is_empty() && !n.contains('_'));
                    if plainly && valid_agent_name(&name) {
                        names.insert(name);
                    }
                }
            }
        }
        dirs.extend(names.iter().map(|agent| format!("agents/{agent}")));
        for dir in &dirs {
            check_no_links(&workspace, Path::new(dir))?;
            if ctx.live_overlaps(dir) {
                return Err(format!("`{dir}` is in use by a running call"));
            }
        }
        // Ends with this call, whatever ends it.
        let ended = CancellationToken::new();
        let _ends = ended.clone().drop_guard();
        let names = tokio::task::spawn_blocking(move || {
            for dir in dirs {
                remove_gate_checkout(&workspace, &git_dirs, &workspace.join(dir), &ended)?;
            }
            for git in names.iter().map(|agent| git_dirs.join("agents").join(agent)) {
                if ended.is_cancelled() {
                    return Err("the call ended".to_owned());
                }
                remove_entry_sync(&git).map_err(|e| format!("cannot remove {}: {e}", git.display()))?;
            }
            Ok(names)
        })
        .await
        .map_err(|e| e.to_string())??;
        if let Some(project) = project {
            self.stores.forget(project).await?;
        }
        Ok(json!({"agents": names}))
    }

    /// The operator `sweep_gates` action: walks the gate roots like
    /// [`sweep_gate_dirs`](Self::sweep_gate_dirs) and applies the guarded
    /// [`clean_gate`](Self::clean_gate) to every old checkout, skipping directories a running
    /// call uses. Returns counts and a bounded list of errors.
    async fn sweep_gates(&self, min_age_secs: u32, ctx: &ToolCtx) -> Value {
        let workspace = plain(&self.workspace);
        let roots: [(&str, usize); 7] = [
            ("gate-attempts", 2),
            ("gate-batches", 2),
            ("gate-main", 2),
            ("gate-audit", 2),
            ("gate-test", 2),
            ("gate-baselines", 2),
            ("preflight", 3),
        ];
        let (mut cleaned, mut skipped, mut failed) = (0u32, 0u32, 0u32);
        let mut errors: Vec<String> = Vec::new();
        for (root_name, depth) in roots {
            let root = workspace.join(root_name);
            let Ok(entries) = std::fs::read_dir(&root) else { continue };
            let mut stack: Vec<(PathBuf, usize)> = entries.filter_map(Result::ok).map(|e| (e.path(), 1usize)).collect();
            while let Some((path, level)) = stack.pop() {
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                if level < depth {
                    if let Ok(children) = std::fs::read_dir(&path) {
                        for child in children.filter_map(Result::ok) {
                            stack.push((child.path(), level + 1));
                        }
                    }
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&workspace) else { continue };
                if gate_clean_shape(rel).is_err() {
                    continue;
                }
                let dir = rel.to_string_lossy().replace('\\', "/");
                if ctx.live_overlaps(&dir) {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
                match self.clean_gate(&dir, min_age_secs, ctx).await {
                    Ok(v) if v.get("cleaned").and_then(Value::as_bool) == Some(true) => {
                        cleaned = cleaned.saturating_add(1);
                    }
                    Ok(_) => {}
                    Err(e) if e.contains("grace period") => skipped = skipped.saturating_add(1),
                    Err(e) => {
                        failed = failed.saturating_add(1);
                        if errors.len() < 20 {
                            errors.push(format!("{dir}: {e}"));
                        }
                    }
                }
            }
        }
        json!({"cleaned": cleaned, "skipped": skipped, "failed": failed, "errors": errors})
    }

    /// Removes gate attempt/batch/settle/audit/test/preflight checkout directories older than
    /// `max_age` and their git directories. Never touches the legacy `gate/<project>` checkout.
    ///
    /// Deliberately **not** wired to run at worker startup: a worker cannot tell an orphaned
    /// directory from an attempt the controller still has active (a long check can outlive any
    /// age bound), and deleting an active attempt's checkout would break its next round. The
    /// controller owns the state-driven cleanup (`clean_gate` after a grace; it drains terminal
    /// rows across runs and once more when a run settles), and an operator can run the guarded
    /// [`sweep_gates`](Self::sweep_gates) repo action (through `andaime exec <worker> repo
    /// '{"action":"sweep_gates","min_age_secs":...}'` or `POST /api/workers/<id>/exec`) or a
    /// single `clean_gate`.
    #[must_use]
    pub fn sweep_gate_dirs(&self, max_age: std::time::Duration) -> usize {
        let workspace = plain(&self.workspace);
        let git_dirs_root = plain(&self.git_dirs);
        let roots: [(&str, usize); 7] = [
            ("gate-attempts", 2),
            ("gate-batches", 2),
            ("gate-main", 2),
            ("gate-audit", 2),
            ("gate-test", 2),
            ("gate-baselines", 2),
            ("preflight", 3),
        ];
        let now = std::time::SystemTime::now();
        let mut removed = 0;
        for (root_name, depth) in roots {
            let root = workspace.join(root_name);
            let Ok(entries) = std::fs::read_dir(&root) else { continue };
            let mut stack: Vec<(PathBuf, usize)> = entries.filter_map(Result::ok).map(|e| (e.path(), 1usize)).collect();
            while let Some((path, level)) = stack.pop() {
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                if level < depth {
                    if let Ok(children) = std::fs::read_dir(&path) {
                        for child in children.filter_map(Result::ok) {
                            stack.push((child.path(), level + 1));
                        }
                    }
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&workspace) else { continue };
                if gate_clean_shape(rel).is_err() {
                    continue;
                }
                let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|a| a >= max_age);
                if !old {
                    continue;
                }
                let mut dirs = Vec::new();
                collect_dirs_sync(&path, &mut dirs);
                for d in &dirs {
                    let git = git_dir_for_sync(&workspace, &git_dirs_root, d);
                    if git.starts_with(&git_dirs_root) && !git.starts_with(git_dirs_root.join("agents")) {
                        let _ = remove_entry_sync(&git);
                    }
                }
                if remove_entry_sync(&path).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    }

    /// Where `work` is parked while a repo call holds it (Linux); nowhere else.
    fn held_path(&self, work: &Path) -> PathBuf {
        plain(&self.workspace).join(hold::HELD).join(work_tree_hash(work))
    }

    /// Moves back every checkout left held in the workspace, then reports whether `dir` exists
    /// now (and whether it is still held). Never creates or removes anything.
    async fn recover_checkout(&self, dir: &str, ctx: &ToolCtx) -> Result<Value, String> {
        let rel = relative_dir(dir)?;
        let workspace = plain(&self.workspace);
        let work = workspace.join(rel);
        let real = ctx.guard.resolve(&ctx.cwd, dir).map_err(|e| format!("`{dir}` cannot be used: {e}"))?;
        if plain(&real) != work {
            return Err(format!(
                "`{dir}` must be a real folder in the workspace, not a link (it leads to {})",
                real.display()
            ));
        }
        check_no_links(&workspace, rel)?;
        let restored = hold::restore_stranded(&self.workspace).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not restore held checkouts");
            0
        });
        let exists = tokio::fs::symlink_metadata(&work).await.is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        Ok(json!({
            "dir": dir, "restored": restored, "exists": exists,
            "held": self.held_path(&work).exists(),
        }))
    }

    /// Workspace, agent and read-only master checkout health, without deleting anything:
    /// restores stranded held checkouts, counts what is still held, checks every agent
    /// checkout's work tree and git-directory layout (including reflogs, HEAD and object/ref
    /// folders), checks the controller-owned `masters/<project>/<name>` read checkouts, and
    /// reports free disk and the commands the worker's environment offers. The workspace path
    /// itself is not disclosed.
    ///
    /// It reads many folders and starts a dozen programs, half a second or more in all, so it
    /// runs on a blocking thread: the runtime goes on with the other calls and the heartbeat.
    async fn doctor(&self) -> Value {
        let (workspace, git_dirs) = (plain(&self.workspace), self.git_dirs.clone());
        tokio::task::spawn_blocking(move || Self::doctor_report(&workspace, &git_dirs)).await.unwrap_or_else(|e| {
            json!({
                "workspace": false, "ok": false, "problem_count": 1,
                "problems": [format!("the doctor did not finish: {e}")],
            })
        })
    }

    fn doctor_report(workspace: &Path, git_dirs: &Path) -> Value {
        let restored = hold::restore_stranded(workspace).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not restore held checkouts");
            0
        });
        let mut held = 0u32;
        let held_dir = workspace.join(hold::HELD);
        if let Ok(entries) = std::fs::read_dir(&held_dir) {
            for entry in entries.filter_map(Result::ok) {
                let name = entry.file_name();
                let text = name.to_string_lossy();
                if !text.ends_with(".path")
                    && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    && text.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    held = held.saturating_add(1);
                }
            }
        }
        let (mut checkouts, mut healthy) = (0u32, 0u32);
        let mut problems: Vec<String> = Vec::new();
        let mut problem_count = 0u32;
        let mut problem = |text: String| {
            problem_count = problem_count.saturating_add(1);
            if problems.len() < 20 {
                problems.push(text);
            }
        };
        let agents_root = workspace.join("agents");
        if let Ok(agents) = std::fs::read_dir(&agents_root) {
            for agent in agents.filter_map(Result::ok) {
                let Ok(meta) = std::fs::symlink_metadata(agent.path()) else { continue };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                let Some(agent_name) = agent.file_name().to_str().map(str::to_owned) else { continue };
                if !valid_agent_name(&agent_name) {
                    continue;
                }
                let Ok(tasks) = std::fs::read_dir(agent.path()) else { continue };
                for task in tasks.filter_map(Result::ok) {
                    let Ok(meta) = std::fs::symlink_metadata(task.path()) else { continue };
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        continue;
                    }
                    let Some(task_name) = task.file_name().to_str().map(str::to_owned) else { continue };
                    let rel = format!("agents/{agent_name}/{task_name}");
                    if agent_clean_shape(Path::new(&rel)).is_err() {
                        continue;
                    }
                    checkouts = checkouts.saturating_add(1);
                    let git = git_dir_for_sync(workspace, git_dirs, &task.path());
                    let why = if let Err(e) = std::fs::read_dir(task.path()) {
                        format!("the work tree cannot be read: {e}")
                    } else if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    {
                        "no usable git directory".to_owned()
                    } else {
                        match git_dir_layout(&git) {
                            Ok(()) => {
                                healthy = healthy.saturating_add(1);
                                continue;
                            }
                            Err(e) => e,
                        }
                    };
                    problem(format!("{rel}: {why}"));
                }
            }
        }
        // Controller-owned read-only checkouts of main: `masters/<project>/<name>`.
        let (mut masters, mut masters_healthy) = (0u32, 0u32);
        let masters_root = workspace.join("masters");
        if let Some(entries) = read_dir_no_links(&masters_root) {
            for (path, project, name) in entries {
                if !valid_project(&project) || !valid_project(&name) {
                    continue;
                }
                let rel = format!("masters/{project}/{name}");
                masters = masters.saturating_add(1);
                let git = git_dir_for_sync(workspace, git_dirs, &path);
                let why = if let Err(e) = std::fs::read_dir(&path) {
                    format!("the work tree cannot be read: {e}")
                } else if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
                    "no usable git directory".to_owned()
                } else {
                    match git_dir_layout(&git) {
                        Ok(()) => {
                            masters_healthy = masters_healthy.saturating_add(1);
                            continue;
                        }
                        Err(e) => e,
                    }
                };
                problem(format!("{rel}: {why}"));
            }
        }
        let workspace_ok = workspace.is_dir() && std::fs::read_dir(workspace).is_ok();
        if !workspace_ok {
            problem("the workspace is missing or unreadable".to_owned());
        }
        json!({
            "workspace": workspace_ok,
            "restored": restored,
            "held": held,
            "checkouts": checkouts,
            "healthy": healthy,
            "masters": masters,
            "masters_healthy": masters_healthy,
            "problem_count": problem_count,
            "ok": workspace_ok && problem_count == 0,
            "problems": problems,
            "free_disk_mb": free_disk_mb(workspace),
            "toolchain": toolchain_report(),
        })
    }

    /// The guarded `repair_workspace` action: reads every agent and read-only master checkout
    /// (never following links), moves a corrupt or unreadable agent checkout aside into
    /// `.andaime-quarantine/<stamp>/<rel>` with a manifest instead of deleting it, removes
    /// unusable controller-owned read-only `masters/<project>/<name>` checkouts, and returns a
    /// fresh doctor report. It never touches a checkout a running call uses, and never deletes
    /// agent work.
    async fn repair_workspace(&self, ctx: &ToolCtx) -> Value {
        let workspace = plain(&self.workspace);
        let stamp = format!(
            "{}-{:016x}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()),
            rand::random::<u64>()
        );
        let quarantine = workspace.join(".andaime-quarantine").join(&stamp);
        let restored = hold::restore_stranded(&self.workspace).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not restore held checkouts");
            0
        });
        let (mut quarantined, mut masters_removed, mut skipped) = (0u32, 0u32, 0u32);
        let mut errors: Vec<String> = Vec::new();
        let mut error = |text: String| {
            if errors.len() < 20 {
                errors.push(text);
            }
        };
        let git_dirs_root = plain(&self.git_dirs);
        let agents_root = workspace.join("agents");
        if let Ok(agents) = std::fs::read_dir(&agents_root) {
            for agent in agents.filter_map(Result::ok) {
                let Ok(meta) = std::fs::symlink_metadata(agent.path()) else { continue };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                let Some(agent_name) = agent.file_name().to_str().map(str::to_owned) else { continue };
                if !valid_agent_name(&agent_name) {
                    continue;
                }
                let Ok(tasks) = std::fs::read_dir(agent.path()) else { continue };
                for task in tasks.filter_map(Result::ok) {
                    let Ok(meta) = std::fs::symlink_metadata(task.path()) else { continue };
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        continue;
                    }
                    let Some(task_name) = task.file_name().to_str().map(str::to_owned) else { continue };
                    let rel = format!("agents/{agent_name}/{task_name}");
                    if agent_clean_shape(Path::new(&rel)).is_err() {
                        continue;
                    }
                    if ctx.live_overlaps(&rel) {
                        skipped = skipped.saturating_add(1);
                        continue;
                    }
                    let work = task.path();
                    let git = self.git_dir_for(&work);
                    let why = if let Err(e) = std::fs::read_dir(&work) {
                        format!("the work tree cannot be read: {e}")
                    } else if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    {
                        "no usable git directory".to_owned()
                    } else {
                        match git_dir_layout(&git) {
                            Ok(()) => continue,
                            Err(e) => e,
                        }
                    };
                    // Move the work tree (never a link: shapes and no-links checks above, and
                    // `rename` does not follow its leaf) into the quarantine folder. Nothing is
                    // deleted: the manifest keeps where it came from and where its git dir is.
                    let dest = quarantine.join(&rel);
                    if let Err(e) = std::fs::create_dir_all(dest.parent().unwrap_or(&quarantine)) {
                        error(format!("{rel}: cannot make the quarantine folder: {e}"));
                        continue;
                    }
                    let manifest = json!({
                        "original": rel,
                        "git_dir": arg(&git),
                        "reason": why,
                        "at_ms": std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_millis()),
                    });
                    if let Err(e) = std::fs::rename(&work, &dest) {
                        error(format!("{rel}: cannot quarantine the checkout: {e}"));
                        continue;
                    }
                    let manifest_path = quarantine.join(format!("{rel}.manifest.json"));
                    if let Some(parent) = manifest_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(e) = std::fs::write(&manifest_path, manifest.to_string()) {
                        error(format!("{rel}: cannot write the quarantine manifest: {e}"));
                    }
                    // Keep the git directory with the quarantined work tree when it can be
                    // moved; if not, it stays where it is and the manifest names it.
                    let q_git = quarantine
                        .join("git-dirs")
                        .join(git.file_name().map_or_else(|| "checkout.git".into(), std::ffi::OsString::from));
                    if plain(&git).starts_with(&git_dirs_root)
                        && std::fs::create_dir_all(quarantine.join("git-dirs")).is_ok()
                        && std::fs::rename(&git, &q_git).is_err()
                    {
                        tracing::debug!(path = %git.display(), "left a quarantined checkout's git directory in place");
                    }
                    quarantined = quarantined.saturating_add(1);
                }
            }
        }
        // Controller-owned read-only checkouts: an unusable one is removed and rebuilt by the
        // next read preparation.
        let masters_root = workspace.join("masters");
        if let Some(entries) = read_dir_no_links(&masters_root) {
            for (path, project, name) in entries {
                if !valid_project(&project) || !valid_project(&name) {
                    continue;
                }
                let rel = format!("masters/{project}/{name}");
                if ctx.live_overlaps(&rel) {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
                let git = self.git_dir_for(&path);
                let usable = std::fs::read_dir(&path).is_ok()
                    && std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    && git_dir_layout(&git).is_ok();
                if usable {
                    continue;
                }
                if let Err(e) = remove_entry(&path).await {
                    error(format!("{rel}: cannot remove the unusable read-only checkout: {e}"));
                    continue;
                }
                if plain(&git).starts_with(&git_dirs_root)
                    && !plain(&git).starts_with(git_dirs_root.join("agents"))
                    && remove_entry(&git).await.is_err()
                {
                    error(format!("{rel}: cannot remove its git directory"));
                }
                masters_removed = masters_removed.saturating_add(1);
            }
        }
        json!({
            "restored": restored,
            "quarantined": quarantined,
            "masters_removed": masters_removed,
            "skipped": skipped,
            "errors": errors,
            "doctor": self.doctor().await,
        })
    }
}

/// Every `<project>/<name>` folder two levels under `root`, never following a link. A missing or
/// unreadable root is simply empty.
fn read_dir_no_links(root: &Path) -> Option<Vec<(PathBuf, String, String)>> {
    let root_meta = std::fs::symlink_metadata(root).ok()?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return None;
    }
    let mut out = Vec::new();
    let projects = std::fs::read_dir(root).ok()?;
    for project in projects.filter_map(Result::ok) {
        let Ok(meta) = std::fs::symlink_metadata(project.path()) else { continue };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Some(project_name) = project.file_name().to_str().map(str::to_owned) else { continue };
        let Ok(children) = std::fs::read_dir(project.path()) else { continue };
        for child in children.filter_map(Result::ok) {
            let Ok(meta) = std::fs::symlink_metadata(child.path()) else { continue };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let Some(name) = child.file_name().to_str().map(str::to_owned) else { continue };
            out.push((child.path(), project_name.clone(), name));
        }
    }
    Some(out)
}

/// Takes away the locks a git that was killed left in the git directory `git`, which no other call
/// uses now. Those of single branches stay: git says their name, and only that branch waits.
fn clear_left_locks(git: &Path) -> Result<(), String> {
    for name in ["index.lock", "HEAD.lock", "config.lock", "packed-refs.lock", "shallow.lock"] {
        match std::fs::remove_file(git.join(name)) {
            Ok(()) => tracing::info!(git = %git.display(), lock = name, "a lock that a stopped git left is gone"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("the lock `{name}` that a stopped git left cannot be removed: {e}")),
        }
    }
    Ok(())
}

/// The structural contract of a worker-owned git directory, without running git: a real folder
/// containing a readable `HEAD` (a ref or a commit id), a readable `config` file, readable
/// `objects` and `refs` folders, and well-formed reflogs when present. Corruption such as a
/// directory where `logs/HEAD` belongs, a truncated or unreadable `HEAD`, or missing `objects`
/// is refused here before git prints a raw error.
fn git_dir_layout(git: &Path) -> Result<(), String> {
    let bad = |what: &str| format!("the git directory has {what}, which the worker cannot use");
    let meta = std::fs::symlink_metadata(git).map_err(|e| bad(&format!("no readable folder ({e})")))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(bad("no real folder"));
    }
    for name in ["objects", "refs"] {
        let path = git.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(bad(&format!("a link at `{name}`")));
                }
                if !meta.is_dir() {
                    return Err(bad(&format!("the wrong entry at `{name}` (a file where a folder belongs)")));
                }
                if let Err(e) = std::fs::read_dir(&path) {
                    return Err(bad(&format!("an unreadable `{name}` folder ({e})")));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(bad(&format!("no `{name}` folder")));
            }
            Err(e) => return Err(bad(&format!("an unreadable `{name}` ({e})"))),
        }
    }
    let logs = git.join("logs");
    match std::fs::symlink_metadata(&logs) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(bad("a broken reflog folder (`logs` is not a folder)"));
        }
        Ok(_) => {
            if let Err(e) = std::fs::read_dir(&logs) {
                return Err(bad(&format!("an unreadable `logs` folder ({e})")));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable `logs` folder ({e})"))),
    }
    let logs_head = git.join("logs").join("HEAD");
    match std::fs::symlink_metadata(&logs_head) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(bad("a broken reflog (`logs/HEAD` is not a readable file)"));
            }
            std::fs::metadata(&logs_head).map_err(|e| bad(&format!("an unreadable reflog ({e})")))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable reflog ({e})"))),
    }
    let logs_refs = git.join("logs").join("refs");
    match std::fs::symlink_metadata(&logs_refs) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(bad("a broken reflog folder (`logs/refs` is not a folder)"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable reflog folder ({e})"))),
        _ => {}
    }
    let head = git.join("HEAD");
    match std::fs::symlink_metadata(&head) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(_) => return Err(bad("a broken `HEAD` (not a file)")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(bad("no `HEAD` file")),
        Err(e) => return Err(bad(&format!("an unreadable `HEAD` ({e})"))),
    }
    let text = std::fs::read_to_string(&head).map_err(|e| bad(&format!("an unreadable `HEAD` ({e})")))?;
    let head = text.trim();
    let ref_ok = head.starts_with("ref: ") && head.len() > 5;
    let sha_ok = matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit());
    if !ref_ok && !sha_ok {
        return Err(bad("a corrupt `HEAD`"));
    }
    let config = git.join("config");
    match std::fs::symlink_metadata(&config) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            std::fs::read_to_string(&config).map_err(|e| bad(&format!("an unreadable `config` ({e})")))?;
        }
        Ok(_) => return Err(bad("a broken `config` (not a file)")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(bad("no `config` file")),
        Err(e) => return Err(bad(&format!("an unreadable `config` ({e})"))),
    }
    let index = git.join("index");
    match std::fs::symlink_metadata(&index) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(bad("a broken index (not a file)"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable index ({e})"))),
        _ => {}
    }
    Ok(())
}

/// Free space in MiB where `path` lives (0 where it cannot be measured).
#[cfg(unix)]
fn free_disk_mb(path: &Path) -> u64 {
    match nix::sys::statvfs::statvfs(path) {
        #[allow(clippy::useless_conversion, reason = "both are u64 on Linux, and narrower elsewhere")]
        Ok(st) => u64::from(st.blocks_available()).saturating_mul(u64::from(st.fragment_size())) / (1024 * 1024),
        Err(_) => 0,
    }
}

#[cfg(not(unix))]
fn free_disk_mb(_path: &Path) -> u64 {
    0
}

/// The commands a generic worker base environment is expected to provide, and the argument that
/// reports each one's version without touching a project.
const TOOLCHAIN_PROBES: &[(&str, &[&str])] = &[
    ("git", &["--version"]),
    ("bash", &["--version"]),
    ("sh", &["-c", "exit 0"]),
    ("python", &["--version"]),
    ("python3", &["--version"]),
    ("pytest", &["--version"]),
    ("node", &["--version"]),
    ("npm", &["--version"]),
    ("cargo", &["--version"]),
    ("go", &["version"]),
    ("make", &["--version"]),
    ("cc", &["--version"]),
];

/// What commands this worker's environment currently offers, for the doctor report and
/// controller-side environment preflight.
fn toolchain_report() -> Value {
    let mut tools = serde_json::Map::new();
    for (name, args) in TOOLCHAIN_PROBES {
        let output = std::process::Command::new(name)
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        let mut entry = serde_json::Map::new();
        match output {
            Ok(out) => {
                entry.insert("present".into(), Value::Bool(true));
                let text = if out.stdout.is_empty() { out.stderr } else { out.stdout };
                let version = String::from_utf8_lossy(&text);
                let line = version.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
                if !line.is_empty() {
                    entry.insert("version".into(), Value::String(cut(line, 80).to_owned()));
                }
            }
            Err(_) => {
                entry.insert("present".into(), Value::Bool(false));
            }
        }
        tools.insert((*name).to_owned(), Value::Object(entry));
    }
    Value::Object(tools)
}

/// Whether a repo error is a worker/repository fault the controller should record against the
/// worker (instead of blaming the task or the model). Kept in step with the controller's
/// compatibility classifier.
fn is_worker_fault(code: &str) -> bool {
    matches!(code, "git_unreadable" | "git_config_refused" | "fs_full" | "permission_denied" | "io_error")
}

/// The typed code for a repo error message. Text classification is used for workers that do not
/// send the structured metadata the controller prefers.
fn classify_repo_error(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("no space left")
        || lower.contains("disk full")
        || lower.contains("enospc")
        || lower.contains("not enough space")
    {
        return "fs_full";
    }
    if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("operation not permitted")
    {
        return "permission_denied";
    }
    if lower.contains("which the worker never writes") || lower.contains("is a link") {
        return "git_config_refused";
    }
    if lower.contains("git directory")
        || lower.contains("broken reflog")
        || lower.contains("corrupt `head`")
        || lower.contains("unreadable")
        || lower.contains("is not a directory")
        || lower.contains("cannot read")
        || lower.contains("cannot list")
    {
        return "git_unreadable";
    }
    if lower.contains("not a checkout on this worker") || lower.contains("has no git directory") {
        return "checkout_missing";
    }
    if lower.contains("bad repo input")
        || lower.contains("is not a project name")
        || lower.contains("must be a relative folder")
        || lower.contains("is not a read-only checkout")
        || lower.contains("is not a commit")
        || lower.contains("not a commit")
    {
        return "bad_input";
    }
    if lower.contains("conflict marker") {
        return "conflict_marker";
    }
    if lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || lower.contains("rejected")
        || lower.contains("push failed")
    {
        return "push_rejected";
    }
    if lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("publickey")
    {
        return "push_auth";
    }
    if lower.contains("not contained in its pushed branch") {
        return "unpushed";
    }
    // The way to the controller failed, not this worker: never a worker fault.
    if [
        "connection reset",
        "connection refused",
        "timed out",
        "unable to access",
        "failed to connect",
        "couldn't connect",
        "could not resolve host",
        "cannot resolve",
    ]
    .iter()
    .any(|text| lower.contains(text))
    {
        return "network_error";
    }
    if lower.contains("cannot create")
        || lower.contains("cannot write")
        || lower.contains("cannot remove")
        || lower.contains("cannot move")
        || lower.contains("io error")
    {
        return "io_error";
    }
    "repo_failed"
}

/// A repo error as the controller sees it: the human message plus typed metadata when the worker
/// knows the cause.
fn repo_error(message: &str) -> ToolOutput {
    let code = classify_repo_error(message);
    ToolOutput::error(format!("Error: {message}"))
        .with_metadata(json!({"code": code, "worker_fault": is_worker_fault(code)}))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Checkout {
        project: String,
        dir: String,
        branch: String,
        base: String,
    },
    Commit {
        dir: String,
        branch: String,
        message: String,
        #[serde(default)]
        author: String,
    },
    Sync {
        dir: String,
        base: String,
    },
    Merge {
        project: String,
        dir: String,
        branch: String,
        into: String,
        gate_branch: String,
        message: String,
    },
    Diff {
        dir: String,
        base: String,
        head: String,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    /// Materialize an exact commit in a clean checkout: a throwaway directory of its own, never
    /// the agent's worktree. Used by the gate's audit checkout (and later preflight).
    CheckoutCommit {
        project: String,
        dir: String,
        commit: String,
    },
    /// Prove an existing checkout is at a commit/tree and report whether it is clean. Never
    /// creates the checkout. A dirty checkout is reported (`clean: false`), not an error.
    VerifyCheckout {
        dir: String,
        #[serde(default)]
        commit: Option<String>,
        #[serde(default)]
        tree: Option<String>,
    },
    /// Remove an old gate checkout tree and its git directory, after a grace age and only when no
    /// running call on this worker uses it. Only the gate roots are accepted.
    CleanGate {
        dir: String,
        #[serde(default = "default_gate_clean_age")]
        min_age_secs: u32,
    },
    /// Report the state of one checkout (without creating it): whether the tree and git directory
    /// exist, whether the tree is held in `.andaime-held`, its head, branch and cleanliness.
    CheckoutStatus {
        dir: String,
    },
    /// Move back every checkout left held in the workspace, then report whether `dir` exists.
    RecoverCheckout {
        dir: String,
    },
    /// Guarded removal of one agent checkout (`agents/<agent>/<task>`) and its git directory:
    /// refused while a call uses it, if the tree is dirty, or if its head is not contained in its
    /// pushed branch or main. Never destructive to unmerged work.
    CleanCheckout {
        dir: String,
        #[serde(default = "default_gate_clean_age")]
        min_age_secs: u32,
    },
    /// Names the checkouts of tasks this worker keeps, by agent: those nobody changed for
    /// `min_age_secs` and no running call uses. The controller knows which of the tasks are over.
    /// It asks regularly, so the stores of projects nobody works on go then, too.
    TaskCheckouts {
        #[serde(default)]
        min_age_secs: u32,
    },
    /// Gives back the room of checkouts whose tasks are over: each goes as with `clean_checkout`,
    /// and one with work that is nowhere else loses only what the project ignores (installed
    /// packages, builds, caches). Ends after [`TIDY_TIME`]; those it did not come to are not named.
    TidyCheckouts {
        dirs: Vec<String>,
        #[serde(default = "default_gate_clean_age")]
        min_age_secs: u32,
    },
    /// Removes everything this worker has of a project that was deleted, pushed or not: its agents'
    /// folders, the checkouts its checks and readers had, and its store. `agents` is what goes before
    /// the names of its agents, empty for the plain ones; without it, it never had any. Without
    /// `project` a new one has the name by now, and only the agents' folders go. Nothing goes while a
    /// call works in one of them. The answer names the agents, whose containers the controller removes.
    Forget {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        agents: Option<String>,
    },
    /// Report workspace and agent checkout health, moving back stranded held checkouts first.
    Doctor,
    /// Read-only checkout sync: materialize `commit` in the controller-owned read-only path
    /// `masters/<project>/<name>`, force-resetting dirty work and rebuilding an unusable git
    /// directory, then verify it is clean at that commit. Refuses any other path shape.
    SyncReadonly {
        project: String,
        dir: String,
        commit: String,
    },
    /// Repair the worker's workspace without deleting agent work: corrupt/unreadable agent
    /// checkouts are moved into `.andaime-quarantine/` with a manifest, unusable controller-owned
    /// read-only `masters/<project>/<name>` checkouts are removed, and a fresh doctor report is
    /// returned.
    RepairWorkspace,
    /// Operator sweep: remove every old gate/preflight checkout under the gate roots through the
    /// same guards as `clean_gate`, skipping directories a running call uses.
    SweepGates {
        #[serde(default = "default_gate_sweep_age")]
        min_age_secs: u32,
    },
}

fn default_gate_clean_age() -> u32 {
    60
}

fn default_gate_sweep_age() -> u32 {
    86_400
}

#[async_trait]
impl Tool for RepoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "repo".into(),
            description: "Internal: the controller's git operations on this worker. Not offered to models.".into(),
            parameters: json!({"type": "object", "properties": {"action": {"type": "string"}}, "required": ["action"]}),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let action: Action = match serde_json::from_value(input) {
            Ok(a) => a,
            Err(e) => return repo_error(&format!("bad repo input: {e}")),
        };
        let result: Result<Value, String> = match action {
            Action::CleanGate { dir, min_age_secs } => self.clean_gate(&dir, min_age_secs, ctx).await,
            Action::SweepGates { min_age_secs } => Ok(self.sweep_gates(min_age_secs, ctx).await),
            Action::Forget { project, agents } => self.forget(project.as_deref(), agents.as_deref(), ctx).await,
            Action::RecoverCheckout { dir } => self.recover_checkout(&dir, ctx).await,
            Action::Doctor => Ok(self.doctor().await),
            Action::RepairWorkspace => Ok(self.repair_workspace(ctx).await),
            other => match Git::new(self, ctx).await {
                Ok(git) => match other {
                    Action::Checkout { project, dir, branch, base } => {
                        git.checkout(&project, &dir, &branch, &base).await
                    }
                    Action::Commit { dir, branch, message, author } => {
                        git.commit(&dir, &branch, &message, &author).await
                    }
                    Action::Sync { dir, base } => git.sync(&dir, &base).await,
                    Action::Merge { project, dir, branch, into, gate_branch, message } => {
                        git.merge(&project, &dir, &branch, &into, &gate_branch, &message).await
                    }
                    Action::Diff { dir, base, head, max_bytes } => git.diff(&dir, &base, &head, max_bytes).await,
                    Action::CheckoutCommit { project, dir, commit } => {
                        git.checkout_commit(&project, &dir, &commit).await
                    }
                    Action::VerifyCheckout { dir, commit, tree } => {
                        git.verify_checkout(&dir, commit.as_deref(), tree.as_deref()).await
                    }
                    Action::CheckoutStatus { dir } => git.checkout_status(&dir).await,
                    Action::CleanCheckout { dir, min_age_secs } => git.clean_checkout(&dir, min_age_secs, ctx).await,
                    Action::TaskCheckouts { min_age_secs } => Ok(git.task_checkouts(min_age_secs, ctx).await),
                    Action::TidyCheckouts { dirs, min_age_secs } => {
                        Ok(git.tidy_checkouts(&dirs, min_age_secs, ctx).await)
                    }
                    Action::SyncReadonly { project, dir, commit } => git.sync_readonly(&project, &dir, &commit).await,
                    Action::RecoverCheckout { .. }
                    | Action::Doctor
                    | Action::RepairWorkspace
                    | Action::CleanGate { .. }
                    | Action::Forget { .. }
                    | Action::SweepGates { .. } => Err("the action does not need a repository".into()),
                },
                Err(e) => Err(e),
            },
        };
        match result {
            Ok(v) => ToolOutput::ok(v.to_string()),
            Err(e) => repo_error(&e),
        }
    }
}

/// A branch name the repo tool accepts: `main`, or `task/<id>` and `gate/<id>`.
fn valid_branch(b: &str) -> bool {
    if b == "main" {
        return true;
    }
    let id = b.strip_prefix("task/").or_else(|| b.strip_prefix("gate/"));
    id.is_some_and(|id| {
        (1..=96).contains(&id.len())
            && !id.starts_with(['.', '-'])
            && !id.contains("..")
            && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    })
}

fn valid_project(p: &str) -> bool {
    (1..=64).contains(&p.len())
        && !p.starts_with('.')
        && p.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// A folder below the workspace: relative, plain parts only.
fn relative_dir(dir: &str) -> Result<&Path, String> {
    let p = Path::new(dir);
    let plain = !dir.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)));
    if plain { Ok(p) } else { Err(format!("`{dir}` must be a relative folder without `..`")) }
}

/// Whether `rel` is one of the gate checkout paths `clean_gate` may remove: the new roots (with
/// one folder under the project, or one under the task for preflight) and exactly the legacy
/// `gate/<project>`. Everything else (`gate` itself, `gate-attempts` itself, other roots, deeper
/// nesting) is refused.
fn gate_clean_shape(rel: &Path) -> Result<(), String> {
    let parts: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or_default()).collect();
    let allowed = match parts.as_slice() {
        ["gate", project] => valid_project(project),
        [root, project, one]
            if matches!(
                *root,
                "gate-attempts" | "gate-batches" | "gate-main" | "gate-audit" | "gate-test" | "gate-baselines"
            ) =>
        {
            valid_project(project) && !one.is_empty() && !one.ends_with(".git")
        }
        ["preflight", project, task, one] => {
            valid_project(project) && !task.is_empty() && !one.is_empty() && !one.ends_with(".git")
        }
        _ => false,
    };
    if allowed { Ok(()) } else { Err(format!("`{}` is not a gate checkout path Andaime cleans", rel.display())) }
}

/// The folders of the workspace that hold a project's checkouts under its name, but for its agents'.
const PROJECT_ROOTS: [&str; 9] = [
    "gate",
    "gate-attempts",
    "gate-batches",
    "gate-main",
    "gate-audit",
    "gate-test",
    "gate-baselines",
    "preflight",
    "masters",
];

/// An agent name the agent-checkout cleanup accepts: one plain part, no dot prefix, no `.git`
/// suffix and only letters, digits, `.`, `_` and `-`.
fn valid_agent_name(agent: &str) -> bool {
    (1..=64).contains(&agent.len())
        && !agent.starts_with('.')
        && !agent.to_ascii_lowercase().ends_with(".git")
        && agent.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// How long one call gives back room; the controller asks again for the rest.
const TIDY_TIME: Duration = Duration::from_secs(40);

/// Why an agent's checkout is not removed.
enum Kept {
    /// It holds work that is nowhere else.
    Work(String),
    /// A guard refused it, or it could not be read.
    Guarded(String),
}

impl From<String> for Kept {
    fn from(why: String) -> Self {
        Self::Guarded(why)
    }
}

/// Whether `rel` is one of the agent checkout paths the guarded cleanup may remove:
/// `agents/<agent>/<task>` exactly (nothing deeper, nothing under the gate roots).
fn agent_clean_shape(rel: &Path) -> Result<(), String> {
    let parts: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or_default()).collect();
    let allowed = match parts.as_slice() {
        ["agents", agent, task] => {
            valid_agent_name(agent) && !task.is_empty() && !task.to_ascii_lowercase().ends_with(".git")
        }
        _ => false,
    };
    if allowed { Ok(()) } else { Err(format!("`{}` is not an agent checkout path Andaime cleans", rel.display())) }
}

/// Whether `rel` is a controller-owned read-only checkout the guarded `sync_readonly` may
/// reset and rebuild: exactly `masters/<project>/<name>` where `<project>` names the project.
/// Agent worktrees and gate roots are never accepted.
fn readonly_shape(rel: &Path, project: &str) -> Result<(), String> {
    let parts: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or_default()).collect();
    let allowed = match parts.as_slice() {
        ["masters", p, name] => valid_project(project) && *p == project && valid_project(name),
        _ => false,
    };
    if allowed { Ok(()) } else { Err(format!("`{}` is not a read-only checkout path Andaime manages", rel.display())) }
}

/// Refuses a path with any symbolic link on the way from `workspace`, including its leaf.
fn check_no_links(workspace: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = workspace.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("`{}` is a link, which the worker never follows", cur.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("cannot read {}: {e}", cur.display())),
        }
    }
    Ok(())
}

/// Removes a gate checkout and its git directory, with those of the checkouts inside it (each a
/// folder named after its work tree), on a blocking thread: installed packages are tens of
/// thousands of files. Stops between two of them once the call has `ended`.
fn remove_gate_checkout(
    workspace: &Path,
    git_dirs: &Path,
    work: &Path,
    ended: &CancellationToken,
) -> Result<(), String> {
    let mut dirs = Vec::new();
    collect_dirs_sync(work, &mut dirs);
    let gits = dirs.iter().map(|dir| git_dir_for_sync(workspace, git_dirs, dir));
    let gits = gits.filter(|git| git.starts_with(git_dirs) && !git.starts_with(git_dirs.join("agents")));
    // One that was cut short while it was made has another name.
    let gits = gits.flat_map(|git| [git.with_extension(HALF_MADE), git]);
    for path in std::iter::once(work.to_owned()).chain(gits) {
        if ended.is_cancelled() {
            return Err("the call ended".into());
        }
        remove_entry_sync(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Every folder under `root` (including `root`), never following a link. The folder's own list
/// says what each entry is: no file is looked at.
fn collect_dirs_sync(root: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let folders = entries.filter_map(Result::ok).filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()));
            stack.extend(folders.map(|entry| entry.path()));
        }
        out.push(dir);
    }
}

/// The git directory a work tree has ([`RepoTool::git_dir_for`]), for the sweep and the doctor on
/// their blocking threads.
fn git_dir_for_sync(workspace: &Path, git_dirs: &Path, work: &Path) -> PathBuf {
    let name = git_dir_name(work);
    let agents = workspace.join("agents");
    match work.strip_prefix(&agents).ok().and_then(|rest| rest.components().next()) {
        Some(Component::Normal(agent)) => git_dirs.join("agents").join(agent).join(name),
        _ => git_dirs.join(name),
    }
}

fn remove_entry_sync(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => match std::fs::remove_file(path) {
            Err(_) if cfg!(windows) => std::fs::remove_dir(path),
            done => done,
        },
    }
}

/// A commit named by its full or abbreviated hash: never an option or a revision expression.
fn check_commit(c: &str) -> Result<(), String> {
    if (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("`{c}` is not a commit hash"))
    }
}

/// The file names git printed with `-z`: as they are. Without it a name with an accent or a quote
/// in it comes quoted, which is the name of no file.
fn names(listed: &str) -> Vec<String> {
    listed.split('\0').filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

/// `git diff <how> <base> <head>`, plain: no colors, external diff tools or text conversions.
fn diff_args<'s>(how: &'s str, base: &'s str, head: &'s str) -> [&'s str; 7] {
    ["diff", how, "--no-color", "--no-ext-diff", "--no-textconv", base, head]
}

/// `s` cut to at most `max` bytes, on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    let mut at = max.min(s.len());
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    s.get(..at).unwrap_or_default()
}

/// Whether a checkout's git directory may hold the setting `key` (as `git config --list` names
/// it) with `value`: only what `git init`, `remote add` and `checkout -b` write there, with the
/// controller's URL for a project. Nothing that can start a program or lead elsewhere.
fn allowed_setting(key: &str, value: &str, base_url: &str) -> bool {
    match key {
        "core.repositoryformatversion"
        | "core.filemode"
        | "core.bare"
        | "core.logallrefupdates"
        | "core.symlinks"
        | "core.ignorecase"
        | "core.precomposeunicode" => true,
        "remote.origin.fetch" => value == "+refs/heads/*:refs/remotes/origin/*",
        "remote.origin.url" => value
            .strip_prefix(base_url)
            .and_then(|rest| rest.strip_prefix('/')?.strip_suffix(".git"))
            .is_some_and(valid_project),
        _ => key
            .strip_prefix("branch.")
            .and_then(|rest| rest.rsplit_once('.'))
            .is_some_and(|(branch, setting)| valid_branch(branch) && matches!(setting, "remote" | "merge")),
    }
}

fn check_branch(b: &str) -> Result<(), String> {
    if valid_branch(b) { Ok(()) } else { Err(format!("`{b}` is not a branch the repo tool uses")) }
}

/// `path` without a Windows verbatim prefix (`\\?\C:\x` is `C:\x`); other paths as they are.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_owned(),
    }
}

/// The start of a stream: its first bytes, and how many it had.
#[derive(Debug, Default)]
struct Head {
    bytes: Vec<u8>,
    seen: u64,
}

impl Head {
    /// Keeps `keep` bytes, and a few more so the last character is whole.
    fn push(&mut self, chunk: &[u8], keep: usize) {
        self.seen = self.seen.saturating_add(chunk.len() as u64);
        let room = (keep + 4).saturating_sub(self.bytes.len()).min(chunk.len());
        self.bytes.extend_from_slice(chunk.get(..room).unwrap_or_default());
    }

    fn full(&self, keep: usize) -> bool {
        self.bytes.len() > keep
    }

    fn text(&self, keep: usize) -> String {
        clip(String::from_utf8_lossy(&self.bytes).into_owned(), keep)
    }
}

/// How much of a command's output to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    /// All of it, up to `limit` bytes; past that the command is stopped and fails.
    All { limit: u64 },
    /// Until more than the kept bytes came: then the command is stopped and what was kept is
    /// its answer, cut. For commands that only read.
    Head,
}

/// One read from `reader`: `None` at its end or on an error.
async fn next_chunk<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> Option<usize> {
    match reader.read(buf).await {
        Ok(0) | Err(_) => None,
        Ok(n) => Some(n),
    }
}

/// Reads git's two streams as they come, keeping the start of each. `Ok(true)` when it stopped
/// early ([`Read::Head`]).
async fn read_streams<O, E>(
    stdout: &mut O,
    stderr: &mut E,
    keep: usize,
    read: Read,
    (out, err): (&mut Head, &mut Head),
) -> Result<bool, String>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
{
    let (mut out_open, mut err_open) = (true, true);
    let (mut out_buf, mut err_buf) = (vec![0u8; 16 * 1024], vec![0u8; 8 * 1024]);
    while out_open || err_open {
        tokio::select! {
            n = next_chunk(stdout, &mut out_buf), if out_open => match n {
                Some(n) => out.push(out_buf.get(..n).unwrap_or_default(), keep),
                None => out_open = false,
            },
            n = next_chunk(stderr, &mut err_buf), if err_open => match n {
                Some(n) => err.push(err_buf.get(..n).unwrap_or_default(), MAX_OUTPUT),
                None => err_open = false,
            },
        }
        match read {
            Read::Head if out.full(keep) => return Ok(true),
            Read::All { limit } if out.seen.saturating_add(err.seen) > limit => {
                return Err(format!("git wrote more than {limit} bytes of output and was stopped"));
            }
            Read::Head | Read::All { .. } => {}
        }
    }
    Ok(false)
}

fn clip(mut s: String, keep: usize) -> String {
    if let Some((cut, _)) = s.char_indices().find(|(i, _)| *i >= keep) {
        s.truncate(cut);
        s.push_str("\n[cut]");
    }
    s
}

/// One git run's result.
struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Out {
    fn into_result(self, what: &str) -> Result<String, String> {
        if self.ok { Ok(self.stdout) } else { Err(format!("git {what} failed: {}", self.stderr.trim())) }
    }
}

/// A checkout's head commit, its tree and whether the work tree is clean.
struct HeadInfo {
    head: String,
    tree: String,
    clean: bool,
}

/// How many changed files an answer names.
const CHANGED_SHOWN: usize = 20;

/// The paths of `git status --porcelain -z --no-renames`: each entry is two letters, a space and
/// the path.
fn status_paths(status: &str) -> Vec<String> {
    status.split('\0').filter_map(|entry| entry.get(3..)).filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

/// A checkout: the agent's files and the worker's git directory.
#[derive(Debug)]
struct Checkout {
    /// The work tree as git is given it: a real folder in the workspace, without the `\\?\`
    /// prefix on Windows, or where it is held meanwhile.
    work: PathBuf,
    /// Its git directory, in [`GIT_DIRS`].
    git: PathBuf,
    /// Where its `.git` file says the git directory is: in the container, for a sandboxed call.
    shown: String,
    /// The hold on a checkout an agent's processes could rename: it goes back when dropped.
    held: Option<hold::Held>,
}

impl Checkout {
    /// Whether the work tree is still the folder that was checked: before and after each git
    /// command.
    fn verify(&self) -> Result<(), String> {
        match &self.held {
            Some(held) => held.check().map_err(|e| format!("{}: {e}", held.path().display())),
            None => Ok(()),
        }
    }
}

/// `p` as git takes it on its command line.
fn arg(p: &Path) -> String {
    plain(p).to_string_lossy().into_owned()
}

/// Settings for every git command, whatever the repository's configuration says: no hooks, no
/// file system monitor, no attributes file, no submodules, no credential helper, no signing,
/// and no protocol but the ones [`Git::new`] allows. Git passes `-c` settings on to the git
/// commands it starts itself, so they hold there too.
fn hardening() -> Vec<String> {
    vec![
        "core.hooksPath=/dev/null".into(),
        "core.attributesFile=/dev/null".into(),
        "core.fsmonitor=false".into(),
        "core.autocrlf=false".into(),
        "submodule.recurse=false".into(),
        "fetch.recurseSubmodules=false".into(),
        "push.recurseSubmodules=no".into(),
        "diff.ignoreSubmodules=all".into(),
        "status.submoduleSummary=false".into(),
        "credential.helper=".into(),
        "commit.gpgSign=false".into(),
        "tag.gpgSign=false".into(),
        "protocol.allow=never".into(),
        "advice.detachedHead=false".into(),
        "init.defaultBranch=main".into(),
        "merge.conflictStyle=merge".into(),
        // When git tidies a checkout's packs it leaves the large ones, which the checkouts of a
        // project share, and does not write a copy of its own.
        format!("gc.bigPackThreshold={}", store::LARGE_PACK),
    ]
}

/// How a remote is fetched: its branches as they are now, without those that are gone.
const FETCH: [&str; 5] = ["fetch", "--quiet", "--prune", "--no-tags", "--no-recurse-submodules"];

/// How a `.git` file names the git directory `git_dir`: as the worker sees it.
fn host_gitdir(git_dir: &Path) -> String {
    let path = arg(git_dir);
    if cfg!(windows) { path.replace('\\', "/") } else { path }
}

/// The text of a work tree's `.git` file.
fn gitfile(shown: &str) -> String {
    format!("gitdir: {shown}\n")
}

/// Removes `path` whatever it is, without following a link; nothing there is fine.
async fn remove_entry(path: &Path) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => tokio::fs::remove_dir_all(path).await,
        // On Windows a link to a folder is removed as a folder.
        Ok(_) => match tokio::fs::remove_file(path).await {
            Err(_) if cfg!(windows) => tokio::fs::remove_dir(path).await,
            done => done,
        },
    }
}

/// Points the work tree's `.git` at the checkout's git directory, in place of whatever `.git`
/// it had (a folder, a file or a link: never read, never followed). The worker's git does not
/// need it; an agent's own read-only git does.
async fn link_git_dir(co: &Checkout) -> Result<(), String> {
    use tokio::io::AsyncWriteExt as _;
    let dot_git = co.work.join(".git");
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", dot_git.display());
    remove_entry(&dot_git).await.map_err(failed)?;
    // `create_new` never follows a link: one made in between fails here.
    let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&dot_git).await.map_err(failed)?;
    file.write_all(gitfile(&co.shown).as_bytes()).await.map_err(failed)?;
    file.flush().await.map_err(failed)
}

/// Whether the work tree holds anything but its `.git`.
async fn has_files(work: &Path) -> Result<bool, String> {
    let failed = |e: std::io::Error| format!("cannot list {}: {e}", work.display());
    let mut entries = tokio::fs::read_dir(work).await.map_err(failed)?;
    while let Some(entry) = entries.next_entry().await.map_err(failed)? {
        if entry.file_name() != ".git" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Git for one call: the connection settings and the call's cancellation.
struct Git<'a> {
    tool: &'a RepoTool,
    ctx: &'a ToolCtx,
    /// `-c` settings for every command.
    settings: Vec<String>,
    /// The URL of a project is this plus `/<project>.git`.
    base_url: String,
}

impl<'a> Git<'a> {
    async fn new(tool: &'a RepoTool, ctx: &'a ToolCtx) -> Result<Self, String> {
        let mut settings = hardening();
        if let Some(base) = &tool.remote_base {
            settings.push("protocol.file.allow=always".into());
            return Ok(Self { tool, ctx, settings, base_url: base.clone() });
        }
        let addr = crate::Address::parse(&tool.controller).map_err(|e| e.to_string())?;
        // Pin the certificate's name to the controller's address.
        let ip = match addr.host.parse::<std::net::IpAddr>() {
            Ok(ip) => ip,
            Err(_) => tokio::net::lookup_host((addr.host.as_str(), addr.port))
                .await
                .map_err(|e| format!("cannot resolve {}: {e}", addr.host))?
                .next()
                .ok_or_else(|| format!("{} has no address", addr.host))?
                .ip(),
        };
        let ip = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
        let name = andaime_pki::CONTROLLER_NAME;
        let port = addr.port;
        settings.extend([
            "protocol.https.allow=always".into(),
            format!("http.sslCert={}", arg(&tool.files.cert)),
            format!("http.sslKey={}", arg(&tool.files.key)),
            format!("http.sslCAInfo={}", arg(&tool.files.ca)),
            "http.sslVerify=true".into(),
            format!("http.curloptResolve={name}:{port}:{ip}"),
        ]);
        Ok(Self { tool, ctx, settings, base_url: format!("https://{name}:{port}{}", andaime_proto::GIT_PATH) })
    }

    /// The workspace, as a path git understands: on Windows without the `\\?\` prefix that
    /// canonical paths carry.
    fn root(&self) -> PathBuf {
        plain(&self.ctx.cwd)
    }

    /// A git command in `dir` with no input, no user or system configuration or attributes, and
    /// the settings.
    fn command(&self, dir: &Path, author: &str) -> tokio::process::Command {
        self.set_up(tokio::process::Command::new(andaime_tools::program("git")), dir, author)
    }

    /// The same for work that can wait, behind everything else the machine does.
    fn low_command(&self, dir: &Path) -> tokio::process::Command {
        #[cfg(unix)]
        let git = {
            let mut nice = tokio::process::Command::new(andaime_tools::program("nice"));
            nice.args(["-n", "19", "git"]);
            nice
        };
        #[cfg(not(unix))]
        let git = tokio::process::Command::new("git");
        self.set_up(git, dir, "")
    }

    fn set_up(&self, mut cmd: tokio::process::Command, dir: &Path, author: &str) -> tokio::process::Command {
        cmd.env_clear();
        for key in ["PATH", "SYSTEMROOT", "TEMP", "TMP", "LANG"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        // Nothing below HOME is a folder, so no file there is read (a `.netrc` included). On
        // Windows HOME stays unset: Git for Windows refuses such a path.
        #[cfg(unix)]
        cmd.env("HOME", "/dev/null");
        let author = if author.is_empty() { "andaime" } else { author };
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", author)
            .env("GIT_AUTHOR_EMAIL", format!("{author}@andaime.invalid"))
            .env("GIT_COMMITTER_NAME", "andaime")
            .env("GIT_COMMITTER_EMAIL", "andaime@andaime.invalid")
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for s in &self.settings {
            cmd.arg("-c").arg(s);
        }
        cmd
    }

    /// Runs `cmd`, killed if the call is cancelled, keeping up to `keep` bytes of its output.
    async fn exec(&self, cmd: tokio::process::Command, keep: usize) -> Result<Out, String> {
        self.exec_reading(cmd, keep, Read::All { limit: MAX_READ }).await
    }

    /// Runs `cmd`, reading its output as it comes, as `read` says: never more than is kept is
    /// held. Git is killed if the call is cancelled, or once it is no longer read.
    async fn exec_reading(&self, mut cmd: tokio::process::Command, keep: usize, read: Read) -> Result<Out, String> {
        let mut child = cmd.spawn().map_err(|e| format!("git could not be run (is it installed?): {e}"))?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err("git's output could not be read".into());
        };
        let (mut out, mut err) = (Head::default(), Head::default());
        // On an early return the child is dropped, which kills it.
        let stopped = tokio::select! {
            biased;
            () = self.ctx.cancel.cancelled() => return Err("cancelled".into()),
            stopped = read_streams(&mut stdout, &mut stderr, keep, read, (&mut out, &mut err)) => stopped?,
        };
        let ok = if stopped {
            // Enough was read of a command that only reads: the rest is not wanted.
            let _ = child.start_kill();
            let _ = child.wait().await;
            true
        } else {
            tokio::select! {
                biased;
                () = self.ctx.cancel.cancelled() => return Err("cancelled".into()),
                status = child.wait() => status.map_err(|e| format!("git failed to run: {e}"))?.success(),
            }
        };
        Ok(Out { ok, stdout: out.text(keep), stderr: err.text(MAX_OUTPUT) })
    }

    /// Runs git on the checkout: its git directory and its work tree, named on the command line.
    async fn run(&self, co: &Checkout, args: &[&str], author: &str) -> Result<Out, String> {
        self.run_keeping(co, args, author, MAX_OUTPUT).await
    }

    /// [`Git::run`], reading its output as `read` says and keeping up to `keep` bytes of it.
    async fn run_reading(
        &self,
        co: &Checkout,
        args: &[&str],
        author: &str,
        keep: usize,
        read: Read,
    ) -> Result<Out, String> {
        let mut cmd = self.command(&co.work, author);
        cmd.arg(format!("--git-dir={}", arg(&co.git))).arg(format!("--work-tree={}", arg(&co.work))).args(args);
        co.verify()?;
        let out = self.exec_reading(cmd, keep, read).await;
        co.verify()?;
        out
    }

    async fn run_keeping(&self, co: &Checkout, args: &[&str], author: &str, keep: usize) -> Result<Out, String> {
        self.run_reading(co, args, author, keep, Read::All { limit: MAX_READ }).await
    }

    async fn ok(&self, co: &Checkout, args: &[&str]) -> Result<String, String> {
        self.run(co, args, "").await?.into_result(args.first().copied().unwrap_or("git"))
    }

    async fn head(&self, co: &Checkout) -> Result<String, String> {
        Ok(self.ok(co, &["rev-parse", "HEAD"]).await?.trim().to_owned())
    }

    /// What the checkout is now: its head commit, its tree and whether it has any tracked change,
    /// untracked file or ignored file.
    async fn head_info(&self, co: &Checkout) -> Result<HeadInfo, String> {
        let head = self.head(co).await?;
        let tree = self.ok(co, &["rev-parse", "HEAD^{tree}"]).await?.trim().to_owned();
        let status = self
            .run(co, &["status", "--porcelain", "--untracked-files=all", "--ignored"], "")
            .await?
            .into_result("status")?;
        Ok(HeadInfo { head, tree, clean: status.trim().is_empty() })
    }

    /// What an agent's checkout has that no commit holds yet, and its head: tracked changes and
    /// untracked files. A file the project ignores is none of it: no commit would take it, and a
    /// project's own scripts leave such files behind (a fetched tool, a cache).
    async fn work_info(&self, co: &Checkout) -> Result<(HeadInfo, Vec<String>), String> {
        let head = self.head(co).await?;
        let tree = self.ok(co, &["rev-parse", "HEAD^{tree}"]).await?.trim().to_owned();
        let status = self.ok(co, &["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all"]).await?;
        let changed = status_paths(&status);
        Ok((HeadInfo { head, tree, clean: changed.is_empty() }, changed))
    }

    async fn has_ref(&self, co: &Checkout, r: &str) -> Result<bool, String> {
        Ok(self.run(co, &["rev-parse", "--quiet", "--verify", &format!("{r}^{{commit}}")], "").await?.ok)
    }

    /// The checkout at `rel`: a real folder in the workspace (no link on the way) where this
    /// call may work, which the guard decides: inside the agent's folder for an agent's call,
    /// never in the worker's data directory. With `create` the folder is made if missing;
    /// without, it and its git directory must exist.
    async fn checkout_at(&self, rel: &str, create: bool) -> Result<Checkout, String> {
        let rel_path = relative_dir(rel)?;
        // Such names are kept for git directories (`<dir>.git`, and `<dir>.git.partial` while
        // one is made), so no checkout's git directory can be inside another's.
        let reserved = rel_path.components().any(|c| {
            let name = c.as_os_str().to_string_lossy().to_ascii_lowercase();
            name.ends_with(".git") || name.ends_with(".git.partial")
        });
        if reserved {
            return Err(format!("`{rel}`: a checkout's folders may not end in `.git`"));
        }
        if rel_path.components().any(|c| c.as_os_str().eq_ignore_ascii_case(hold::HELD)) {
            return Err(format!("`{rel}`: `{}` is the worker's folder for held checkouts", hold::HELD));
        }
        let work = self.root().join(rel_path);
        self.check_folder(rel, &work)?;
        let not_checked_out = || format!("`{rel}` is not a checkout on this worker: check it out first");
        // What an agent's processes can rename is held out of their reach while git runs.
        let held = if self.tool.agent_of(&work).is_some() || self.ctx.guard.allowed_root().is_some() {
            let key = work_tree_hash(&work);
            hold::Held::take(&self.tool.workspace, &work, create, &key, &self.tool.claims).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    not_checked_out()
                } else {
                    format!("`{rel}` cannot be used: {e}")
                }
            })?
        } else {
            None
        };
        // A held checkout was made if it had to be, and opened through no link.
        if held.is_none() {
            if create {
                tokio::fs::create_dir_all(&work).await.map_err(|e| format!("cannot create {}: {e}", work.display()))?;
                // Again, now that it exists.
                self.check_folder(rel, &work)?;
            } else if !work.is_dir() {
                return Err(not_checked_out());
            }
        }
        // By the work tree's full path: `rel` alone names different folders from different
        // `cwd`s.
        let git = self.tool.git_dir_for(&work);
        if git.is_dir() {
            // A held checkout is this call's alone, so a lock in it is from a git that was killed,
            // and would stop every later one.
            if held.is_some() {
                clear_left_locks(&git)?;
            }
            self.check_git_dir(&git).await?;
        } else if !create {
            return Err(format!("`{rel}` has no git directory on this worker: check it out first"));
        }
        // A sandboxed call's work tree is in its agent's folder (the guard says so), whose git
        // directories the sandbox mounts.
        let sandboxed = self.ctx.guard.allowed_root().is_some() && self.tool.agent_of(&work).is_some();
        let shown = match git.file_name() {
            Some(name) if sandboxed => format!("{CONTAINER_GIT_DIRS}/{}", name.to_string_lossy()),
            _ => host_gitdir(&git),
        };
        let work = held.as_ref().map_or(work, |held| held.path().to_owned());
        Ok(Checkout { work, git, shown, held })
    }

    /// The git directory `git` must hold only what the worker's git writes there. Git reads
    /// it, so anything else would come from a hole elsewhere, and could make git run a program
    /// (a filter, a diff or merge driver, an include), read another repository (`commondir`,
    /// alternates) or push somewhere else: then the checkout is refused.
    async fn check_git_dir(&self, git: &Path) -> Result<(), String> {
        // The layout first: a real folder, readable HEAD/config/index, objects/refs folders and
        // well-formed reflogs. A broken reflog or missing folder must never reach git as a raw
        // error the controller cannot classify.
        git_dir_layout(git)?;
        let refused =
            |what: String| format!("the git directory {} {what}, which the worker never writes", git.display());
        for redirect in ["commondir", "objects/info/alternates", "objects/info/http-alternates", "info/grafts"] {
            if std::fs::symlink_metadata(git.join(redirect)).is_ok() {
                return Err(refused(format!("holds `{redirect}`")));
            }
        }
        let config = git.join("config");
        if !std::fs::symlink_metadata(&config).is_ok_and(|meta| meta.is_file()) {
            return Err(refused("has a `config` that is not a file".into()));
        }
        // The file alone: its includes are listed, never followed.
        let mut cmd = self.command(git, "");
        cmd.arg(format!("--git-dir={}", arg(git))).args(["config", "--null", "--list", "--file"]).arg(arg(&config));
        let listed = self.exec(cmd, MAX_CONFIG).await?.into_result("config")?;
        // Each setting ends in a NUL: anything else is a listing cut short.
        if !listed.is_empty() && !listed.ends_with('\0') {
            return Err(refused(format!("has a configuration over {MAX_CONFIG} bytes")));
        }
        let mut urls = 0;
        for entry in listed.split_terminator('\0') {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            if !allowed_setting(key, value, &self.base_url) {
                return Err(refused(format!("sets `{key}`")));
            }
            urls += usize::from(key == "remote.origin.url");
        }
        if urls == 1 { Ok(()) } else { Err(refused(format!("names {urls} remote URLs"))) }
    }

    /// `work` must be the folder `rel` names, reached through no link, and allowed by the guard.
    fn check_folder(&self, rel: &str, work: &Path) -> Result<(), String> {
        let real = self.ctx.guard.resolve(&self.ctx.cwd, rel).map_err(|e| format!("`{rel}` cannot be used: {e}"))?;
        if plain(&real) == work {
            Ok(())
        } else {
            Err(format!("`{rel}` must be a real folder in the workspace, not a link (it leads to {})", real.display()))
        }
    }

    /// Makes the checkout's git directory if it has none ([`store`]), or fetches into the one it
    /// has. Returns whether it was made now. It is made under another name and renamed once
    /// fetched, so a failure or a crash never leaves a half-made one (and the next checkout still
    /// sees a new one).
    async fn prepare(&self, project: &str, co: &Checkout) -> Result<bool, String> {
        if !valid_project(project) {
            return Err(format!("`{project}` is not a project name"));
        }
        let fresh = !co.git.is_dir();
        if fresh {
            // The same work tree, held (or not) by `co`.
            let partial = Checkout {
                work: co.work.clone(),
                git: co.git.with_extension(HALF_MADE),
                shown: co.shown.clone(),
                held: None,
            };
            Box::pin(self.make_git_dir(project, &partial)).await?;
            tokio::fs::rename(&partial.git, &co.git)
                .await
                .map_err(|e| format!("cannot move {} into place: {e}", partial.git.display()))?;
        } else {
            self.fetch(co).await?;
        }
        Ok(fresh)
    }

    async fn fetch(&self, co: &Checkout) -> Result<String, String> {
        self.ok(co, &[FETCH.as_slice(), &["origin"]].concat()).await
    }

    async fn checkout(&self, project: &str, rel: &str, branch: &str, base: &str) -> Result<Value, String> {
        check_branch(branch)?;
        check_branch(base)?;
        let co = self.checkout_at(rel, true).await?;
        let fresh = self.prepare(project, &co).await?;
        let local = format!("refs/heads/{branch}");
        let (pushed, start) = if self.has_ref(&co, &format!("refs/remotes/origin/{branch}")).await? {
            ("pushed", format!("origin/{branch}"))
        } else {
            ("base", format!("origin/{base}"))
        };
        let kept = fresh && has_files(&co.work).await?;
        let mut caught_up = "current";
        let from = if kept {
            // Files from before this git directory: the branch is set without touching them, so
            // they show as changes on it.
            self.ok(&co, &["symbolic-ref", "HEAD", &local]).await?;
            self.ok(&co, &["reset", "--quiet", "--mixed", &start]).await?;
            pushed
        } else if self.has_ref(&co, &local).await? {
            // Keep the local branch: it may hold commits not pushed yet.
            self.ok(&co, &["checkout", "--quiet", branch]).await?;
            caught_up = self.catch_up(&co, branch).await?;
            "local"
        } else {
            self.ok(&co, &["checkout", "--quiet", "-b", branch, &start]).await?;
            pushed
        };
        link_git_dir(&co).await?;
        let info = self.head_info(&co).await?;
        Ok(json!({
            "dir": rel, "branch": branch, "head": info.head, "from": from, "kept": kept,
            "pushed": caught_up, "tree": info.tree, "clean": info.clean,
        }))
    }

    /// Brings the local branch checked out in `co` up to the pushed one: another worker may have
    /// moved the task on since this one last had it, and every push from the old tip is refused.
    /// Returns what it did:
    ///
    /// - `current`: nothing was pushed that the branch does not have.
    /// - `fast_forward`: the branch had no commits of its own and is now the pushed one.
    /// - `merged`: the pushed commits were merged into the branch's own.
    /// - `behind`: the branch stays as it is, for a merge in progress, uncommitted changes in the
    ///   way, or conflicts. `commit` merges again once the work is committed, and leaves the
    ///   conflicts for the agent then.
    ///
    /// No commit and no uncommitted change is ever dropped.
    async fn catch_up(&self, co: &Checkout, branch: &str) -> Result<&'static str, String> {
        let theirs = format!("refs/remotes/origin/{branch}");
        if !self.has_ref(co, &theirs).await? || self.is_ancestor(co, &theirs, "HEAD").await? {
            return Ok("current");
        }
        let merging = || co.git.join("MERGE_HEAD").exists();
        if merging() {
            return Ok("behind");
        }
        if self.is_ancestor(co, "HEAD", &theirs).await? {
            // Git refuses, and changes nothing, when a file with uncommitted changes is in the way.
            let moved = self.run(co, &["merge", "--quiet", "--ff-only", &theirs], "").await?;
            if moved.ok {
                return Ok("fast_forward");
            }
            tracing::warn!(dir = %co.work.display(), why = %moved.stderr.trim(), "a checkout stays behind its pushed branch");
            return Ok("behind");
        }
        // Undoing a merge can lose uncommitted changes, so none is begun over them.
        if !self.ok(co, &["status", "--porcelain", "--untracked-files=no"]).await?.trim().is_empty() {
            return Ok("behind");
        }
        if let Merged::Done = self.merge_with(co, &["--quiet", "--no-edit", "--no-verify", &theirs]).await? {
            return Ok("merged");
        }
        tracing::warn!(dir = %co.work.display(), "a checkout and its pushed branch do not merge cleanly; it stays behind");
        if merging() {
            self.ok(co, &["merge", "--abort"]).await?;
        }
        Ok("behind")
    }

    async fn is_ancestor(&self, co: &Checkout, older: &str, newer: &str) -> Result<bool, String> {
        Ok(self.run(co, &["merge-base", "--is-ancestor", older, newer], "").await?.ok)
    }

    /// Materialize `commit` in a clean throwaway checkout at `rel`: fetch, require the commit to
    /// be in the fetched objects, then detach at it and clear everything else. Returns the head,
    /// tree and clean state (always clean after the reset, unless something went wrong).
    async fn checkout_commit(&self, project: &str, rel: &str, commit: &str) -> Result<Value, String> {
        check_commit(commit)?;
        let co = self.checkout_at(rel, true).await?;
        self.prepare(project, &co).await?;
        let spec = format!("{commit}^{{commit}}");
        if !self.run(&co, &["cat-file", "-e", &spec], "").await?.ok {
            return Err(format!("the commit {commit} is not in the repository"));
        }
        let _ = self.run(&co, &["merge", "--abort"], "").await?;
        self.ok(&co, &["checkout", "--quiet", "--force", "--detach", commit]).await?;
        self.ok(&co, &["reset", "--quiet", "--hard", commit]).await?;
        self.ok(&co, &["clean", "--quiet", "-ffdx"]).await?;
        link_git_dir(&co).await?;
        let info = self.head_info(&co).await?;
        Ok(json!({"dir": rel, "head": info.head, "tree": info.tree, "clean": info.clean}))
    }

    /// Controller-owned read-only sync: materialize `commit` in `masters/<project>/<name>`,
    /// rebuilding an unusable git directory/work tree first and force-resetting any dirty tree.
    /// The path shape is checked strictly so agent worktrees and gate roots can never enter
    /// this path. Returns `head`, `tree`, `clean` and whether it was rebuilt.
    async fn sync_readonly(&self, project: &str, rel: &str, commit: &str) -> Result<Value, String> {
        if !valid_project(project) {
            return Err(format!("`{project}` is not a project name"));
        }
        check_commit(commit)?;
        let rel_path = relative_dir(rel)?;
        readonly_shape(rel_path, project)?;
        let workspace = plain(&self.tool.workspace);
        let work = workspace.join(rel_path);
        let real = self.ctx.guard.resolve(&self.ctx.cwd, rel).map_err(|e| format!("`{rel}` cannot be used: {e}"))?;
        if plain(&real) != work {
            return Err(format!(
                "`{rel}` must be a real folder in the workspace, not a link (it leads to {})",
                real.display()
            ));
        }
        check_no_links(&workspace, rel_path)?;
        if self.ctx.live_overlaps(rel) {
            return Err(format!("`{rel}` is in use by a running call"));
        }
        let git = self.tool.git_dir_for(&work);
        let mut rebuilt = false;
        if tokio::fs::symlink_metadata(&git).await.is_ok() {
            let problem = match std::fs::symlink_metadata(&git) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    Some("the git directory is not a real folder".to_owned())
                }
                _ => self.check_git_dir(&git).await.err(),
            };
            if let Some(why) = problem {
                tracing::warn!(dir = rel, %why, "rebuilding a corrupt read-only checkout");
                // Only the controller-owned read-only shape reaches here; remove the work tree
                // and its git directory (both guarded inside this worker's folders, never links)
                // and let checkout_commit build a fresh clean one.
                let git_root = plain(&self.tool.git_dirs);
                let git_plain = plain(&git);
                if !git_plain.starts_with(&git_root) || git_plain == git_root {
                    return Err(format!("`{rel}`: its git directory is outside the worker's git folders"));
                }
                for p in [&work, &git] {
                    match tokio::fs::symlink_metadata(p).await {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            return Err(format!("refusing to rebuild through a link at {}", p.display()));
                        }
                        Ok(_) => remove_entry(p).await.map_err(|e| format!("cannot rebuild {}: {e}", p.display()))?,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("cannot read {}: {e}", p.display())),
                    }
                }
                rebuilt = true;
            }
        }
        let mut answer = self.checkout_commit(project, rel, commit).await?;
        if let Some(obj) = answer.as_object_mut() {
            obj.insert("rebuilt".to_owned(), Value::Bool(rebuilt));
        }
        Ok(answer)
    }

    /// Verify an existing checkout: it must exist, be at `commit` when given, have tree `tree`
    /// when given. A dirty work tree is reported as `clean: false`, not refused here.
    async fn verify_checkout(&self, rel: &str, commit: Option<&str>, tree: Option<&str>) -> Result<Value, String> {
        if let Some(commit) = commit {
            check_commit(commit)?;
        }
        if let Some(tree) = tree {
            check_commit(tree)?;
        }
        let co = self.checkout_at(rel, false).await?;
        let info = self.head_info(&co).await?;
        if let Some(commit) = commit
            && info.head != commit
        {
            return Err(format!("the checkout is at {}, not {commit}", info.head));
        }
        if let Some(tree) = tree
            && info.tree != tree
        {
            return Err(format!("the checkout's tree is {}, not {tree}", info.tree));
        }
        Ok(json!({"dir": rel, "head": info.head, "tree": info.tree, "clean": info.clean}))
    }

    async fn commit(&self, rel: &str, branch: &str, message: &str, author: &str) -> Result<Value, String> {
        check_branch(branch)?;
        if branch == "main" {
            return Err("work is never committed to main".into());
        }
        let co = self.checkout_at(rel, false).await?;
        let current = self.ok(&co, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await?;
        if current.trim() != branch {
            return Err(format!("the checkout is on `{}`, not `{branch}`", current.trim()));
        }
        let left_out = self.leave_out(&co).await?;
        self.ok(&co, &left_out.add().iter().map(String::as_str).collect::<Vec<_>>()).await?;
        // Conflict markers only: whitespace errors are not reported unless the files' own
        // attributes ask for them.
        let check = self
            .run(
                &co,
                &["-c", "core.whitespace=-blank-at-eol,-blank-at-eof,-space-before-tab", "diff", "--cached", "--check"],
                "",
            )
            .await?;
        let markers: Vec<&str> =
            check.stdout.lines().filter(|l| l.contains("conflict marker")).map(str::trim).collect();
        if !markers.is_empty() {
            return Err(format!("conflict markers are still in the files:\n{}", markers.join("\n")));
        }
        let staged = !self.run(&co, &["diff", "--cached", "--quiet"], "").await?.ok;
        let merging = co.git.join("MERGE_HEAD").exists();
        if staged || merging {
            let message = if message.trim().is_empty() { "Work in progress" } else { message };
            self.run(&co, &["commit", "--quiet", "--no-verify", "-m", message], author).await?.into_result("commit")?;
        }
        let push_spec = format!("HEAD:refs/heads/{branch}");
        let mut merged_remote = false;
        let push = self.run(&co, &["push", "--quiet", "origin", &push_spec], "").await?;
        if !push.ok {
            let failed = format!("git push failed: {}", push.stderr.trim());
            let lower = failed.to_ascii_lowercase();
            if !(lower.contains("non-fast-forward") || lower.contains("fetch first") || lower.contains("rejected")) {
                return Err(failed);
            }
            // Another session or worker moved the task branch on. Bring the pushed tip into this
            // checkout and push the merge; conflicts are left in place for the agent to resolve.
            self.fetch(&co).await?;
            let theirs = format!("origin/{branch}");
            if !self.has_ref(&co, &format!("refs/remotes/{theirs}")).await? {
                return Err(failed);
            }
            match self.merge_with(&co, &["--no-edit", "--no-verify", &theirs]).await? {
                Merged::Done => {}
                Merged::Failed(why) => return Err(format!("{failed}; merging `{theirs}` failed: {why}")),
                Merged::Conflicts(conflicts) => {
                    return Err(format!(
                        "the task branch `{branch}` moved on: merging `{theirs}` left conflicts in: {}. Resolve every \
                         conflict marker, then finish again.",
                        conflicts.join(", ")
                    ));
                }
            }
            merged_remote = true;
            self.ok(&co, &["push", "--quiet", "origin", &push_spec]).await?;
        }
        let listed = self.ok(&co, &["diff", "--name-only", "-z", "--no-renames", "origin/main...HEAD"]).await;
        let files = names(&listed.unwrap_or_default());
        let info = self.head_info(&co).await?;
        Ok(json!({
            "commit": info.head, "committed": staged || merging || merged_remote, "merged_remote": merged_remote,
            "files": files, "left_out": left_out.dumps, "tree": info.tree, "clean": info.clean,
            "too_big": left_out.large.iter().map(|file| (file, false)).chain(left_out.built.iter().map(|file| (file, true)))
                .take(CHANGED_SHOWN)
                .map(|((path, bytes), built)| {
                    if built { json!({"path": path, "bytes": bytes, "built": true}) } else { json!({"path": path, "bytes": bytes}) }
                })
                .collect::<Vec<_>>(),
            "too_big_count": left_out.large.len() + left_out.built.len(), "max_file_bytes": left_out::MAX_FILE_BYTES,
        }))
    }

    async fn sync(&self, rel: &str, base: &str) -> Result<Value, String> {
        check_branch(base)?;
        let co = self.checkout_at(rel, false).await?;
        self.fetch(&co).await?;
        let theirs = format!("origin/{base}");
        if !self.has_ref(&co, &format!("refs/remotes/{theirs}")).await? {
            let (info, _) = self.work_info(&co).await?;
            return Ok(json!({
                "merged": false, "missing": true, "base": base, "head": info.head, "tree": info.tree,
                "clean": info.clean, "conflicts": [],
            }));
        }
        match self.merge_with(&co, &["--no-edit", "--no-verify", &theirs]).await? {
            Merged::Done => {
                let (info, _) = self.work_info(&co).await?;
                Ok(json!({
                    "merged": true, "head": info.head, "tree": info.tree, "clean": info.clean, "conflicts": [],
                }))
            }
            Merged::Conflicts(conflicts) => Ok(json!({"merged": false, "conflicts": conflicts})),
            Merged::Failed(why) => Err(format!("git merge failed: {why}")),
        }
    }

    async fn conflicts(&self, co: &Checkout) -> Result<Vec<String>, String> {
        Ok(names(&self.ok(co, &["diff", "--name-only", "-z", "--diff-filter=U"]).await?))
    }

    /// Reports one checkout's state without creating or changing it: whether the tree and git
    /// directory exist, whether its tree is held in `.andaime-held` (Linux), its head, tree,
    /// branch, cleanliness and changed files (see [`Self::work_info`]). `exists: false` is an
    /// answer, not an error.
    async fn checkout_status(&self, rel: &str) -> Result<Value, String> {
        let rel_path = relative_dir(rel)?;
        let workspace = plain(&self.tool.workspace);
        let work = workspace.join(rel_path);
        let real = self.ctx.guard.resolve(&self.ctx.cwd, rel).map_err(|e| format!("`{rel}` cannot be used: {e}"))?;
        if plain(&real) != work {
            return Err(format!(
                "`{rel}` must be a real folder in the workspace, not a link (it leads to {})",
                real.display()
            ));
        }
        check_no_links(&workspace, rel_path)?;
        let held = self.tool.held_path(&work).exists();
        let exists = tokio::fs::symlink_metadata(&work).await.is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        let git = self.tool.git_dir_for(&work);
        let git_dir = tokio::fs::symlink_metadata(&git).await.is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        let base_answer = json!({
            "dir": rel, "exists": exists, "git_dir": git_dir, "held": held,
            "head": "", "tree": "", "branch": "", "clean": false,
        });
        if !exists || !git_dir {
            return Ok(base_answer);
        }
        if let Err(e) = self.check_git_dir(&git).await {
            let mut with_problem = base_answer;
            if let Some(obj) = with_problem.as_object_mut() {
                obj.insert("problem".to_owned(), json!(e));
            }
            return Ok(with_problem);
        }
        let co = Checkout { work: work.clone(), git: git.clone(), shown: host_gitdir(&git), held: None };
        let (info, changed) = self.work_info(&co).await?;
        let branch = self.run(&co, &["symbolic-ref", "--quiet", "--short", "HEAD"], "").await?.stdout.trim().to_owned();
        Ok(json!({
            "dir": rel, "exists": exists, "git_dir": git_dir, "held": held,
            "head": info.head, "tree": info.tree, "branch": branch, "clean": info.clean,
            "changed": changed.iter().take(CHANGED_SHOWN).collect::<Vec<_>>(), "changed_count": changed.len(),
        }))
    }

    /// Guarded removal of one agent checkout (`agents/<agent>/<task>`) and its git directory.
    /// Refuses links, paths outside the shape, a live call's path, a too-young directory, a dirty
    /// tree, and a head not contained in its pushed branch or main. A folder with no git
    /// directory is removed only when empty.
    async fn clean_checkout(&self, dir: &str, min_age_secs: u32, ctx: &ToolCtx) -> Result<Value, String> {
        self.remove_checkout(dir, min_age_secs, ctx).await.map_err(|kept| match kept {
            Kept::Work(why) | Kept::Guarded(why) => why,
        })
    }

    async fn remove_checkout(&self, dir: &str, min_age_secs: u32, ctx: &ToolCtx) -> Result<Value, Kept> {
        let rel = relative_dir(dir)?;
        agent_clean_shape(rel)?;
        let workspace = plain(&self.tool.workspace);
        let work = workspace.join(rel);
        let real = ctx.guard.resolve(&ctx.cwd, dir).map_err(|e| format!("`{dir}` cannot be used: {e}"))?;
        if plain(&real) != work {
            return Err(Kept::Guarded(format!(
                "`{dir}` must be a real folder in the workspace, not a link (it leads to {})",
                real.display()
            )));
        }
        check_no_links(&workspace, rel)?;
        if ctx.live_overlaps(dir) {
            return Err(Kept::Guarded(format!("`{dir}` is in use by a running call")));
        }
        let meta = match tokio::fs::symlink_metadata(&work).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"cleaned": false, "existed": false}));
            }
            Err(e) => return Err(Kept::Guarded(format!("cannot read {}: {e}", work.display()))),
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Kept::Guarded(format!("`{dir}` is not a real folder")));
        }
        if min_age_secs > 0 {
            let modified = meta.modified().map_err(|e| format!("cannot read {}'s time: {e}", work.display()))?;
            let age = std::time::SystemTime::now().duration_since(modified).unwrap_or_default();
            if age < Duration::from_secs(u64::from(min_age_secs)) {
                return Err(Kept::Guarded(format!("`{dir}` is younger than the {min_age_secs} s grace period")));
            }
        }
        let git = self.tool.git_dir_for(&work);
        let has_git = tokio::fs::symlink_metadata(&git).await.is_ok();
        if has_git {
            self.check_git_dir(&git).await?;
            let co = Checkout { work: work.clone(), git: git.clone(), shown: host_gitdir(&git), held: None };
            let status = self.run(&co, &["status", "--porcelain", "--untracked-files=all"], "").await?;
            let status = status.into_result("status")?;
            if !status.trim().is_empty() {
                return Err(Kept::Work(format!(
                    "`{dir}` has uncommitted changes or untracked files; it is not removed"
                )));
            }
            let head = self.head(&co).await?;
            let branch =
                self.run(&co, &["symbolic-ref", "--quiet", "--short", "HEAD"], "").await?.stdout.trim().to_owned();
            let mut refs = vec!["origin/main".to_owned()];
            if !branch.is_empty() && valid_branch(&branch) {
                refs.push(format!("origin/{branch}"));
            }
            let mut pushed = false;
            for r in refs {
                if self.has_ref(&co, &r).await?
                    && self.run(&co, &["merge-base", "--is-ancestor", "HEAD", &r], "").await?.ok
                {
                    pushed = true;
                    break;
                }
            }
            if !pushed {
                return Err(Kept::Work(format!(
                    "`{dir}` is at {head}, which is not contained in its pushed branch or main; it is not removed"
                )));
            }
        } else {
            let mut entries =
                tokio::fs::read_dir(&work).await.map_err(|e| format!("cannot list {}: {e}", work.display()))?;
            if entries.next_entry().await.map_err(|e| format!("cannot list {}: {e}", work.display()))?.is_some() {
                return Err(Kept::Guarded(format!(
                    "`{dir}` has no git directory on this worker to prove its work is pushed; it is not removed"
                )));
            }
        }
        remove_entry(&work).await.map_err(|e| format!("cannot remove {}: {e}", work.display()))?;
        if has_git {
            remove_entry(&git).await.map_err(|e| format!("cannot remove {}: {e}", git.display()))?;
        }
        Ok(json!({"cleaned": true, "existed": true}))
    }

    /// Removes from the checkout `dir` what the project ignores, and nothing else.
    async fn strip_checkout(&self, dir: &str, ctx: &ToolCtx) -> Result<(), String> {
        let work = plain(&self.tool.workspace).join(relative_dir(dir)?);
        if ctx.live_overlaps(dir) {
            return Err(format!("`{dir}` is in use by a running call"));
        }
        let git = self.tool.git_dir_for(&work);
        let co = Checkout { work, git: git.clone(), shown: host_gitdir(&git), held: None };
        self.ok(&co, &["clean", "--quiet", "-ffdX"]).await.map(drop)
    }

    /// The tasks' folders under `agents/`, by agent (see [`Action::TaskCheckouts`]).
    async fn task_checkouts(&self, min_age_secs: u32, ctx: &ToolCtx) -> Value {
        // The controller asks this every few minutes, to tidy up: the stores' turn too.
        self.sweep_stores().await;
        let root = plain(&self.tool.workspace).join("agents");
        let least = Duration::from_secs(u64::from(min_age_secs));
        let folders = |of: PathBuf| async move {
            let mut found = Vec::new();
            let Ok(mut entries) = tokio::fs::read_dir(of).await else { return found };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let (Ok(meta), Ok(name)) = (entry.metadata().await, entry.file_name().into_string()) else { continue };
                if meta.is_dir() {
                    let age = meta.modified().ok().and_then(|at| at.elapsed().ok()).unwrap_or_default();
                    found.push((name, age));
                }
            }
            found.sort();
            found
        };
        let mut agents = serde_json::Map::new();
        for (agent, _) in folders(root.clone()).await {
            let tasks: Vec<String> = folders(root.join(&agent))
                .await
                .into_iter()
                .filter(|(task, age)| {
                    let dir = format!("agents/{agent}/{task}");
                    *age >= least && agent_clean_shape(Path::new(&dir)).is_ok() && !ctx.live_overlaps(&dir)
                })
                .map(|(task, _)| task)
                .collect();
            if !tasks.is_empty() {
                agents.insert(agent, json!(tasks));
            }
        }
        json!({"agents": agents})
    }

    /// Gives back the room of `dirs` (see [`Action::TidyCheckouts`]).
    async fn tidy_checkouts(&self, dirs: &[String], min_age_secs: u32, ctx: &ToolCtx) -> Value {
        let began = std::time::Instant::now();
        let (mut removed, mut stripped, mut kept) = (Vec::new(), Vec::new(), Vec::new());
        for dir in dirs {
            if began.elapsed() >= TIDY_TIME {
                break;
            }
            match self.remove_checkout(dir, min_age_secs, ctx).await {
                Ok(_) => removed.push(dir),
                Err(Kept::Work(_)) => match self.strip_checkout(dir, ctx).await {
                    Ok(()) => stripped.push(dir),
                    Err(why) => kept.push(json!({"dir": dir, "why": why})),
                },
                Err(Kept::Guarded(why)) => kept.push(json!({"dir": dir, "why": why})),
            }
        }
        json!({"removed": removed, "stripped": stripped, "kept": kept})
    }

    async fn merge(
        &self,
        project: &str,
        rel: &str,
        branch: &str,
        into: &str,
        gate_branch: &str,
        message: &str,
    ) -> Result<Value, String> {
        for b in [branch, into, gate_branch] {
            check_branch(b)?;
        }
        if !gate_branch.starts_with("gate/") {
            return Err("the merged tree is pushed as a gate/ branch".into());
        }
        let co = self.checkout_at(rel, true).await?;
        self.prepare(project, &co).await?;
        // A clean tree of `into`: whatever an earlier gate run left is gone.
        let _ = self.run(&co, &["merge", "--abort"], "").await?;
        let base_ref = format!("origin/{into}");
        self.ok(&co, &["checkout", "--quiet", "--force", "--detach", &base_ref]).await?;
        self.ok(&co, &["reset", "--quiet", "--hard", &base_ref]).await?;
        self.ok(&co, &["clean", "--quiet", "-ffdx"]).await?;
        link_git_dir(&co).await?;
        let base = self.head(&co).await?;
        let theirs = format!("origin/{branch}");
        if !self.has_ref(&co, &theirs).await? {
            return Err(format!("the task branch {branch} is not in the repository"));
        }
        let head = self.ok(&co, &["rev-parse", &format!("{theirs}^{{commit}}")]).await?.trim().to_owned();
        // Already contained in the base (zero commits, or merged earlier): a no-op, not a merge.
        // Nothing is pushed to the gate branch; the controller verifies the ancestry itself.
        if self.run(&co, &["merge-base", "--is-ancestor", &head, &base], "").await?.ok {
            let info = self.head_info(&co).await?;
            return Ok(json!({
                "merged": true, "no_op": true, "base": base, "head": head, "commit": base,
                "tree": info.tree, "clean": info.clean, "conflicts": [],
            }));
        }
        match self.merge_with(&co, &["--no-ff", "--no-verify", "-m", message, &theirs]).await? {
            Merged::Done => {}
            Merged::Conflicts(conflicts) => {
                let _ = self.run(&co, &["merge", "--abort"], "").await?;
                return Ok(json!({"merged": false, "base": base, "head": head, "conflicts": conflicts}));
            }
            Merged::Failed(why) => {
                let _ = self.run(&co, &["merge", "--abort"], "").await?;
                return Err(format!("git merge failed: {why}"));
            }
        }
        // Never report `merged: true` for a non-merge: the commit must be a fresh two-parent
        // merge of base and the task head.
        let listed = self.ok(&co, &["rev-list", "--parents", "-n", "1", "HEAD"]).await?;
        let parts: Vec<&str> = listed.split_whitespace().collect();
        if parts.len() != 3
            || parts.first() == Some(&base.as_str())
            || parts.get(1) != Some(&base.as_str())
            || parts.get(2) != Some(&head.as_str())
        {
            let _ = self.run(&co, &["reset", "--quiet", "--hard", &base], "").await;
            return Err(format!(
                "git merge did not create a two-parent merge commit of {base} and {head}: {}",
                listed.trim()
            ));
        }
        self.ok(&co, &["push", "--quiet", "origin", &format!("HEAD:refs/heads/{gate_branch}")]).await?;
        let info = self.head_info(&co).await?;
        Ok(json!({
            "merged": true, "no_op": false, "base": base, "head": head, "commit": info.head,
            "tree": info.tree, "clean": info.clean, "conflicts": [],
        }))
    }

    async fn diff(&self, rel: &str, base: &str, head: &str, max_bytes: Option<usize>) -> Result<Value, String> {
        check_commit(base)?;
        check_commit(head)?;
        let co = self.checkout_at(rel, false).await?;
        let max = max_bytes.unwrap_or(DEFAULT_DIFF_BYTES).min(MAX_DIFF_BYTES);
        let listed = self.ok(&co, &["diff", "--name-only", "-z", "--no-ext-diff", "--no-textconv", base, head]).await?;
        let files = names(&listed);
        let stat = self.ok(&co, &diff_args("--stat=100", base, head)).await?;
        // A byte more than is kept tells whether the patch was cut; git is stopped once it came.
        let patch = self
            .run_reading(&co, &diff_args("--find-renames", base, head), "", max + 1, Read::Head)
            .await?
            .into_result("diff")?;
        let patch = patch.strip_suffix("\n[cut]").unwrap_or(&patch);
        let mut keep = max;
        loop {
            let shown = cut(patch, keep);
            let answer = json!({
                "files": files,
                "stat": cut(&stat, 4096),
                "patch": shown,
                "truncated": shown.len() < patch.len(),
            });
            // Escaping can grow the answer past the output limit; then keep less of the patch.
            if answer.to_string().len() <= MAX_DIFF_ANSWER || keep == 0 {
                return Ok(answer);
            }
            keep /= 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_tools::PathGuard;
    use std::sync::Arc;

    #[test]
    fn names_and_folders_are_checked() {
        for ok in ["main", "task/T-001", "gate/T-001.2"] {
            assert!(valid_branch(ok), "{ok}");
        }
        for bad in ["", "master", "task/", "task/a/b", "task/..", "gate/-x", "refs/heads/main"] {
            assert!(!valid_branch(bad), "{bad:?}");
        }
        assert!(relative_dir("agents/builder-01/T-001").is_ok());
        for bad in ["", "/abs", "../up", "a/../b", "./a"] {
            assert!(relative_dir(bad).is_err(), "{bad:?}");
        }
        assert!(valid_project("linkshort"));
        assert!(!valid_project("../x"));
    }

    #[test]
    fn verbatim_drive_paths_lose_their_prefix() {
        assert_eq!(plain(Path::new(r"\\?\C:\work\a")), PathBuf::from(r"C:\work\a"));
        assert_eq!(plain(Path::new(r"\\?\UNC\server\share")), PathBuf::from(r"\\?\UNC\server\share"));
        assert_eq!(plain(Path::new("/srv/work")), PathBuf::from("/srv/work"));
    }

    #[test]
    fn bad_input_is_an_error_output() {
        let action: Result<Action, _> = serde_json::from_value(json!({"action": "push", "dir": "x"}));
        assert!(action.is_err());
        let action: Result<Action, _> =
            serde_json::from_value(json!({"action": "sync", "dir": "x", "base": "main", "extra": 1}));
        assert!(action.is_err(), "unknown fields are refused");
    }

    /// The repo tool against a local bare repository `demo.git` whose main has `app.py`.
    pub(super) mod local {
        use super::*;

        pub(in super::super) struct World {
            pub(in super::super) _dir: tempfile::TempDir,
            pub(in super::super) tool: RepoTool,
            pub(in super::super) ctx: ToolCtx,
            pub(in super::super) remote: PathBuf,
        }

        pub(in super::super) fn git(dir: &Path, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .env("HOME", dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .args(["-c", "init.defaultBranch=main"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        pub(in super::super) fn world() -> World {
            let dir = tempfile::tempdir().unwrap();
            let root = plain(&std::fs::canonicalize(dir.path()).unwrap());
            let (src, remote, ws) = (root.join("src"), root.join("remote"), root.join("ws"));
            for d in [&src, &remote, &ws] {
                std::fs::create_dir_all(d).unwrap();
            }
            git(&src, &["init", "--quiet"]);
            std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "--quiet", "-m", "first"]);
            let bare = remote.join("demo.git");
            git(&remote, &["clone", "--quiet", "--bare", &src.to_string_lossy(), &bare.to_string_lossy()]);
            let mut tool = RepoTool::new(&root.join("data"), &ws, "unused").unwrap();
            tool.remote_base = Some(remote.to_string_lossy().into_owned());
            let ctx = ToolCtx::new(ws, Arc::new(PathGuard::new(vec![])));
            World { _dir: dir, tool, ctx, remote: bare }
        }

        impl World {
            pub(in super::super) async fn call(&self, input: Value) -> Value {
                let out = self.tool.run(input.clone(), &self.ctx).await;
                assert!(!out.is_error, "{input}: {}", out.content);
                serde_json::from_str(&out.content).unwrap()
            }

            pub(in super::super) async fn fails(&self, input: Value) -> String {
                let out = self.tool.run(input, &self.ctx).await;
                assert!(out.is_error, "should fail: {}", out.content);
                out.content
            }

            pub(in super::super) fn write(&self, rel: &str, text: &str) {
                std::fs::write(self.ctx.cwd.join(rel), text).unwrap();
            }

            pub(in super::super) fn remote_rev(&self, branch: &str) -> String {
                git(&self.remote, &["rev-parse", branch])
            }

            pub(in super::super) fn set_main(&self, commit: &str) {
                git(&self.remote, &["update-ref", "refs/heads/main", commit]);
            }
        }
    }

    pub(super) fn checkout(dir: &str, branch: &str) -> Value {
        json!({"action": "checkout", "project": "demo", "dir": dir, "branch": branch, "base": "main"})
    }

    pub(super) fn commit(dir: &str, branch: &str, message: &str) -> Value {
        json!({"action": "commit", "dir": dir, "branch": branch, "message": message, "author": "builder-01"})
    }

    pub(super) fn merge(branch: &str, gate: &str) -> Value {
        json!({"action": "merge", "project": "demo", "dir": "gate/demo", "branch": branch, "into": "main",
               "gate_branch": gate, "message": format!("Merge {branch}")})
    }

    #[tokio::test]
    async fn a_task_branch_is_checked_out_committed_and_pushed() {
        let w = local::world();
        let main = w.remote_rev("main");
        let out = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((out["from"].as_str(), out["head"].as_str()), (Some("base"), Some(main.as_str())));
        w.write("a/T-1/app.py", "print('hello')\n");
        w.write("a/T-1/new.py", "x = 1\n");
        w.write("a/T-1/n\u{e3}o 1.txt", "a name as it is, not as git quotes it\n");
        let out = w.call(commit("a/T-1", "task/T-1", "Say hello")).await;
        assert_eq!(out["files"], json!(["app.py", "new.py", "n\u{e3}o 1.txt"]));
        assert_eq!(out["committed"], true);
        assert_eq!(w.remote_rev("task/T-1"), out["commit"].as_str().unwrap());
        let again = w.call(commit("a/T-1", "task/T-1", "nothing")).await;
        assert_eq!((again["committed"].as_bool(), &again["commit"]), (Some(false), &out["commit"]));

        // A commit made but not pushed (a crash in between) survives the next checkout.
        w.write("a/T-1/app.py", "print('unpushed')\n");
        local::git(&w.ctx.cwd.join("a/T-1"), &["commit", "--quiet", "-am", "local only"]);
        let local_head = local::git(&w.ctx.cwd.join("a/T-1"), &["rev-parse", "HEAD"]);
        let out = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((out["from"].as_str(), out["head"].as_str()), (Some("local"), Some(local_head.as_str())));
        // Another agent taking the task over starts from what was pushed.
        let out = w.call(checkout("b/T-1", "task/T-1")).await;
        assert_eq!(out["from"], "pushed");
    }

    #[tokio::test]
    async fn bad_commits_are_refused() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        assert!(w.fails(commit("a/T-1", "main", "x")).await.contains("never committed to main"));
        assert!(w.fails(commit("a/T-1", "task/T-2", "x")).await.contains("not `task/T-2`"));
        w.write("a/T-1/app.py", "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n");
        assert!(w.fails(commit("a/T-1", "task/T-1", "x")).await.contains("conflict markers"));
        assert!(w.fails(json!({"action": "sync", "dir": "../x", "base": "main"})).await.contains("relative folder"));
        let missing = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "task/T-404"})).await;
        assert_eq!(
            (missing["merged"].as_bool(), missing["missing"].as_bool()),
            (Some(false), Some(true)),
            "a branch not pushed yet is a no-op, not an error"
        );
    }

    #[tokio::test]
    async fn commit_merges_a_task_branch_moved_by_another_checkout_and_pushes() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.call(checkout("b/T-1", "task/T-1")).await;
        w.write("a/T-1/a.txt", "a\n");
        let first = w.call(commit("a/T-1", "task/T-1", "a")).await;
        w.write("b/T-1/b.txt", "b\n");
        let second = w.call(commit("b/T-1", "task/T-1", "b")).await;
        assert_eq!(second["merged_remote"], true, "{second}");
        assert_eq!(w.remote_rev("task/T-1"), second["commit"].as_str().unwrap());
        let files = local::git(&w.remote, &["ls-tree", "-r", "--name-only", "task/T-1"]);
        assert!(files.contains("a.txt") && files.contains("b.txt"), "{files}");
        // The first push was fast-forward and did not merge anything.
        assert_eq!(first["merged_remote"], false);
    }

    #[tokio::test]
    async fn a_checkout_come_back_to_starts_from_the_pushed_branch() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/a.txt", "one\n");
        w.call(commit("a/T-1", "task/T-1", "one")).await;
        // The agent goes on at another worker, which pushes to the same branch.
        w.call(checkout("b/T-1", "task/T-1")).await;
        w.write("b/T-1/b.txt", "two\n");
        let elsewhere = w.call(commit("b/T-1", "task/T-1", "two")).await;

        // Back here, with a change not committed yet that nothing pushed touches.
        w.write("a/T-1/app.py", "print('not committed')\n");
        let back = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((&back["pushed"], &back["head"]), (&json!("fast_forward"), &elsewhere["commit"]), "{back}");
        let text = |rel: &str| std::fs::read_to_string(w.ctx.cwd.join(rel)).unwrap();
        assert_eq!(text("a/T-1/b.txt"), "two\n");
        assert_eq!(text("a/T-1/app.py"), "print('not committed')\n", "uncommitted work is kept");
        // The next push is a plain one, not a merge of the branch with itself.
        let next = w.call(commit("a/T-1", "task/T-1", "three")).await;
        assert_eq!((&next["committed"], &next["merged_remote"]), (&json!(true), &json!(false)), "{next}");
        let again = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((&again["pushed"], &again["head"]), (&json!("current"), &next["commit"]));
    }

    #[tokio::test]
    async fn a_checkout_with_commits_of_its_own_keeps_them_and_takes_the_pushed_ones() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.call(checkout("b/T-1", "task/T-1")).await;
        w.write("b/T-1/b.txt", "theirs\n");
        w.call(commit("b/T-1", "task/T-1", "theirs")).await;
        // A commit a crash kept from being pushed.
        let a = w.ctx.cwd.join("a/T-1");
        w.write("a/T-1/a.txt", "mine\n");
        local::git(&a, &["add", "a.txt"]);
        local::git(&a, &["commit", "--quiet", "-m", "mine"]);
        let mine = local::git(&a, &["rev-parse", "HEAD"]);

        let back = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!(back["pushed"], "merged", "{back}");
        for kept in [mine.as_str(), "origin/task/T-1"] {
            local::git(&a, &["merge-base", "--is-ancestor", kept, "HEAD"]);
        }
        let pushed = w.call(commit("a/T-1", "task/T-1", "both")).await;
        assert_eq!(pushed["merged_remote"], false, "the push needed no merge of its own: {pushed}");
    }

    #[tokio::test]
    async fn a_checkout_that_cannot_take_the_pushed_commits_is_left_as_it_is() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.call(checkout("b/T-1", "task/T-1")).await;
        w.write("b/T-1/app.py", "print('theirs')\n");
        w.call(commit("b/T-1", "task/T-1", "theirs")).await;
        let a = w.ctx.cwd.join("a/T-1");
        let text = || std::fs::read_to_string(a.join("app.py")).unwrap();
        let head = || local::git(&a, &["rev-parse", "HEAD"]);

        // An uncommitted change to a file the pushed commits change too.
        let start = head();
        w.write("a/T-1/app.py", "print('mine')\n");
        let back = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((back["pushed"].as_str(), head(), text().as_str()), (Some("behind"), start, "print('mine')\n"));

        // The same change committed: the two conflict, and the merge is undone.
        local::git(&a, &["commit", "--quiet", "-am", "mine"]);
        let mine = head();
        let back = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!(
            (back["pushed"].as_str(), head(), text().as_str()),
            (Some("behind"), mine.clone(), "print('mine')\n")
        );
        assert_eq!(local::git(&a, &["status", "--porcelain", "--untracked-files=no"]), "");

        // With more uncommitted work on top no merge is begun at all.
        w.write("a/T-1/app.py", "print('mine, and more')\n");
        let back = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((back["pushed"].as_str(), head()), (Some("behind"), mine));
        assert_eq!(text(), "print('mine, and more')\n");
        // Finishing tells the agent, as before.
        let msg = w.fails(commit("a/T-1", "task/T-1", "more")).await;
        assert!(msg.contains("conflicts in: app.py"), "{msg}");
    }

    #[test]
    fn a_failed_way_to_the_controller_is_not_the_workers_fault() {
        for text in [
            "git fetch failed: fatal: unable to access 'https://controller:7301/andaime/git/demo.git/'",
            "git fetch failed: error: RPC failed; curl 56 Recv failure: Connection reset by peer",
            "cannot resolve controller.example: failed to lookup address information",
        ] {
            let out = repo_error(text);
            assert_eq!(out.metadata["code"], "network_error", "{text}");
            assert_eq!(out.metadata["worker_fault"], false, "{text}");
        }
        assert_eq!(repo_error("cannot write agents/a: input/output error").metadata["worker_fault"], true);
    }

    #[tokio::test]
    async fn the_doctor_does_not_hold_up_the_runtime() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let w = local::world();
        // On this test's single thread the counter stands still while anything blocks.
        let turns = Arc::new(AtomicU32::new(0));
        let counter = tokio::spawn({
            let turns = Arc::clone(&turns);
            async move {
                loop {
                    turns.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            }
        });
        let report = w.call(json!({"action": "doctor"})).await;
        counter.abort();
        assert!(report["toolchain"].is_object(), "{report}");
        let turns = turns.load(Ordering::Relaxed);
        assert!(turns > 500, "the runtime ran only {turns} other turns while the doctor started its programs");
    }

    #[tokio::test]
    async fn commit_leaves_conflicts_for_the_agent_when_the_moved_task_branch_overlaps() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.call(checkout("b/T-1", "task/T-1")).await;
        w.write("a/T-1/app.py", "print('from a')\n");
        let first = w.call(commit("a/T-1", "task/T-1", "a")).await;
        w.write("b/T-1/app.py", "print('from b')\n");
        let msg = w.fails(commit("b/T-1", "task/T-1", "b")).await;
        assert!(msg.contains("moved on") && msg.contains("conflicts in: app.py"), "{msg}");
        assert_eq!(w.remote_rev("task/T-1"), first["commit"].as_str().unwrap(), "nothing conflicting was pushed");
    }

    #[tokio::test]
    async fn the_gate_merges_or_lists_conflicts_and_sync_resolves_them() {
        let w = local::world();
        let main = w.remote_rev("main");
        for (dir, branch, text) in [("a/T-1", "task/T-1", "print('one')\n"), ("b/T-2", "task/T-2", "print('two')\n")] {
            w.call(checkout(dir, branch)).await;
            w.write(&format!("{dir}/app.py"), text);
            w.write(&format!("{dir}/n\u{e3}o.txt"), text);
            w.call(commit(dir, branch, branch)).await;
        }
        let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
        assert_eq!((out["merged"].as_bool(), out["base"].as_str()), (Some(true), Some(main.as_str())));
        let merged = out["commit"].as_str().unwrap().to_owned();
        assert_eq!(w.remote_rev("gate/T-1.1"), merged);
        w.set_main(&merged);

        // T-2 changed the same line: the gate lists the conflict and pushes nothing.
        let out = w.call(merge("task/T-2", "gate/T-2.1")).await;
        assert_eq!((out["merged"].as_bool(), &out["conflicts"]), (Some(false), &json!(["app.py", "n\u{e3}o.txt"])));
        // Sync leaves the merge in progress in the agent's checkout; resolving it and committing
        // concludes it, and then the gate merges cleanly.
        let out = w.call(json!({"action": "sync", "dir": "b/T-2", "base": "main"})).await;
        assert_eq!(out["conflicts"], json!(["app.py", "n\u{e3}o.txt"]));
        w.write("b/T-2/app.py", "print('one and two')\n");
        w.write("b/T-2/n\u{e3}o.txt", "both\n");
        let out = w.call(commit("b/T-2", "task/T-2", "Merge main")).await;
        assert_eq!(out["committed"], true);
        let out = w.call(merge("task/T-2", "gate/T-2.1")).await;
        assert_eq!((out["merged"].as_bool(), out["base"].as_str()), (Some(true), Some(merged.as_str())));
        // A clean sync reports no conflicts.
        let out = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "main"})).await;
        assert_eq!(out["merged"], true);
    }

    #[tokio::test]
    async fn checkout_and_merge_answers_carry_tree_and_clean() {
        let w = local::world();
        let main = w.remote_rev("main");
        let main_tree = local::git(&w.remote, &["rev-parse", "main^{tree}"]);
        let out = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!(
            (out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool()),
            (Some(main.as_str()), Some(main_tree.as_str()), Some(true))
        );
        w.write("a/T-1/app.py", "print('one')\n");
        let out = w.call(commit("a/T-1", "task/T-1", "one")).await;
        let commit = out["commit"].as_str().unwrap().to_owned();
        let tree = local::git(&w.remote, &["rev-parse", &format!("{commit}^{{tree}}")]);
        assert_eq!((out["tree"].as_str(), out["clean"].as_bool()), (Some(tree.as_str()), Some(true)));
        let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
        let merged = out["commit"].as_str().unwrap().to_owned();
        let merged_tree = local::git(&w.remote, &["rev-parse", &format!("{merged}^{{tree}}")]);
        assert_eq!((out["tree"].as_str(), out["clean"].as_bool()), (Some(merged_tree.as_str()), Some(true)));
        w.set_main(&merged);
        let out = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "main"})).await;
        assert_eq!(
            (out["merged"].as_bool(), out["tree"].as_str(), out["clean"].as_bool()),
            (Some(true), Some(merged_tree.as_str()), Some(true))
        );
        assert_eq!(out["head"], merged);
    }

    #[tokio::test]
    async fn checkout_commit_materializes_an_exact_clean_tree() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/.gitignore", "*.log\n");
        w.write("a/T-1/app.py", "print('one')\n");
        let out = w.call(commit("a/T-1", "task/T-1", "one")).await;
        let commit = out["commit"].as_str().unwrap().to_owned();
        let tree = local::git(&w.remote, &["rev-parse", &format!("{commit}^{{tree}}")]);
        let dir = "preflight/demo/T-001/abc";
        let input = json!({"action": "checkout_commit", "project": "demo", "dir": dir, "commit": commit});
        let out = w.call(input.clone()).await;
        assert_eq!(
            (out["dir"].as_str(), out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool()),
            (Some(dir), Some(commit.as_str()), Some(tree.as_str()), Some(true))
        );
        // Any tracked, untracked or ignored file makes it dirty; a second call restores it clean.
        w.write(&format!("{dir}/app.py"), "dirty\n");
        w.write(&format!("{dir}/untracked.txt"), "x\n");
        w.write(&format!("{dir}/ignored.log"), "y\n");
        let dirty = w.call(json!({"action": "verify_checkout", "dir": dir})).await;
        assert_eq!(dirty["clean"], false, "verify reports dirt: {dirty}");
        let out = w.call(input).await;
        assert_eq!(
            (out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool()),
            (Some(commit.as_str()), Some(tree.as_str()), Some(true))
        );
        assert!(!w.ctx.cwd.join(dir).join("untracked.txt").exists());
        assert!(!w.ctx.cwd.join(dir).join("ignored.log").exists());
        assert_eq!(std::fs::read_to_string(w.ctx.cwd.join(dir).join("app.py")).unwrap(), "print('one')\n");
    }

    #[tokio::test]
    async fn checkout_commit_refuses_a_missing_commit_and_bad_names() {
        let w = local::world();
        let missing = "0".repeat(40);
        let missing_input = json!({"action": "checkout_commit", "project": "demo", "dir": "x/T-1", "commit": missing});
        let msg = w.fails(missing_input).await;
        assert!(msg.contains("is not in the repository"), "{msg}");
        let msg =
            w.fails(json!({"action": "checkout_commit", "project": "demo", "dir": "../x", "commit": missing})).await;
        assert!(msg.contains("relative folder"), "{msg}");
        let msg = w
            .fails(json!({"action": "checkout_commit", "project": "bad name", "dir": "x/T-2", "commit": missing}))
            .await;
        assert!(msg.contains("not a project name"), "{msg}");
        let msg =
            w.fails(json!({"action": "checkout_commit", "project": "demo", "dir": "x/T-3", "commit": "HEAD"})).await;
        assert!(msg.contains("not a commit hash"), "{msg}");
    }

    #[tokio::test]
    async fn verify_checkout_refuses_wrong_head_wrong_tree_and_reports_dirt() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/.gitignore", "*.log\n");
        w.write("a/T-1/app.py", "print('one')\n");
        let out = w.call(commit("a/T-1", "task/T-1", "one")).await;
        let commit = out["commit"].as_str().unwrap().to_owned();
        let tree = local::git(&w.remote, &["rev-parse", &format!("{commit}^{{tree}}")]);
        // A missing directory is an error and verify never creates it.
        let msg = w.fails(json!({"action": "verify_checkout", "dir": "missing/T-1"})).await;
        assert!(msg.contains("not a checkout") || msg.contains("no git directory"), "{msg}");
        assert!(!w.ctx.cwd.join("missing/T-1").exists());

        let dir = "clean/T-1";
        let materialize = json!({"action": "checkout_commit", "project": "demo", "dir": dir, "commit": commit});
        w.call(materialize.clone()).await;
        let ok = w.call(json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree})).await;
        assert_eq!(
            (ok["head"].as_str(), ok["tree"].as_str(), ok["clean"].as_bool()),
            (Some(commit.as_str()), Some(tree.as_str()), Some(true))
        );
        for (file, text) in [("app.py", "changed\n"), ("new.txt", "x\n"), ("x.log", "y\n")] {
            w.call(materialize.clone()).await;
            w.write(&format!("{dir}/{file}"), text);
            let out = w.call(json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree})).await;
            assert_eq!(out["clean"], false, "{file} must make the checkout dirty: {out}");
        }
        let wrong_commit = "f".repeat(40);
        let msg = w.fails(json!({"action": "verify_checkout", "dir": dir, "commit": wrong_commit})).await;
        assert!(msg.contains("not"), "{msg}");
        let wrong_tree = "e".repeat(40);
        let msg = w.fails(json!({"action": "verify_checkout", "dir": dir, "tree": wrong_tree})).await;
        assert!(msg.contains("not"), "{msg}");
    }

    #[tokio::test]
    async fn the_gate_diff_shows_what_a_merge_changes_within_a_size() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/app.py", "print('one')\n");
        w.write("a/T-1/big.txt", &"\"quoted\"\n".repeat(20_000));
        w.write("a/T-1/n\u{e3}o.txt", "no\n");
        w.call(commit("a/T-1", "task/T-1", "one")).await;
        let merged = w.call(merge("task/T-1", "gate/T-1.1")).await;
        let (base, head) = (merged["base"].as_str().unwrap(), merged["commit"].as_str().unwrap());
        let diff =
            |max: usize| json!({"action": "diff", "dir": "gate/demo", "base": base, "head": head, "max_bytes": max});
        let out = w.call(diff(1_000_000)).await;
        assert_eq!(out["files"], json!(["app.py", "big.txt", "n\u{e3}o.txt"]));
        assert!(out["stat"].as_str().unwrap().contains("3 files changed"));
        assert!(out["patch"].as_str().unwrap().contains("+print('one')"));
        assert_eq!(out["truncated"], true);
        assert!(out.to_string().len() <= MAX_DIFF_ANSWER, "the answer fits the worker's output limit");
        let out = w.call(diff(300)).await;
        assert!(out["patch"].as_str().unwrap().len() <= 300);
        let small = w.call(json!({"action": "diff", "dir": "gate/demo", "base": base, "head": base})).await;
        assert_eq!((&small["files"], &small["truncated"]), (&json!([]), &json!(false)));
        for bad in ["--output=x", "HEAD~1", "abc"] {
            let input = json!({"action": "diff", "dir": "gate/demo", "base": bad, "head": head});
            assert!(w.fails(input).await.contains("not a commit"), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_commit_leaves_crash_dumps_out_and_takes_out_the_ones_an_earlier_one_brought() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        let a = w.ctx.cwd.join("a/T-1");
        // One an earlier commit of the branch took along.
        std::fs::write(a.join("core.7"), left_out::tests::elf(4, 1)).unwrap();
        local::git(&a, &["add", "core.7"]);
        local::git(&a, &["commit", "--quiet", "-m", "everything"]);
        std::fs::create_dir(a.join("panel")).unwrap();
        std::fs::write(a.join("panel/core.63"), left_out::tests::elf(4, 1)).unwrap();
        // A program of the project's, and a file that only has such a name.
        std::fs::write(a.join("tool"), left_out::tests::elf(2, 1)).unwrap();
        std::fs::write(a.join("core.css"), "body {}\n").unwrap();

        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!(done["left_out"], json!(["panel/core.63", "core.7"]), "{done}");
        assert_eq!(done["files"], json!(["core.css", "tool"]), "{done}");
        let files = local::git(&w.remote, &["ls-tree", "-r", "--name-only", "task/T-1"]);
        assert!(files.contains("tool") && files.contains("core.css") && !files.contains("core.7"), "{files}");
        assert!(!files.contains("core.63"), "{files}");
        // The files are still there, and are no uncommitted change.
        assert!(a.join("core.7").is_file() && a.join("panel/core.63").is_file());
        assert_eq!(local::git(&a, &["status", "--porcelain"]).trim(), "");
        let again = w.call(commit("a/T-1", "task/T-1", "more")).await;
        assert_eq!((&again["committed"], &again["left_out"]), (&json!(false), &json!([])), "{again}");
    }

    /// One review in ten sent work back for such files, and each time all of it was read again.
    #[tokio::test]
    async fn what_a_build_or_a_test_run_leaves_behind_stays_out() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        let a = w.ctx.cwd.join("a/T-1");
        let put = |path: &str, bytes: &[u8]| {
            std::fs::create_dir_all(a.join(path).parent().unwrap()).unwrap();
            std::fs::write(a.join(path), bytes).unwrap();
        };
        let program = [left_out::tests::elf(2, 1), vec![0; 2 << 20]].concat();
        // An earlier commit of the branch took some along.
        put("src/__pycache__/a.cpython-313.pyc", b"x");
        put("agent/target/CACHEDIR.TAG", b"Signature: 8a477f597d28d172789f06886806bc55");
        put("agent/target/debug/app", &program);
        local::git(&a, &["add", "--all"]);
        local::git(&a, &["commit", "--quiet", "-m", "everything"]);
        put("src/a.py", b"print()\n");
        put("src/a.py.orig", b"print(1)\n");
        put("src/__pycache__/b.cpython-313.pyc", b"x");
        put("agent/target/debug/other", &program);
        put("cmd/tool/tool", &program);
        put("tests/sample.elf", &left_out::tests::elf(2, 1));

        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!(done["files"], json!(["src/a.py", "tests/sample.elf"]), "{done}");
        let named = json!([{"path": "cmd/tool/tool", "bytes": program.len(), "built": true}]);
        assert_eq!((&done["too_big"], &done["too_big_count"]), (&named, &json!(1)), "{done}");
        assert_eq!(local::git(&a, &["status", "--porcelain"]).trim(), "", "nothing is left to commit");
        assert!(a.join("agent/target/debug/app").is_file() && a.join("src/a.py.orig").is_file(), "they stay");

        // The project says that it wants two of them.
        put(".gitignore", b"!tool\n!*.orig\n");
        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!(
            done["files"],
            json!([".gitignore", "cmd/tool/tool", "src/a.py", "src/a.py.orig", "tests/sample.elf"]),
            "{done}"
        );
        assert_eq!(done["too_big"], json!([]), "{done}");
    }

    #[tokio::test]
    async fn a_dump_that_main_has_stays() {
        let w = local::world();
        w.call(checkout("b/T-2", "task/T-2")).await;
        let b = w.ctx.cwd.join("b/T-2");
        std::fs::write(b.join("sample.dump"), left_out::tests::elf(4, 1)).unwrap();
        local::git(&b, &["add", "sample.dump"]);
        local::git(&b, &["commit", "--quiet", "-m", "a dump to test the reader with"]);
        w.set_main(&{
            local::git(&b, &["push", "--quiet", "origin", "HEAD:refs/heads/task/T-2"]);
            local::git(&b, &["rev-parse", "HEAD"])
        });
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/a.txt", "a\n");
        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!((&done["left_out"], &done["files"]), (&json!([]), &json!(["a.txt"])), "{done}");
    }

    /// Makes `path` a file of `bytes` bytes, which take no room on most disks.
    fn sized(path: &Path, bytes: u64) {
        std::fs::File::create(path).unwrap().set_len(bytes).unwrap();
    }

    #[tokio::test]
    async fn a_commit_leaves_large_files_out_names_them_and_takes_the_small_ones() {
        const OVER: u64 = left_out::MAX_FILE_BYTES + 1;
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        let a = w.ctx.cwd.join("a/T-1");
        // All that changed is too large.
        std::fs::create_dir(a.join("db")).unwrap();
        sized(&a.join("db/scan [1].db"), OVER);
        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        let named = json!([{"path": "db/scan [1].db", "bytes": OVER}]);
        assert_eq!((&done["committed"], &done["files"], &done["too_big"]), (&json!(false), &json!([]), &named));
        assert_eq!((&done["too_big_count"], &done["max_file_bytes"]), (&json!(1), &json!(20 << 20)));

        // The largest that may go in does, and the other is named again. It is no uncommitted
        // change, so the checkout can be cleared away.
        sized(&a.join("fits.bin"), OVER - 1);
        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!((&done["files"], &done["too_big"], &done["left_out"]), (&json!(["fits.bin"]), &named, &json!([])));
        assert!(a.join("db/scan [1].db").is_file());
        assert_eq!(local::git(&a, &["status", "--porcelain"]), "");

        // A small sample in its place goes in.
        w.write("a/T-1/db/scan [1].db", "a sample\n");
        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!((&done["files"], &done["too_big"]), (&json!(["db/scan [1].db", "fits.bin"]), &json!([])), "{done}");
    }

    #[tokio::test]
    async fn a_large_file_that_git_has_is_left_as_it_is_there_once_it_changes() {
        const OVER: u64 = left_out::MAX_FILE_BYTES + 1;
        let w = local::world();
        w.call(checkout("b/T-2", "task/T-2")).await;
        let b = w.ctx.cwd.join("b/T-2");
        sized(&b.join("data.bin"), OVER);
        local::git(&b, &["add", "."]);
        local::git(&b, &["commit", "--quiet", "-m", "data the project has"]);
        local::git(&b, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/a.txt", "a\n");
        let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
        assert_eq!((&done["files"], &done["too_big"], &done["clean"]), (&json!(["a.txt"]), &json!([]), &json!(true)));

        sized(&w.ctx.cwd.join("a/T-1/data.bin"), OVER + 1);
        // One that grew too large.
        sized(&w.ctx.cwd.join("a/T-1/a.txt"), OVER);
        // One that the project says it wants, which outweighs what the checkout ignores.
        w.write("a/T-1/.gitignore", "*.db\n!wanted.db\n");
        sized(&w.ctx.cwd.join("a/T-1/wanted.db"), OVER + 2);
        let done = w.call(commit("a/T-1", "task/T-1", "more")).await;
        let named = json!([{"path": "wanted.db", "bytes": OVER + 2}, {"path": "data.bin", "bytes": OVER + 1},
                           {"path": "a.txt", "bytes": OVER}]);
        assert_eq!((&done["files"], &done["too_big"]), (&json!([".gitignore", "a.txt"]), &named), "{done}");
        assert_eq!(local::git(&w.remote, &["show", "task/T-1:a.txt"]), "a");
        // Back as it was, there is nothing to name.
        sized(&w.ctx.cwd.join("a/T-1/data.bin"), OVER);
        w.write("a/T-1/a.txt", "a\n");
        std::fs::remove_file(w.ctx.cwd.join("a/T-1/wanted.db")).unwrap();
        let done = w.call(commit("a/T-1", "task/T-1", "more")).await;
        assert_eq!((&done["committed"], &done["too_big"], &done["clean"]), (&json!(false), &json!([]), &json!(true)));
    }

    /// What an agent can plant in its folder to make git run a program, and a way to see
    /// whether any of it ran.
    mod planted {
        use super::local::{World, git};
        use super::*;

        /// Every way the agent's configuration could start a program, each writing its own
        /// marker file when it runs.
        pub(super) const PAYLOADS: [&str; 22] = [
            "fsmonitor",
            "ssh",
            "pager",
            "editor",
            "askpass",
            "alias",
            "clean",
            "smudge",
            "process",
            "external",
            "textconv",
            "merge",
            "credential",
            "gpg",
            "uploadpack",
            "receivepack",
            "ext",
            "insteadof",
            "fileupload",
            "include",
            "includeif",
            "hook",
        ];

        /// Hooks a repository of the agent's could hold.
        const HOOKS: [&str; 12] = [
            "pre-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-commit",
            "pre-push",
            "post-checkout",
            "post-merge",
            "pre-merge-commit",
            "reference-transaction",
            "post-index-change",
            "pre-auto-gc",
            "post-rewrite",
        ];

        pub(super) struct Kit {
            pub(super) markers: PathBuf,
            bin: PathBuf,
        }

        /// `p` as git's shell and configuration take it: forward slashes.
        fn sh(p: &Path) -> String {
            p.to_string_lossy().replace('\\', "/")
        }

        fn script(path: &Path, body: &str) {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        impl Kit {
            /// The payload scripts, in the agent's folder `a` (where an agent would put them).
            pub(super) fn new(w: &World) -> Self {
                let base = w.ctx.cwd.join("a/kit");
                let (markers, bin) = (base.join("markers"), base.join("bin"));
                for d in [&markers, &bin, &bin.join("hooks")] {
                    std::fs::create_dir_all(d).unwrap();
                }
                for name in PAYLOADS {
                    script(&bin.join(name), &format!("echo fired >> '{}/{name}'", sh(&markers)));
                }
                for hook in HOOKS {
                    script(&bin.join("hooks").join(hook), &format!("echo {hook} >> '{}/hook'", sh(&markers)));
                }
                let kit = Self { markers, bin };
                std::fs::write(kit.bin.join("include.config"), kit.config_line("core", "pager", "include")).unwrap();
                std::fs::write(kit.bin.join("includeif.config"), kit.config_line("diff", "external", "includeif"))
                    .unwrap();
                kit
            }

            fn run(&self, name: &str) -> String {
                format!("'{}'", sh(&self.bin.join(name)))
            }

            fn config_line(&self, section: &str, key: &str, payload: &str) -> String {
                format!("[{section}]\n\t{key} = {}\n", self.run(payload))
            }

            /// A repository configuration that runs a payload in every way listed.
            pub(super) fn config(&self, remote: &str) -> String {
                let bin = sh(&self.bin);
                let r = |n: &str| self.run(n);
                format!(
                    "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tfsmonitor = {fsmonitor}\n\
                     \thooksPath = {bin}/hooks\n\tsshCommand = {ssh}\n\tpager = {pager}\n\teditor = {editor}\n\
                     \taskPass = {askpass}\n\
                     [include]\n\tpath = {bin}/include.config\n\
                     [includeIf \"gitdir:/\"]\n\tpath = {bin}/includeif.config\n\
                     [alias]\n\tst = !{alias}\n\
                     [filter \"evil\"]\n\tclean = {clean}\n\tsmudge = {smudge}\n\
                     [filter \"evil2\"]\n\tprocess = {process}\n\
                     [diff]\n\texternal = {external}\n\
                     [diff \"evil\"]\n\ttextconv = {textconv}\n\
                     [merge \"evil\"]\n\tdriver = {merge} %O %A %B\n\
                     [credential]\n\thelper = !{credential}\n\
                     [gpg]\n\tprogram = {bin}/gpg\n\
                     [commit]\n\tgpgSign = true\n\
                     [protocol]\n\tallow = always\n\
                     [submodule]\n\trecurse = true\n\
                     [fetch]\n\trecurseSubmodules = true\n\
                     [remote \"origin\"]\n\turl = {remote}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
                     \tuploadpack = {bin}/uploadpack\n\treceivepack = {bin}/receivepack\n\
                     [remote \"ext\"]\n\turl = ext::{bin}/ext\n\
                     [remote \"file\"]\n\turl = file://{remote}\n\tuploadpack = {bin}/fileupload\n\
                     [url \"ext::{bin}/insteadof\"]\n\tinsteadOf = {remote}\n",
                    fsmonitor = r("fsmonitor"),
                    ssh = r("ssh"),
                    pager = r("pager"),
                    editor = r("editor"),
                    askpass = r("askpass"),
                    alias = r("alias"),
                    clean = r("clean"),
                    smudge = r("smudge"),
                    process = r("process"),
                    external = r("external"),
                    textconv = r("textconv"),
                    merge = r("merge"),
                    credential = r("credential"),
                )
            }

            /// Makes `dir` hold a repository of the agent's own with that configuration, its
            /// hooks, attributes and submodules that would run the payloads, and a nested
            /// repository configured the same way.
            pub(super) fn plant(&self, dir: &Path, remote: &str) {
                std::fs::create_dir_all(dir).unwrap();
                let dot_git = dir.join(".git");
                if dot_git.is_file() {
                    std::fs::remove_file(&dot_git).unwrap();
                }
                git(dir, &["init", "--quiet"]);
                let config = self.config(remote);
                std::fs::write(dot_git.join("config"), &config).unwrap();
                std::fs::create_dir_all(dot_git.join("hooks")).unwrap();
                for hook in HOOKS {
                    std::fs::copy(self.bin.join("hooks").join(hook), dot_git.join("hooks").join(hook)).unwrap();
                }
                std::fs::create_dir_all(dot_git.join("info")).unwrap();
                std::fs::write(dot_git.join("info/attributes"), "* filter=evil diff=evil merge=evil\n").unwrap();
                std::fs::write(dir.join(".gitattributes"), "* filter=evil diff=evil merge=evil\n*.py filter=evil2\n")
                    .unwrap();
                std::fs::write(
                    dir.join(".gitmodules"),
                    format!("[submodule \"s\"]\n\tpath = s\n\turl = ext::{}/ext\n", sh(&self.bin)),
                )
                .unwrap();
                let nested = dir.join("nested");
                std::fs::create_dir_all(&nested).unwrap();
                git(&nested, &["init", "--quiet"]);
                std::fs::write(nested.join("x.txt"), "x\n").unwrap();
                git(&nested, &["add", "x.txt"]);
                git(&nested, &["commit", "--quiet", "-m", "nested"]);
                std::fs::write(nested.join(".git/config"), &config).unwrap();
                std::fs::write(nested.join("x.txt"), "changed\n").unwrap();
            }

            /// The payloads that ran, and clears the record.
            pub(super) fn fired(&self) -> Vec<String> {
                let mut fired: Vec<String> = std::fs::read_dir(&self.markers)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                fired.sort();
                for name in &fired {
                    std::fs::remove_file(self.markers.join(name)).unwrap();
                }
                fired
            }
        }

        /// Git as a user would run it in `dir`, whatever it says.
        pub(super) fn plain_git(dir: &Path, args: &[&str]) {
            let _ = std::process::Command::new("git")
                .current_dir(dir)
                .env("HOME", dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn the_planted_payloads_run_when_git_reads_the_agents_repository() {
        // The control: plain git in a copy of what the agent plants runs the payloads, so the
        // test below, where none runs, shows that the repo tool never reads them.
        let w = local::world();
        let kit = planted::Kit::new(&w);
        let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
        let twin = w.ctx.cwd.join("a/twin");
        kit.plant(&twin, &remote);
        std::fs::write(twin.join("app.py"), "print('twin')\n").unwrap();
        planted::plain_git(&twin, &["status"]);
        planted::plain_git(&twin, &["add", "--all"]);
        planted::plain_git(&twin, &["commit", "-m", "twin"]);
        std::fs::write(twin.join("app.py"), "print('twin again')\n").unwrap();
        planted::plain_git(&twin, &["diff"]);
        planted::plain_git(&twin, &["fetch", "origin"]);
        let fired = kit.fired();
        for payload in ["clean", "external", "fsmonitor", "hook", "insteadof"] {
            assert!(fired.iter().any(|f| f == payload), "{payload} did not run under plain git: {fired:?}");
        }
    }

    #[tokio::test]
    async fn nothing_the_agent_plants_in_its_checkout_runs_and_the_tool_still_works() {
        let w = local::world();
        let kit = planted::Kit::new(&w);
        let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
        let git_dir = w.tool.git_dir_for(&w.ctx.cwd.join("a").join("T-1"));
        w.call(checkout("a/T-1", "task/T-1")).await;
        let dot_git = w.ctx.cwd.join("a/T-1/.git");
        let gitfile = std::fs::read_to_string(&dot_git).unwrap();
        assert_eq!(gitfile, format!("gitdir: {}\n", plain(&git_dir).to_string_lossy().replace('\\', "/")));

        // The agent replaces the `.git` file with a repository of its own, plants hooks,
        // attributes, submodules and a nested repository, and changes a file.
        kit.plant(&w.ctx.cwd.join("a/T-1"), &remote);
        w.write("a/T-1/app.py", "print('planted')\n");
        let out = w.call(commit("a/T-1", "task/T-1", "With the planted files")).await;
        assert_eq!(out["committed"], true);
        let pushed = w.remote_rev("task/T-1");
        assert_eq!(out["commit"].as_str(), Some(pushed.as_str()), "pushed to task/T-1");
        assert!(out["files"].as_array().unwrap().iter().any(|f| f == "app.py"), "{out}");
        let shown = local::git(&w.remote, &["show", "task/T-1:app.py"]);
        assert_eq!(shown, "print('planted')", "committed as written: no filter ran");
        assert_eq!(kit.fired(), Vec::<String>::new(), "commit");

        // The gate merges and diffs the branch: its own checkout, the same planted files.
        let merged = w.call(merge("task/T-1", "gate/T-1.1")).await;
        assert_eq!(merged["merged"], true, "{merged}");
        let (base, head) = (merged["base"].as_str().unwrap(), merged["commit"].as_str().unwrap());
        let diff = w.call(json!({"action": "diff", "dir": "gate/demo", "base": base, "head": head})).await;
        assert!(diff["files"].as_array().unwrap().iter().any(|f| f == ".gitattributes"), "{diff}");
        assert!(diff["patch"].as_str().unwrap().contains("+print('planted')"), "no textconv either");
        assert_eq!(kit.fired(), Vec::<String>::new(), "gate");

        // main moves on to the merge; sync brings it into the planted checkout.
        w.set_main(head);
        let out = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "main"})).await;
        assert_eq!((out["merged"].as_bool(), out["head"].as_str()), (Some(true), Some(head)), "{out}");
        assert_eq!(kit.fired(), Vec::<String>::new(), "sync");

        // A checkout puts the `.git` file back; the agent's repository is gone, unread.
        let out = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!(out["from"], "local");
        assert_eq!(std::fs::read_to_string(&dot_git).unwrap(), gitfile);
        assert_eq!(kit.fired(), Vec::<String>::new(), "checkout");
    }

    #[tokio::test]
    async fn a_git_file_pointing_elsewhere_is_never_followed() {
        let w = local::world();
        let kit = planted::Kit::new(&w);
        let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
        w.call(checkout("b/T-9", "task/T-9")).await;
        w.call(checkout("a/T-1", "task/T-1")).await;
        // A repository of the agent's, whose work tree is another agent's checkout.
        let evil = w.ctx.cwd.join("a/evil");
        kit.plant(&evil, &remote);
        let config = evil.join(".git/config");
        let b = plain(&w.ctx.cwd.join("b/T-9")).to_string_lossy().replace('\\', "/");
        let text = std::fs::read_to_string(&config).unwrap() + &format!("[core]\n\tworktree = {b}\n");
        std::fs::write(&config, text).unwrap();
        let target = plain(&evil.join(".git")).to_string_lossy().replace('\\', "/");
        w.write("a/T-1/.git", &format!("gitdir: {target}\n"));
        w.write("a/T-1/mine.txt", "mine\n");
        let out = w.call(commit("a/T-1", "task/T-1", "Mine")).await;
        assert_eq!(out["files"], json!(["mine.txt"]), "a's files, in a's branch");
        assert_eq!(kit.fired(), Vec::<String>::new());
        let diff =
            w.call(json!({"action": "diff", "dir": "a/T-1", "base": out["commit"], "head": out["commit"]})).await;
        assert_eq!(diff["files"], json!([]));
        assert_eq!(kit.fired(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_old_checkout_keeps_its_files_and_loses_its_git_folder_unread() {
        let w = local::world();
        let kit = planted::Kit::new(&w);
        let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
        // A checkout from before git directories moved: `.git` in the work tree, which the
        // agent could write, and work in progress.
        let old = w.ctx.cwd.join("a/T-1");
        local::git(&w.ctx.cwd, &["clone", "--quiet", &w.remote.to_string_lossy(), &old.to_string_lossy()]);
        w.write("a/T-1/app.py", "print('in progress')\n");
        let config = std::fs::read_to_string(old.join(".git/config")).unwrap() + &kit.config(&remote);
        std::fs::write(old.join(".git/config"), config).unwrap();
        let out = w.call(checkout("a/T-1", "task/T-1")).await;
        assert_eq!((out["from"].as_str(), out["kept"].as_bool()), (Some("base"), Some(true)), "{out}");
        assert!(old.join(".git").is_file());
        assert_eq!(std::fs::read_to_string(old.join("app.py")).unwrap(), "print('in progress')\n");
        let out = w.call(commit("a/T-1", "task/T-1", "Kept")).await;
        assert_eq!(out["files"], json!(["app.py"]));
        assert_eq!(kit.fired(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn the_checkout_must_be_a_real_folder_the_call_may_use() {
        let w = local::world();
        w.call(checkout("a/T-1", "task/T-1")).await;
        // Confined to agent a's folder, as a call with a's sandbox is.
        let guard = Arc::new(PathGuard::new(vec![]).confined(&w.ctx.cwd.join("a"), Some("/work")));
        let ctx = ToolCtx::new(w.ctx.cwd.clone(), guard);
        let fails = |input: Value| {
            let (tool, ctx) = (&w.tool, &ctx);
            async move {
                let out = tool.run(input, ctx).await;
                assert!(out.is_error, "should fail: {}", out.content);
                out.content
            }
        };
        let ok = tool_ok(&w.tool, &ctx, checkout("a/T-2", "task/T-2")).await;
        assert_eq!(ok["from"], "base");
        assert!(fails(checkout("b/T-1", "task/T-1")).await.contains("cannot be used"));
        assert!(fails(commit("b/T-1", "task/T-1", "x")).await.contains("cannot be used"));
        assert!(!w.ctx.cwd.join("b").exists(), "nothing was made outside a's folder");
        assert!(fails(merge("task/T-1", "gate/T-1.1")).await.contains("cannot be used"), "the gate is not a's");
        assert!(fails(json!({"action": "sync", "dir": "a/T-404", "base": "main"})).await.contains("check it out"));
        assert!(fails(checkout("a/T-1.git/x", "task/T-1")).await.contains("may not end in `.git`"));
        assert!(fails(checkout("a/.GIT", "task/T-1")).await.contains("may not end in `.git`"));
    }

    async fn tool_ok(tool: &RepoTool, ctx: &ToolCtx, input: Value) -> Value {
        let out = tool.run(input, ctx).await;
        assert!(!out.is_error, "{}", out.content);
        serde_json::from_str(&out.content).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_reached_through_a_link_is_refused() {
        let w = local::world();
        w.call(checkout("b/T-1", "task/T-1")).await;
        std::fs::create_dir_all(w.ctx.cwd.join("a")).unwrap();
        // The agent links its task folder, or its own folder, to another one.
        std::os::unix::fs::symlink(w.ctx.cwd.join("b/T-1"), w.ctx.cwd.join("a/T-1")).unwrap();
        for input in [checkout("a/T-1", "task/T-1"), commit("a/T-1", "task/T-1", "x")] {
            assert!(w.fails(input).await.contains("not a link"));
        }
        std::os::unix::fs::symlink(w.ctx.cwd.join("b"), w.ctx.cwd.join("c")).unwrap();
        assert!(w.fails(checkout("c/T-1", "task/T-1")).await.contains("not a link"));
        // And the `.git` the agent swaps for a link is replaced, not followed.
        w.call(checkout("a/T-2", "task/T-2")).await;
        let elsewhere = w.ctx.cwd.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep.txt"), "keep").unwrap();
        let dot_git = w.ctx.cwd.join("a/T-2/.git");
        std::fs::remove_file(&dot_git).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dot_git).unwrap();
        w.call(checkout("a/T-2", "task/T-2")).await;
        assert!(dot_git.is_file() && !dot_git.is_symlink());
        assert_eq!(std::fs::read_to_string(elsewhere.join("keep.txt")).unwrap(), "keep");
    }

    #[tokio::test]
    async fn clean_gate_removes_only_gate_roots_with_their_git_dirs() {
        let w = local::world();
        for dir in [
            "gate-attempts/demo/1.0.a",
            "gate-batches/demo/2.b",
            "gate-main/demo/1.0.x",
            "gate-audit/demo/1.0",
            "gate-test/demo/1.0",
            "gate-baselines/demo/1.0.2.abc",
            "preflight/demo/T-1/abc",
            "gate/demo",
        ] {
            let work = w.ctx.cwd.join(dir);
            std::fs::create_dir_all(work.join("nested")).unwrap();
            std::fs::write(work.join("f.txt"), "x").unwrap();
            let git = w.tool.git_dir_for(&work);
            std::fs::create_dir_all(&git).unwrap();
            let git_nested = w.tool.git_dir_for(&work.join("nested"));
            std::fs::create_dir_all(&git_nested).unwrap();
            let half = git.with_extension(HALF_MADE);
            std::fs::create_dir_all(half.join("objects")).unwrap();
            let out = w.call(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
            assert_eq!(out, json!({"cleaned": true, "existed": true}), "{dir}");
            assert!(!work.exists(), "{dir} removed");
            assert!(!git.exists() && !git_nested.exists(), "{dir}: nested git dirs removed");
            assert!(!half.exists(), "{dir}: and the one that was never finished");
        }
        for bad in [
            "gate",
            "gate-attempts",
            "gate-attempts/demo",
            "gate-attempts/demo/a/b",
            "gate-attempts/demo/.git",
            "gate-baselines",
            "gate-baselines/demo",
            "other/demo/x",
            "../gate-attempts/demo/x",
            "/abs/gate-attempts/demo/x",
            "gate/demo/sub",
            "preflight/demo/T-1",
        ] {
            let msg = w.fails(json!({"action": "clean_gate", "dir": bad, "min_age_secs": 0})).await;
            assert!(msg.contains("relative folder") || msg.contains("not a gate checkout"), "{bad}: {msg}");
        }
        let gone = "gate-attempts/demo/9.9.none";
        let half = w.tool.git_dir_for(&w.ctx.cwd.join(gone)).with_extension(HALF_MADE);
        std::fs::create_dir_all(&half).unwrap();
        let out = w.call(json!({"action": "clean_gate", "dir": gone, "min_age_secs": 0})).await;
        assert_eq!(out, json!({"cleaned": false, "existed": false}), "a missing directory is not an error");
        assert!(!half.exists(), "its git directory was begun, and nothing else");
    }

    #[test]
    fn what_an_earlier_run_left_half_made_is_set_aside() {
        let data = tempfile::tempdir().unwrap();
        assert_eq!(set_half_made_aside(data.path()), None);
        let dirs = data.path().join(GIT_DIRS);
        let whole = ["0a.git", "agents/builder-01/0b.git"].map(|d| dirs.join(d));
        let half = ["0c.git.partial", "agents/builder-01/0d.git.partial"].map(|d| dirs.join(d));
        for dir in whole.iter().chain(&half) {
            std::fs::create_dir_all(dir.join("objects")).unwrap();
        }
        let aside = set_half_made_aside(data.path()).unwrap();
        assert!(half.iter().all(|dir| !dir.exists()) && whole.iter().all(|dir| dir.join("objects").is_dir()));
        assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 2);
        // The next start still has them, if nobody came to remove them.
        assert_eq!(set_half_made_aside(data.path()), Some(aside));
    }

    #[tokio::test]
    async fn clean_gate_honours_min_age_and_refuses_a_directory_a_running_call_uses() {
        let w = local::world();
        let dir = "gate-attempts/demo/1.0.a";
        std::fs::create_dir_all(w.ctx.cwd.join(dir)).unwrap();
        let msg = w.fails(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 60})).await;
        assert!(msg.contains("younger than the 60 s grace period"), "{msg}");
        w.ctx.live.begin("other", vec![dir.into()]);
        let msg = w.fails(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
        assert!(msg.contains("in use by a running call"), "{msg}");
        w.ctx.live.end("other");
        w.ctx.live.begin("other", vec!["gate-attempts/demo".into()]);
        let msg = w.fails(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
        assert!(msg.contains("in use by a running call"), "an ancestor path overlaps too: {msg}");
        w.ctx.live.end("other");
        let out = w.call(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
        assert_eq!(out, json!({"cleaned": true, "existed": true}));
    }

    #[test]
    fn a_gate_checkout_is_not_removed_further_once_its_call_ended() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, git_dirs) = (dir.path().join("ws"), dir.path().join("git-dirs"));
        let work = workspace.join("gate-attempts/demo/1.0.a");
        let git = git_dir_for_sync(&workspace, &git_dirs, &work.join("packages/deep"));
        for made in [work.join("packages/deep"), git.clone()] {
            std::fs::create_dir_all(made).unwrap();
        }
        let ended = CancellationToken::new();
        ended.cancel();
        assert!(remove_gate_checkout(&workspace, &git_dirs, &work, &ended).is_err());
        assert!(work.exists() && git.exists());
        remove_gate_checkout(&workspace, &git_dirs, &work, &CancellationToken::new()).unwrap();
        assert!(!work.exists() && !git.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_gate_refuses_a_link_under_the_gate_root() {
        let w = local::world();
        let elsewhere = w.ctx.cwd.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep.txt"), "keep").unwrap();
        std::fs::create_dir_all(w.ctx.cwd.join("gate-attempts/demo")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, w.ctx.cwd.join("gate-attempts/demo/link")).unwrap();
        let msg = w.fails(json!({"action": "clean_gate", "dir": "gate-attempts/demo/link", "min_age_secs": 0})).await;
        assert!(msg.contains("link"), "{msg}");
        assert!(elsewhere.join("keep.txt").exists(), "the link target is untouched");
    }

    #[tokio::test]
    async fn sweep_gate_dirs_removes_old_new_root_dirs_and_never_touches_legacy_gate() {
        let w = local::world();
        let dirs = [
            "gate-attempts/demo/old",
            "gate-batches/demo/old",
            "gate-main/demo/old",
            "gate-audit/demo/old",
            "gate-test/demo/old",
            "preflight/demo/T-1/old",
        ];
        for dir in dirs {
            let work = w.ctx.cwd.join(dir);
            std::fs::create_dir_all(&work).unwrap();
            std::fs::write(work.join("f.txt"), "x").unwrap();
            std::fs::create_dir_all(w.tool.git_dir_for(&work)).unwrap();
        }
        std::fs::create_dir_all(w.ctx.cwd.join("gate/demo")).unwrap();
        let removed = w.tool.sweep_gate_dirs(std::time::Duration::ZERO);
        assert_eq!(removed, dirs.len());
        for dir in dirs {
            let work = w.ctx.cwd.join(dir);
            assert!(!work.exists(), "{dir} swept");
            assert!(!w.tool.git_dir_for(&work).exists(), "{dir}: git dir swept");
        }
        assert!(w.ctx.cwd.join("gate/demo").exists(), "the legacy gate checkout is never swept");
    }

    #[tokio::test]
    async fn sweep_gates_action_removes_old_gate_dirs_skips_live_and_keeps_legacy() {
        let w = local::world();
        let old = ["gate-attempts/demo/old", "gate-main/demo/old", "preflight/demo/T-1/old"];
        for dir in old {
            let work = w.ctx.cwd.join(dir);
            std::fs::create_dir_all(&work).unwrap();
            std::fs::write(work.join("f.txt"), "x").unwrap();
            std::fs::create_dir_all(w.tool.git_dir_for(&work)).unwrap();
        }
        let live = "gate-attempts/demo/live";
        let live_work = w.ctx.cwd.join(live);
        std::fs::create_dir_all(&live_work).unwrap();
        std::fs::write(live_work.join("f.txt"), "x").unwrap();
        std::fs::create_dir_all(w.tool.git_dir_for(&live_work)).unwrap();
        w.ctx.live.begin("exec-1", vec![live.to_owned()]);
        std::fs::create_dir_all(w.ctx.cwd.join("gate/demo")).unwrap();

        let out = w.call(json!({"action": "sweep_gates", "min_age_secs": 0})).await;
        assert_eq!(
            (out["cleaned"].as_u64(), out["skipped"].as_u64(), out["failed"].as_u64()),
            (Some(3), Some(1), Some(0)),
            "{out}"
        );
        for dir in old {
            let work = w.ctx.cwd.join(dir);
            assert!(!work.exists(), "{dir} swept");
            assert!(!w.tool.git_dir_for(&work).exists(), "{dir}: git dir swept");
        }
        assert!(live_work.exists() && w.tool.git_dir_for(&live_work).exists(), "a live call's checkout is skipped");
        assert!(w.ctx.cwd.join("gate/demo").exists(), "the legacy gate checkout is never swept");

        // The default age protects a fresh checkout.
        let fresh = w.ctx.cwd.join("gate-attempts/demo/fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let out = w.call(json!({"action": "sweep_gates"})).await;
        assert_eq!(out["cleaned"].as_u64(), Some(0), "{out}");
        assert!(fresh.exists(), "a fresh checkout is younger than the default grace");
        w.ctx.live.end("exec-1");
    }

    #[test]
    fn cutting_keeps_whole_characters() {
        assert_eq!(cut("héllo", 2), "h");
        assert_eq!(cut("héllo", 3), "hé");
        assert_eq!(cut("abc", 10), "abc");
    }

    fn remote_has(w: &local::World, r: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(&w.remote)
            .args(["rev-parse", "--quiet", "--verify", r])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    #[tokio::test]
    async fn merge_reports_a_no_op_when_the_task_branch_is_already_in_main() {
        let w = local::world();
        let main = w.remote_rev("main");
        let main_tree = local::git(&w.remote, &["rev-parse", "main^{tree}"]);
        // Zero-commit branch: the commit pushes the branch unchanged at main.
        w.call(checkout("a/T-1", "task/T-1")).await;
        let committed = w.call(commit("a/T-1", "task/T-1", "nothing")).await;
        assert_eq!(committed["committed"], false);
        assert_eq!(w.remote_rev("task/T-1"), main);
        let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
        assert_eq!((out["merged"].as_bool(), out["no_op"].as_bool()), (Some(true), Some(true)), "{out}");
        assert_eq!(
            (out["base"].as_str(), out["head"].as_str(), out["commit"].as_str()),
            (Some(main.as_str()), Some(main.as_str()), Some(main.as_str()))
        );
        assert_eq!((out["tree"].as_str(), out["clean"].as_bool()), (Some(main_tree.as_str()), Some(true)));
        assert!(!remote_has(&w, "refs/heads/gate/T-1.1"), "a no-op merges nothing and pushes no gate branch");

        // Already merged: main moved to the merge commit, so the branch tip is an ancestor of main.
        w.call(checkout("b/T-2", "task/T-2")).await;
        w.write("b/T-2/app.py", "print('two')\n");
        let committed = w.call(commit("b/T-2", "task/T-2", "two")).await;
        let task_head = committed["commit"].as_str().unwrap().to_owned();
        let merged = w.call(merge("task/T-2", "gate/T-2.1")).await;
        assert_eq!((merged["merged"].as_bool(), merged["no_op"].as_bool()), (Some(true), Some(false)), "{merged}");
        w.set_main(merged["commit"].as_str().unwrap());
        let new_main = w.remote_rev("main");
        let out = w.call(merge("task/T-2", "gate/T-2.2")).await;
        assert_eq!((out["merged"].as_bool(), out["no_op"].as_bool()), (Some(true), Some(true)), "{out}");
        assert_eq!(
            (out["base"].as_str(), out["head"].as_str(), out["commit"].as_str(), out["clean"].as_bool()),
            (Some(new_main.as_str()), Some(task_head.as_str()), Some(new_main.as_str()), Some(true))
        );
        assert!(!remote_has(&w, "refs/heads/gate/T-2.2"), "a no-op pushes no gate branch");
    }

    #[tokio::test]
    async fn merge_creates_a_two_parent_commit_and_reports_the_task_head() {
        let w = local::world();
        let main = w.remote_rev("main");
        w.call(checkout("a/T-1", "task/T-1")).await;
        w.write("a/T-1/app.py", "print('one')\n");
        let committed = w.call(commit("a/T-1", "task/T-1", "one")).await;
        let head = committed["commit"].as_str().unwrap().to_owned();
        let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
        assert_eq!((out["merged"].as_bool(), out["no_op"].as_bool()), (Some(true), Some(false)), "{out}");
        assert_eq!(out["head"].as_str(), Some(head.as_str()));
        let merged = out["commit"].as_str().unwrap();
        let listed = local::git(&w.remote, &["rev-list", "--parents", "-n", "1", merged]);
        let parts: Vec<&str> = listed.split_whitespace().collect();
        assert_eq!(parts, [merged, main.as_str(), head.as_str()], "a real merge has parents [base, head]");
        assert_eq!(w.remote_rev("gate/T-1.1"), merged);
    }

    #[tokio::test]
    async fn merge_names_a_missing_task_branch_distinctly() {
        let w = local::world();
        let msg = w.fails(merge("task/T-404", "gate/T-404.1")).await;
        assert!(msg.contains("the task branch task/T-404 is not in the repository"), "{msg}");
    }

    #[tokio::test]
    async fn checkout_status_recover_doctor_and_clean_checkout_guard_agent_checkouts() {
        let w = local::world();
        let dir = "agents/a/T-1";
        let missing = w.call(json!({"action": "checkout_status", "dir": dir})).await;
        assert_eq!(
            (missing["exists"].as_bool(), missing["git_dir"].as_bool(), missing["held"].as_bool()),
            (Some(false), Some(false), Some(false)),
            "{missing}"
        );
        let recovered = w.call(json!({"action": "recover_checkout", "dir": dir})).await;
        assert_eq!((recovered["exists"].as_bool(), recovered["held"].as_bool()), (Some(false), Some(false)));

        w.call(checkout(dir, "task/T-1")).await;
        let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
        assert_eq!(
            (status["exists"].as_bool(), status["git_dir"].as_bool(), status["clean"].as_bool()),
            (Some(true), Some(true), Some(true)),
            "{status}"
        );
        assert_eq!(status["branch"].as_str(), Some("task/T-1"));

        // What the project ignores is no work: nothing would commit it.
        w.write("agents/a/T-1/.gitignore", ".tools/\n");
        w.call(commit(dir, "task/T-1", "ignore")).await;
        std::fs::create_dir_all(w.ctx.cwd.join("agents/a/T-1/.tools")).unwrap();
        w.write("agents/a/T-1/.tools/ruff", "x\n");
        let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
        assert_eq!(
            (status["clean"].as_bool(), status["changed"].as_array().map(Vec::len)),
            (Some(true), Some(0)),
            "{status}"
        );
        let synced = w.call(json!({"action": "sync", "dir": dir, "base": "main"})).await;
        assert_eq!(synced["clean"].as_bool(), Some(true), "{synced}");

        // Dirty work is never removed, and the status names it.
        w.write("agents/a/T-1/app.py", "print('dirty')\n");
        w.write("agents/a/T-1/n\u{e9}w [id].txt", "y\n");
        let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
        assert_eq!(status["clean"].as_bool(), Some(false), "{status}");
        assert_eq!(status["changed"], json!(["app.py", "n\u{e9}w [id].txt"]), "{status}");
        assert_eq!(status["changed_count"], 2, "{status}");
        let msg = w.fails(json!({"action": "clean_checkout", "dir": dir, "min_age_secs": 0})).await;
        assert!(msg.contains("uncommitted changes"), "{msg}");
        // Committed and pushed work is cleanable.
        w.call(commit(dir, "task/T-1", "one")).await;
        for bad in ["gate/demo", "agents/a", "agents/a/T-1/deeper", "agents/.git/T-1", "tasks/a/b"] {
            let msg = w.fails(json!({"action": "clean_checkout", "dir": bad, "min_age_secs": 0})).await;
            assert!(msg.contains("not an agent checkout") || msg.contains("relative"), "{bad}: {msg}");
        }
        w.ctx.live.begin("other", vec![dir.into()]);
        let msg = w.fails(json!({"action": "clean_checkout", "dir": dir, "min_age_secs": 0})).await;
        assert!(msg.contains("in use by a running call"), "{msg}");
        w.ctx.live.end("other");

        let doctor = w.call(json!({"action": "doctor"})).await;
        assert_eq!(doctor["workspace"], true);
        assert!(doctor["checkouts"].as_u64().unwrap() >= 1, "{doctor}");
        assert_eq!(doctor["healthy"], doctor["checkouts"], "{doctor}");

        // A folder with no git directory and files in it cannot be proven pushed: left alone.
        let bare_dir = w.ctx.cwd.join("agents/a/T-2");
        std::fs::create_dir_all(&bare_dir).unwrap();
        std::fs::write(bare_dir.join("mine.txt"), "x").unwrap();
        let msg = w.fails(json!({"action": "clean_checkout", "dir": "agents/a/T-2", "min_age_secs": 0})).await;
        assert!(msg.contains("no git directory"), "{msg}");
        std::fs::remove_file(bare_dir.join("mine.txt")).unwrap();
        let cleaned = w.call(json!({"action": "clean_checkout", "dir": "agents/a/T-2", "min_age_secs": 0})).await;
        assert_eq!(cleaned, json!({"cleaned": true, "existed": true}), "an empty folder is removed");

        let cleaned = w.call(json!({"action": "clean_checkout", "dir": dir, "min_age_secs": 0})).await;
        assert_eq!(cleaned, json!({"cleaned": true, "existed": true}));
        assert!(!w.ctx.cwd.join(dir).exists());
        assert!(!w.tool.git_dir_for(&w.ctx.cwd.join(dir)).exists());
    }

    /// 2,090 folders of finished tasks filled a worker's disk: nothing ever gave their room back.
    #[tokio::test]
    async fn finished_checkouts_go_and_unsaved_work_stays_without_what_can_be_made_again() {
        let w = local::world();
        for task in ["T-1", "T-2", "T-3"] {
            let (dir, branch) = (format!("agents/a/{task}"), format!("task/{task}"));
            w.call(checkout(&dir, &branch)).await;
            w.write(&format!("{dir}/.gitignore"), "node_modules/\n");
            w.call(commit(&dir, &branch, "ignore")).await;
            std::fs::create_dir_all(w.ctx.cwd.join(&dir).join("node_modules/x")).unwrap();
            w.write(&format!("{dir}/node_modules/x/index.js"), "x\n");
        }
        w.write("agents/a/T-2/draft.txt", "not saved anywhere else\n");
        w.ctx.live.begin("other", vec!["agents/a/T-3".into()]);

        let listed = w.call(json!({"action": "task_checkouts"})).await;
        assert_eq!(listed, json!({"agents": {"a": ["T-1", "T-2"]}}), "one in use is not named");
        let young = w.call(json!({"action": "task_checkouts", "min_age_secs": 3600})).await;
        assert_eq!(young, json!({"agents": {}}));

        let dirs = ["agents/a/T-1", "agents/a/T-2", "agents/a/T-3", "agents/a/T-9", "gate/demo"];
        let done = w.call(json!({"action": "tidy_checkouts", "dirs": dirs, "min_age_secs": 0})).await;
        assert_eq!(done["removed"], json!(["agents/a/T-1", "agents/a/T-9"]), "{done}");
        assert_eq!(done["stripped"], json!(["agents/a/T-2"]), "{done}");
        let kept: Vec<_> = done["kept"].as_array().unwrap().iter().map(|k| k["dir"].as_str().unwrap()).collect();
        assert_eq!(kept, ["agents/a/T-3", "gate/demo"], "{done}");

        let at = |rel: &str| w.ctx.cwd.join("agents/a").join(rel);
        assert!(!at("T-1").exists() && !w.tool.git_dir_for(&at("T-1")).exists());
        assert!(at("T-2/draft.txt").exists() && at("T-2/.gitignore").exists() && !at("T-2/node_modules").exists());
        assert!(at("T-3/node_modules/x/index.js").exists(), "a call is at work in it");
        w.ctx.live.end("other");
    }

    #[tokio::test]
    async fn a_deleted_project_goes_with_all_it_has_and_no_other_loses_anything() {
        let w = local::world();
        for (dir, task) in [("agents/shop_a/T-1", "T-1"), ("agents/a/T-2", "T-2"), ("agents/shop-2_a/T-3", "T-3")] {
            w.call(checkout(dir, &format!("task/{task}"))).await;
            w.write(&format!("{dir}/draft.txt"), "not saved anywhere else\n");
        }
        let main = w.remote_rev("main");
        w.call(sync_readonly("masters/demo/main", "demo", &main)).await;
        let of = |rel: &str| (w.ctx.cwd.join(rel), w.tool.git_dir_for(&w.ctx.cwd.join(rel)));
        let there = |rel: &str| {
            let (work, git) = of(rel);
            (work.exists(), git.exists())
        };
        let store = w.tool.git_dirs.with_file_name("git-stores").join("demo.git");
        assert!(store.exists() && there("masters/demo/main") == (true, true));

        // A call still at work in one of them: nothing goes.
        w.ctx.live.begin("other", vec!["agents/shop_a/T-1".into()]);
        let why = w.fails(json!({"action": "forget", "project": "demo", "agents": "shop_"})).await;
        assert!(why.contains("in use"), "{why}");
        w.ctx.live.end("other");
        assert!(store.exists() && there("masters/demo/main") == (true, true));

        for bad in ["../demo", ""] {
            w.fails(json!({"action": "forget", "project": bad})).await;
        }
        for bad in ["shop", "../_", "a_b_"] {
            w.fails(json!({"action": "forget", "project": "demo", "agents": bad})).await;
        }
        // A new project has its name: only what was its agents' goes.
        let done = w.call(json!({"action": "forget", "agents": "shop_"})).await;
        assert_eq!(done, json!({"agents": ["shop_a"]}));
        assert_eq!((there("agents/shop_a/T-1"), there("masters/demo/main")), ((false, false), (true, true)));
        assert!(store.exists());
        let done = w.call(json!({"action": "forget", "project": "demo", "agents": "shop_"})).await;
        assert_eq!(done, json!({"agents": []}));
        for gone in ["agents/shop_a/T-1", "masters/demo/main"] {
            assert_eq!(there(gone), (false, false), "{gone}");
        }
        assert!(!store.exists() && !w.ctx.cwd.join("agents/shop_a").exists());
        for kept in ["agents/a/T-2", "agents/shop-2_a/T-3"] {
            assert_eq!(there(kept), (true, true), "{kept} is another project's");
            assert!(w.ctx.cwd.join(kept).join("draft.txt").exists());
        }

        // Again, and for the plain names: another project's agents never count among them.
        let done = w.call(json!({"action": "forget", "project": "demo", "agents": ""})).await;
        assert_eq!(done, json!({"agents": ["a"]}));
        assert_eq!((there("agents/a/T-2"), there("agents/shop-2_a/T-3")), ((false, false), (true, true)));
        w.call(checkout("agents/b/T-4", "task/T-4")).await;
        assert!(store.exists(), "a new project of that name is fetched anew");
    }

    /// Replaces a checkout's reflog file with a folder (the live corruption: `logs/HEAD` is not a
    /// file), which the structural layout check must refuse.
    fn corrupt_reflog(w: &local::World, rel: &str) {
        let git = w.tool.git_dir_for(&w.ctx.cwd.join(rel));
        let head = git.join("logs").join("HEAD");
        let _ = std::fs::remove_file(&head);
        let _ = std::fs::remove_dir_all(&head);
        std::fs::create_dir_all(&head).unwrap();
    }

    fn find_named(root: &Path, name: &str) -> Option<PathBuf> {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir).ok()?;
            for entry in entries.filter_map(Result::ok) {
                let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_file() && entry.file_name() == name {
                    return Some(entry.path());
                }
                if meta.is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        None
    }

    fn sync_readonly(dir: &str, project: &str, commit: &str) -> Value {
        json!({"action": "sync_readonly", "project": project, "dir": dir, "commit": commit})
    }

    #[tokio::test]
    async fn readonly_sync_resets_dirty_or_corrupt_checkouts_and_refuses_other_shapes() {
        let w = local::world();
        let main = w.remote_rev("main");
        let tree = local::git(&w.remote, &["rev-parse", &format!("{main}^{{tree}}")]);
        let dir = "masters/demo/main";
        let out = w.call(sync_readonly(dir, "demo", &main)).await;
        assert_eq!(
            (out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool(), out["rebuilt"].as_bool()),
            (Some(main.as_str()), Some(tree.as_str()), Some(true), Some(false)),
            "{out}"
        );
        // A dirty tree with tracked edits and untracked files is reset and cleaned.
        w.write("masters/demo/main/app.py", "print('dirty')\n");
        w.write("masters/demo/main/junk.txt", "left behind\n");
        let out = w.call(sync_readonly(dir, "demo", &main)).await;
        assert_eq!((out["clean"].as_bool(), out["rebuilt"].as_bool()), (Some(true), Some(false)), "{out}");
        assert_eq!(std::fs::read_to_string(w.ctx.cwd.join(dir).join("app.py")).unwrap(), "print('hi')\n");
        assert!(!w.ctx.cwd.join(dir).join("junk.txt").exists(), "clean -ffdx removes untracked files");

        // A corrupt git directory (broken reflog) is detected and rebuilt from scratch.
        corrupt_reflog(&w, dir);
        let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
        assert!(status["problem"].as_str().is_some_and(|p| p.contains("reflog")), "{status}");
        let out = w.call(sync_readonly(dir, "demo", &main)).await;
        assert_eq!(
            (out["head"].as_str(), out["clean"].as_bool(), out["rebuilt"].as_bool()),
            (Some(main.as_str()), Some(true), Some(true)),
            "{out}"
        );

        // Only masters/<project>/<name> may use this path; agent worktrees and gate roots never.
        w.call(checkout("agents/a/T-1", "task/T-1")).await;
        for (project, bad) in [
            ("demo", "agents/a/T-1"),
            ("demo", "gate/demo"),
            ("demo", "masters/other/main"),
            ("demo", "masters/demo"),
            ("demo", "masters/demo/.hidden"),
            ("other", "masters/demo/main"),
        ] {
            let out = w.tool.run(sync_readonly(bad, project, &main), &w.ctx).await;
            assert!(out.is_error, "{bad}: {}", out.content);
            assert_eq!(out.metadata["code"], "bad_input", "{bad}: {} / {}", out.content, out.metadata);
        }
        // A link on the way is refused, like every worker checkout.
        #[cfg(unix)]
        {
            let link = w.ctx.cwd.join("masters/linkproj");
            std::os::unix::fs::symlink(w.ctx.cwd.join("masters/demo"), &link).unwrap();
            let out = w.tool.run(sync_readonly("masters/linkproj/main", "linkproj", &main), &w.ctx).await;
            assert!(out.is_error && out.content.contains("link"), "{}", out.content);
        }
        // A commit not in the repository is an error, not a silent checkout.
        let missing = "0".repeat(40);
        let out = w.tool.run(sync_readonly(dir, "demo", &missing), &w.ctx).await;
        assert!(out.is_error && out.content.contains("not in the repository"), "{}", out.content);
    }

    #[tokio::test]
    async fn doctor_reports_masters_layout_toolchain_and_repair_quarantines_bad_checkouts() {
        let w = local::world();
        let main = w.remote_rev("main");
        w.call(checkout("agents/a/T-1", "task/T-1")).await;
        let dir = "masters/demo/main";
        w.call(sync_readonly(dir, "demo", &main)).await;
        let doctor = w.call(json!({"action": "doctor"})).await;
        assert_eq!(
            (
                doctor["workspace"].as_bool(),
                doctor["checkouts"].as_u64(),
                doctor["healthy"].as_u64(),
                doctor["masters"].as_u64(),
                doctor["masters_healthy"].as_u64(),
                doctor["ok"].as_bool(),
                doctor["problem_count"].as_u64(),
            ),
            (Some(true), Some(1), Some(1), Some(1), Some(1), Some(true), Some(0)),
            "{doctor}"
        );
        assert_eq!(doctor["toolchain"]["git"]["present"], true, "{doctor}");
        assert!(doctor["toolchain"]["python3"].is_object() && doctor["toolchain"]["python"].is_object(), "{doctor}");
        assert!(doctor["free_disk_mb"].as_u64().is_some(), "{doctor}");

        // Corruption in an agent checkout and in a read-only master is reported, not hidden.
        corrupt_reflog(&w, "agents/a/T-1");
        corrupt_reflog(&w, dir);
        let doctor = w.call(json!({"action": "doctor"})).await;
        assert_eq!(
            (doctor["ok"].as_bool(), doctor["healthy"].as_u64(), doctor["masters_healthy"].as_u64()),
            (Some(false), Some(0), Some(0)),
            "{doctor}"
        );
        let problems: Vec<&str> = doctor["problems"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(problems.iter().any(|p| p.contains("agents/a/T-1") && p.contains("reflog")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("masters/demo/main") && p.contains("reflog")), "{problems:?}");

        // Repair moves the corrupt agent checkout aside with its files and removes the bad master.
        let repaired = w.call(json!({"action": "repair_workspace"})).await;
        assert_eq!(
            (repaired["quarantined"].as_u64(), repaired["masters_removed"].as_u64()),
            (Some(1), Some(1)),
            "{repaired}"
        );
        assert!(!w.ctx.cwd.join("agents/a/T-1").exists(), "moved out of agents/");
        assert!(!w.ctx.cwd.join(dir).exists(), "bad read-only checkout removed");
        let quarantine_root = w.ctx.cwd.join(".andaime-quarantine");
        assert!(find_named(&quarantine_root, "app.py").is_some(), "quarantine keeps the checkout's files");
        assert!(find_named(&quarantine_root, "T-1.manifest.json").is_some(), "quarantine keeps a manifest");
        assert_eq!(repaired["doctor"]["ok"], true, "{repaired}");
        assert_eq!(w.call(json!({"action": "doctor"})).await["ok"], true);
    }

    #[tokio::test]
    async fn repo_errors_carry_typed_metadata_and_checkout_status_reports_problems() {
        let w = local::world();
        let out = w.tool.run(json!({"action": "verify_checkout", "dir": "agents/a/T-404"}), &w.ctx).await;
        assert!(out.is_error, "{}", out.content);
        assert_eq!(out.metadata["code"], "checkout_missing", "{}", out.content);
        assert_eq!(out.metadata["worker_fault"], false);

        w.call(checkout("agents/a/T-1", "task/T-1")).await;
        corrupt_reflog(&w, "agents/a/T-1");
        let out = w.tool.run(json!({"action": "verify_checkout", "dir": "agents/a/T-1"}), &w.ctx).await;
        assert!(out.is_error && out.content.contains("reflog"), "{}", out.content);
        assert_eq!(out.metadata["code"], "git_unreadable");
        assert_eq!(out.metadata["worker_fault"], true);

        let out = w.tool.run(json!({"action": "checkout_status", "dir": "agents/a/T-1"}), &w.ctx).await;
        assert!(!out.is_error, "{}", out.content);
        let status: Value = serde_json::from_str(&out.content).unwrap();
        assert!(status["problem"].as_str().unwrap().contains("reflog"), "{status}");

        let bad = w.tool.run(json!({"action": "checkout_status", "dir": "../up"}), &w.ctx).await;
        assert!(bad.is_error);
        assert_eq!(bad.metadata["code"], "bad_input", "{}", bad.metadata);
    }
}

#[cfg(test)]
#[path = "repo_git_dir_tests.rs"]
mod git_dir_tests;

#[cfg(test)]
#[path = "repo_worktree_swap_tests.rs"]
mod review_m3b;
