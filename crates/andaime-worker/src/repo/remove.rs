//! Taking folders away without following a link.

use super::git_dir::{HALF_MADE, git_dir_for_sync};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// Every `<project>/<name>` folder two levels under `root`, never following a link. A missing or
/// unreadable root is simply empty.
pub(super) fn read_dir_no_links(root: &Path) -> Option<Vec<(PathBuf, String, String)>> {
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

/// Removes a gate checkout and its git directory, with those of the checkouts inside it (each a
/// folder named after its work tree), on a blocking thread: installed packages are tens of
/// thousands of files. Stops between two of them once the call has `ended`.
pub(super) fn remove_gate_checkout(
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
pub(super) fn collect_dirs_sync(root: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let folders = entries.filter_map(Result::ok).filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()));
            stack.extend(folders.map(|entry| entry.path()));
        }
        out.push(dir);
    }
}

pub(super) fn remove_entry_sync(path: &Path) -> std::io::Result<()> {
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

/// Removes `path` whatever it is, without following a link; nothing there is fine.
pub(super) async fn remove_entry(path: &Path) -> std::io::Result<()> {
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
