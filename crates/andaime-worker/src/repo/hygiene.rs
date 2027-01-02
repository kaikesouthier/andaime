//! Disk hygiene on a worker: git directories and folders nobody can use any more.
//!
//! Every checkout has a git directory named after the hash of its work tree's path. When the work
//! tree is gone (a checkout removed by hand, a crashed cleanup, a quarantined folder) its git
//! directory stays behind and can hold gigabytes of packs. This sweep finds those orphans by
//! walking the workspace's checkout shapes, and never removes a git directory whose work tree
//! exists, whose checkout is held in `.andaime-held`, or which a repo call has claimed.
//! It also removes half-made git directories nobody is working on, and empty agent or task
//! folders that no call uses.

use super::RepoTool;
use super::git_dir::{HALF_MADE, work_tree_hash};
use super::hold::{Claims, HELD};
use super::remove::remove_entry_sync;
use super::shape::plain;
use andaime_tools::LiveCalls;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::PoisonError;
use std::time::Duration;

/// How long an orphaned git directory (or half-made one) must be untouched before it goes.
pub(crate) const ORPHAN_AGE: Duration = Duration::from_secs(30 * 60);
/// The same while the disk is short, so room is given back sooner.
pub(crate) const ORPHAN_AGE_PRESSURE: Duration = Duration::from_secs(5 * 60);

/// What one sweep removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Swept {
    pub(crate) git_dirs: u32,
    pub(crate) partials: u32,
    pub(crate) empty_dirs: u32,
}

impl Swept {
    fn total(self) -> u32 {
        self.git_dirs.saturating_add(self.partials).saturating_add(self.empty_dirs)
    }
}

impl RepoTool {
    /// Removes orphaned git directories, half-made ones and empty agent folders, then sweeps the
    /// project stores. `aggressive` uses a shorter age threshold while the disk is short.
    pub(crate) async fn hygiene(&self, live: &LiveCalls, aggressive: bool) -> Swept {
        let workspace = plain(&self.workspace);
        let git_dirs = plain(&self.git_dirs);
        let claims = std::sync::Arc::clone(&self.claims);
        let live = live.clone();
        let min_age = if aggressive { ORPHAN_AGE_PRESSURE } else { ORPHAN_AGE };
        let swept = tokio::task::spawn_blocking(move || sweep_sync(&workspace, &git_dirs, &claims, &live, min_age))
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "the workspace disk sweep did not finish");
                Swept::default()
            });
        if swept.total() > 0 {
            tracing::info!(
                git_dirs = swept.git_dirs,
                partials = swept.partials,
                empty_dirs = swept.empty_dirs,
                "removed stale folders from the workspace"
            );
        }
        self.sweep_stores().await;
        swept
    }
}

/// One sweep over `workspace` and `git_dirs`; `min_age` protects recent folders.
fn sweep_sync(workspace: &Path, git_dirs: &Path, claims: &Claims, live: &LiveCalls, min_age: Duration) -> Swept {
    let expected = expected_keys(workspace);
    let claimed = claims.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut swept = Swept::default();
    sweep_git_folder(git_dirs, &expected, &claimed, min_age, &mut swept);
    sweep_agent_git_dirs(git_dirs, &expected, &claimed, live, min_age, &mut swept);
    let half_made = git_dirs.join("half-made");
    if real_dir(&half_made) && old_enough(&half_made, min_age) && remove_entry_sync(&half_made).is_ok() {
        swept.empty_dirs = swept.empty_dirs.saturating_add(1);
    }
    sweep_empty_workspace(workspace, live, min_age, &mut swept);
    sweep_empty_preflights(workspace, live, min_age, &mut swept);
    swept
}

/// The hash of every work tree that still exists in the workspace, plus the hash of every
/// checkout held in `.andaime-held`. A git directory whose hash is in this set is not an orphan.
fn expected_keys(workspace: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    held_keys(workspace, &mut keys);
    let Ok(entries) = std::fs::read_dir(workspace) else { return keys };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // The worker's own folders hold either held checkouts (counted above) or quarantined
        // ones whose git directory moved with them. Everything else is a checkout root.
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !real_dir(&path) {
            continue;
        }
        let deepest = if name == "preflight" { 3 } else { 2 };
        collect_hashes(&path, 0, deepest, &mut keys);
    }
    keys
}

/// Adds the hashes of the real folders below `dir` down to `deepest`, the folder itself at depth 0.
fn collect_hashes(dir: &Path, depth: usize, deepest: usize, keys: &mut HashSet<String>) {
    if depth >= 1 {
        keys.insert(work_tree_hash(dir));
    }
    if depth == deepest {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if real_dir(&path) {
            collect_hashes(&path, depth + 1, deepest, keys);
        }
    }
}

/// The hash names held in `.andaime-held`, from their folders and their `.path` sidecars.
fn held_keys(workspace: &Path, keys: &mut HashSet<String>) {
    let held = workspace.join(HELD);
    let Ok(entries) = std::fs::read_dir(&held) else { return };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let key = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            name
        } else if let Some(key) = name.strip_suffix(".path") {
            key
        } else {
            continue;
        };
        if valid_key(key) {
            keys.insert(key.to_owned());
        }
    }
}

fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_hexdigit())
}

fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

fn old_enough(path: &Path, min_age: Duration) -> bool {
    if min_age.is_zero() {
        return true;
    }
    std::fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= min_age)
}

fn is_claimed(claimed: &HashSet<OsString>, key: &str) -> bool {
    claimed.contains(OsStr::new(key))
}

/// Removes unclaimed orphan `<hash>.git` folders and stale `<hash>.git.partial` ones directly
/// under `folder`.
fn sweep_git_folder(
    folder: &Path,
    expected: &HashSet<String>,
    claimed: &HashSet<OsString>,
    min_age: Duration,
    swept: &mut Swept,
) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let half = format!(".{HALF_MADE}");
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = entry.path();
        if let Some(key) = name.strip_suffix(&half) {
            if valid_key(key)
                && !is_claimed(claimed, key)
                && old_enough(&path, min_age)
                && remove_entry_sync(&path).is_ok()
            {
                swept.partials = swept.partials.saturating_add(1);
            }
        } else if let Some(key) = name.strip_suffix(".git")
            && valid_key(key)
            && !expected.contains(key)
            && !is_claimed(claimed, key)
            && old_enough(&path, min_age)
            && remove_entry_sync(&path).is_ok()
        {
            swept.git_dirs = swept.git_dirs.saturating_add(1);
        }
    }
}

fn sweep_agent_git_dirs(
    git_dirs: &Path,
    expected: &HashSet<String>,
    claimed: &HashSet<OsString>,
    live: &LiveCalls,
    min_age: Duration,
    swept: &mut Swept,
) {
    let agents = git_dirs.join("agents");
    let Ok(entries) = std::fs::read_dir(&agents) else { return };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !real_dir(&path) {
            continue;
        }
        sweep_git_folder(&path, expected, claimed, min_age, swept);
        let Some(agent) = entry.file_name().into_string().ok() else { continue };
        let rel = format!("agents/{agent}");
        if is_empty_dir(&path) && !live.overlaps(&rel) && std::fs::remove_dir(&path).is_ok() {
            swept.empty_dirs = swept.empty_dirs.saturating_add(1);
        }
    }
}

/// Removes empty task folders and empty agent folders that no call uses.
fn sweep_empty_workspace(workspace: &Path, live: &LiveCalls, min_age: Duration, swept: &mut Swept) {
    let agents = workspace.join("agents");
    let Ok(entries) = std::fs::read_dir(&agents) else { return };
    for entry in entries.filter_map(Result::ok) {
        let agent_path = entry.path();
        if !real_dir(&agent_path) {
            continue;
        }
        let Some(agent) = entry.file_name().into_string().ok() else { continue };
        if !valid_agent(&agent) {
            continue;
        }
        let mut task_left = false;
        if let Ok(tasks) = std::fs::read_dir(&agent_path) {
            for task in tasks.filter_map(Result::ok) {
                let task_path = task.path();
                if !real_dir(&task_path) {
                    continue;
                }
                let Some(name) = task.file_name().into_string().ok() else { continue };
                let rel = format!("agents/{agent}/{name}");
                if is_empty_dir(&task_path)
                    && !live.overlaps(&rel)
                    && old_enough(&task_path, min_age)
                    && std::fs::remove_dir(&task_path).is_ok()
                {
                    swept.empty_dirs = swept.empty_dirs.saturating_add(1);
                } else {
                    task_left = true;
                }
            }
        }
        let agent_rel = format!("agents/{agent}");
        if !task_left
            && is_empty_dir(&agent_path)
            && !live.overlaps(&agent_rel)
            && old_enough(&agent_path, min_age)
            && std::fs::remove_dir(&agent_path).is_ok()
        {
            swept.empty_dirs = swept.empty_dirs.saturating_add(1);
        }
    }
}

/// Removes the tasks' folders under `preflight/<project>` whose checkouts are all gone. Seen live: 3,700 of them on
/// one worker.
fn sweep_empty_preflights(workspace: &Path, live: &LiveCalls, min_age: Duration, swept: &mut Swept) {
    let folders = |of: &Path| -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(of) else { return Vec::new() };
        entries.filter_map(Result::ok).map(|entry| entry.path()).filter(|path| real_dir(path)).collect()
    };
    for project in folders(&workspace.join("preflight")) {
        for task in folders(&project) {
            let Ok(rel) = task.strip_prefix(workspace) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            // A folder that is not empty is not removed, whoever fills it in this moment.
            if !live.overlaps(&rel) && old_enough(&task, min_age) && std::fs::remove_dir(&task).is_ok() {
                swept.empty_dirs = swept.empty_dirs.saturating_add(1);
            }
        }
    }
}

fn valid_agent(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

#[cfg(test)]
#[path = "hygiene_tests.rs"]
mod tests;
