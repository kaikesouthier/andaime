//! Putting a commit or a branch into a folder, and seeing what is there.

use super::git::{Checkout, Git};
use super::git_dir::{HALF_MADE, clear_left_locks, has_files, host_gitdir, link_git_dir, work_tree_hash};
use super::json::Merged;
use super::merge::CHANGED_SHOWN;
use super::remove::remove_entry;
use super::shape::{check_branch, check_commit, check_no_links, plain, readonly_shape, relative_dir, valid_project};
use super::{CONTAINER_GIT_DIRS, hold};
use serde_json::{Value, json};
use std::path::Path;

/// The paths of `git status --porcelain -z --no-renames`: each entry is two letters, a space and
/// the path.
pub(super) fn status_paths(status: &str) -> Vec<String> {
    status.split('\0').filter_map(|entry| entry.get(3..)).filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

impl<'a> Git<'a> {
    /// The checkout at `rel`: a real folder in the workspace (no link on the way) where this
    /// call may work, which the guard decides: inside the agent's folder for an agent's call,
    /// never in the worker's data directory. With `create` the folder is made if missing;
    /// without, it and its git directory must exist.
    pub(super) async fn checkout_at(&self, rel: &str, create: bool) -> Result<Checkout, String> {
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
    pub(super) async fn prepare(&self, project: &str, co: &Checkout) -> Result<bool, String> {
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
            if let Err(why) = Box::pin(self.make_git_dir(project, &partial)).await {
                let _ = remove_entry(&partial.git).await;
                return Err(why);
            }
            if let Err(e) = tokio::fs::rename(&partial.git, &co.git).await {
                let _ = remove_entry(&partial.git).await;
                return Err(format!("cannot move {} into place: {e}", partial.git.display()));
            }
        } else {
            self.fetch(co).await?;
        }
        Ok(fresh)
    }

    pub(super) async fn checkout(&self, project: &str, rel: &str, branch: &str, base: &str) -> Result<Value, String> {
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

    /// Materialize `commit` in a clean throwaway checkout at `rel`: fetch, require the commit to
    /// be in the fetched objects, then detach at it and clear everything else. Returns the head,
    /// tree and clean state (always clean after the reset, unless something went wrong).
    pub(super) async fn checkout_commit(&self, project: &str, rel: &str, commit: &str) -> Result<Value, String> {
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
    pub(super) async fn sync_readonly(&self, project: &str, rel: &str, commit: &str) -> Result<Value, String> {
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
    pub(super) async fn verify_checkout(
        &self,
        rel: &str,
        commit: Option<&str>,
        tree: Option<&str>,
    ) -> Result<Value, String> {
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

    /// Reports one checkout's state without creating or changing it: whether the tree and git
    /// directory exist, whether its tree is held in `.andaime-held` (Linux), its head, tree,
    /// branch, cleanliness and changed files (see [`Self::work_info`]). `exists: false` is an
    /// answer, not an error.
    pub(super) async fn checkout_status(&self, rel: &str) -> Result<Value, String> {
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
}

#[cfg(test)]
#[path = "checkout_tests.rs"]
mod tests;
