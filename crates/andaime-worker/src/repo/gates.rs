//! The checkouts of the merge gate, and all that a deleted project had: removed under guard.

use super::RepoTool;
use super::git_dir::git_dir_for_sync;
use super::remove::{collect_dirs_sync, remove_entry_sync, remove_gate_checkout};
use super::shape::{
    PROJECT_ROOTS, check_no_links, gate_clean_shape, plain, relative_dir, valid_agent_name, valid_project,
};
use andaime_tools::ToolCtx;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

impl RepoTool {
    /// Removes one gate checkout tree and its git directory, guarded: only the gate roots are
    /// accepted, links and escapes are refused, a directory any running call uses is refused,
    /// and the tree must be at least `min_age_secs` old (0 disables the age check). One that is younger stays, and the
    /// answer says so: whoever asks comes back later.
    pub(super) async fn clean_gate(&self, dir: &str, min_age_secs: u32, ctx: &ToolCtx) -> Result<Value, String> {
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
                return Ok(json!({"cleaned": false, "existed": true, "young": true}));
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
    pub(super) async fn forget(
        &self,
        project: Option<&str>,
        agents: Option<&str>,
        ctx: &ToolCtx,
    ) -> Result<Value, String> {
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
    pub(super) async fn sweep_gates(&self, min_age_secs: u32, ctx: &ToolCtx) -> Value {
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
                    Ok(v) if v.get("young").is_some() => skipped = skipped.saturating_add(1),
                    Ok(_) => {}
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
}

#[cfg(test)]
#[path = "gates_tests.rs"]
mod tests;
