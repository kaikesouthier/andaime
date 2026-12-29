//! Mending a workspace: what was held goes back, what git cannot read is set aside.

use super::found::{agents_checkouts, masters_checkouts, usable};
use super::git::arg;
use super::remove::remove_entry;
use super::shape::{check_no_links, plain, relative_dir};
use super::{RepoTool, hold};
use andaime_tools::ToolCtx;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

impl RepoTool {
    /// Moves back every checkout left held in the workspace, then reports whether `dir` exists
    /// now (and whether it is still held). Never creates or removes anything.
    pub(super) async fn recover_checkout(&self, dir: &str, ctx: &ToolCtx) -> Result<Value, String> {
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

    /// The guarded `repair_workspace` action: reads every agent and read-only master checkout
    /// (never following links), moves a corrupt or unreadable agent checkout aside into
    /// `.andaime-quarantine/<stamp>/<rel>` with a manifest instead of deleting it, removes
    /// unusable controller-owned read-only `masters/<project>/<name>` checkouts, and returns a
    /// fresh doctor report. It never touches a checkout a running call uses, and never deletes
    /// agent work.
    pub(super) async fn repair_workspace(&self, ctx: &ToolCtx) -> Value {
        let workspace = plain(&self.workspace);
        let stamp = format!("{}-{:016x}", unix_ms(), rand::random::<u64>());
        let quarantine = workspace.join(".andaime-quarantine").join(&stamp);
        let restored = hold::restore_stranded(&self.workspace).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not restore held checkouts");
            0
        });
        let mut repair = Repair {
            tool: self,
            ctx,
            quarantine,
            git_dirs_root: plain(&self.git_dirs),
            quarantined: 0,
            masters_removed: 0,
            skipped: 0,
            errors: Vec::new(),
        };
        repair.agents(&workspace);
        repair.masters(&workspace).await;
        json!({
            "restored": restored,
            "quarantined": repair.quarantined,
            "masters_removed": repair.masters_removed,
            "skipped": repair.skipped,
            "errors": repair.errors,
            "doctor": self.doctor().await,
        })
    }
}

/// The Unix time in milliseconds.
fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

/// One repair of the workspace, and what it did so far.
struct Repair<'a> {
    tool: &'a RepoTool,
    ctx: &'a ToolCtx,
    /// Where it sets aside what git cannot use.
    quarantine: PathBuf,
    git_dirs_root: PathBuf,
    quarantined: u32,
    masters_removed: u32,
    skipped: u32,
    errors: Vec<String>,
}

impl Repair<'_> {
    fn error(&mut self, text: String) {
        if self.errors.len() < 20 {
            self.errors.push(text);
        }
    }

    /// Whether a running call uses the checkout `rel`: then it is passed over, and counted.
    fn in_use(&mut self, rel: &str) -> bool {
        let live = self.ctx.live_overlaps(rel);
        if live {
            self.skipped = self.skipped.saturating_add(1);
        }
        live
    }

    /// Sets aside every agent's checkout that git cannot use.
    fn agents(&mut self, workspace: &Path) {
        for (work, rel) in agents_checkouts(workspace) {
            if self.in_use(&rel) {
                continue;
            }
            let git = self.tool.git_dir_for(&work);
            if let Err(why) = usable(&work, &git) {
                match self.set_aside(&work, &rel, &git, &why) {
                    Ok(()) => self.quarantined = self.quarantined.saturating_add(1),
                    Err(e) => self.error(e),
                }
            }
        }
    }

    /// Moves the work tree (never a link: only real folders are found, and
    /// `rename` does not follow its leaf) into the quarantine folder. Nothing is
    /// deleted: the manifest keeps where it came from and where its git dir is.
    fn set_aside(&mut self, work: &Path, rel: &str, git: &Path, why: &str) -> Result<(), String> {
        let dest = self.quarantine.join(rel);
        std::fs::create_dir_all(dest.parent().unwrap_or(&self.quarantine))
            .map_err(|e| format!("{rel}: cannot make the quarantine folder: {e}"))?;
        let manifest = json!({
            "original": rel,
            "git_dir": arg(git),
            "reason": why,
            "at_ms": unix_ms(),
        });
        std::fs::rename(work, &dest).map_err(|e| format!("{rel}: cannot quarantine the checkout: {e}"))?;
        let manifest_path = self.quarantine.join(format!("{rel}.manifest.json"));
        if let Some(parent) = manifest_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&manifest_path, manifest.to_string()) {
            self.error(format!("{rel}: cannot write the quarantine manifest: {e}"));
        }
        self.set_git_dir_aside(git);
        Ok(())
    }

    /// Keeps the git directory with the quarantined work tree when it can be
    /// moved; if not, it stays where it is and the manifest names it.
    fn set_git_dir_aside(&self, git: &Path) {
        let git_dirs = self.quarantine.join("git-dirs");
        let aside = git_dirs.join(git.file_name().map_or_else(|| "checkout.git".into(), std::ffi::OsString::from));
        if plain(git).starts_with(&self.git_dirs_root)
            && std::fs::create_dir_all(&git_dirs).is_ok()
            && std::fs::rename(git, &aside).is_err()
        {
            tracing::debug!(path = %git.display(), "left a quarantined checkout's git directory in place");
        }
    }

    /// Controller-owned read-only checkouts: an unusable one is removed and rebuilt by the
    /// next read preparation.
    async fn masters(&mut self, workspace: &Path) {
        for (work, rel) in masters_checkouts(workspace) {
            if self.in_use(&rel) {
                continue;
            }
            let git = self.tool.git_dir_for(&work);
            if usable(&work, &git).is_err() {
                self.remove_master(&work, &rel, &git).await;
            }
        }
    }

    async fn remove_master(&mut self, work: &Path, rel: &str, git: &Path) {
        if let Err(e) = remove_entry(work).await {
            self.error(format!("{rel}: cannot remove the unusable read-only checkout: {e}"));
            return;
        }
        if plain(git).starts_with(&self.git_dirs_root)
            && !plain(git).starts_with(self.git_dirs_root.join("agents"))
            && remove_entry(git).await.is_err()
        {
            self.error(format!("{rel}: cannot remove its git directory"));
        }
        self.masters_removed = self.masters_removed.saturating_add(1);
    }
}
