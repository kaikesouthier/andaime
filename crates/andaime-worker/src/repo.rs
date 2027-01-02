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
//! - `gate_checkouts {min_age_secs}`: names the old checkouts under the gate roots, for the controller to compare
//!   with what it still needs.
//! - `sweep_gates {min_age_secs}`: operator action (through `andaime exec <worker> repo ...` or
//!   `POST /api/workers/<id>/exec`) that applies the same guarded cleanup to every old checkout
//!   under the gate roots, skipping any directory a running call uses.
//!
//! The answer is a JSON object. Conflicts are an answer, not an error. In all of these merges the JSON
//! files that git cannot merge are merged by key ([`json`]): only what does not fit then is a conflict.

mod checkout;
mod checkouts;
mod doctor;
mod fault;
mod found;
mod gates;
mod git;
mod git_dir;
#[path = "repo_hold.rs"]
mod hold;
mod hygiene;
#[path = "repo_json.rs"]
mod json;
#[path = "repo_left_out.rs"]
mod left_out;
mod merge;
mod remove;
mod repair;
mod shape;
#[path = "repo_store.rs"]
mod store;
mod stream;
mod tidy;

pub(crate) use git_dir::git_dir_of;
pub use git_dir::{agent_git_dirs, set_half_made_aside};
pub(crate) use hygiene::Swept;

use andaime_core::{ToolOutput, ToolSpec};
use andaime_pki::WorkerFiles;
use andaime_tools::{Tool, ToolCtx};
use async_trait::async_trait;
use fault::repo_error;
use git::Git;
use git_dir::{git_dir_name, work_tree_hash};
use serde::Deserialize;
use serde_json::{Value, json};
use shape::plain;
use std::path::{Component, Path, PathBuf};

/// The folder in the worker's data directory that holds the checkouts' git directories.
pub const GIT_DIRS: &str = "git-dirs";
/// Where an agent's sandbox mounts its git directories ([`agent_git_dirs`]), read-only.
pub const CONTAINER_GIT_DIRS: &str = "/run/andaime-git";

/// Moves checkouts left held in `workspace` by an earlier call or an earlier worker run back
/// into their agents' folders. Returns how many went back.
///
/// # Errors
/// The workspace's held folder cannot be read. A checkout that cannot be put back stays held
/// and is logged.
pub fn restore_held(workspace: &Path) -> std::io::Result<usize> {
    hold::restore_stranded(&plain(workspace))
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

    /// Where `work` is parked while a repo call holds it (Linux); nowhere else.
    fn held_path(&self, work: &Path) -> PathBuf {
        plain(&self.workspace).join(hold::HELD).join(work_tree_hash(work))
    }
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
    /// Names the checkouts under the gate roots that did not change for `min_age_secs` and that no running
    /// call uses, whoever made them. The controller knows which of them anything still needs.
    GateCheckouts {
        #[serde(default = "default_gate_sweep_age")]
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
            Action::GateCheckouts { min_age_secs } => self.old_gate_checkouts(min_age_secs, ctx).await,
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
                    | Action::GateCheckouts { .. }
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

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "repo_git_dir_tests.rs"]
mod git_dir_tests;

#[cfg(test)]
#[path = "repo_worktree_swap_tests.rs"]
mod review_m3b;
