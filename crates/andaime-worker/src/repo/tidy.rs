//! An agent's checkouts that nobody needs any more.

use super::git::{Checkout, Git};
use super::git_dir::host_gitdir;
use super::remove::remove_entry;
use super::shape::{agent_clean_shape, check_no_links, plain, relative_dir, valid_branch};
use andaime_tools::ToolCtx;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

impl<'a> Git<'a> {
    /// Guarded removal of one agent checkout (`agents/<agent>/<task>`) and its git directory.
    /// Refuses links, paths outside the shape, a live call's path, a too-young directory, a dirty
    /// tree, and a head not contained in its pushed branch or main. A folder with no git
    /// directory is removed only when empty.
    pub(super) async fn clean_checkout(&self, dir: &str, min_age_secs: u32, ctx: &ToolCtx) -> Result<Value, String> {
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
    pub(super) async fn task_checkouts(&self, min_age_secs: u32, ctx: &ToolCtx) -> Value {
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
    pub(super) async fn tidy_checkouts(&self, dirs: &[String], min_age_secs: u32, ctx: &ToolCtx) -> Value {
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
}

#[cfg(test)]
#[path = "tidy_tests.rs"]
mod tests;
