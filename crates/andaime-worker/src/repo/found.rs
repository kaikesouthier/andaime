//! The checkouts that lie in the workspace, and why git could not use one of them.

use super::git_dir::git_dir_layout;
use super::remove::read_dir_no_links;
use super::shape::{agent_clean_shape, valid_agent_name, valid_project};
use std::path::{Path, PathBuf};

/// A folder, and no link to one.
fn real_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// Every agent's checkout with its path in the workspace (`agents/<agent>/<task>`), each looked for
/// once the one before it is done with. Links are never followed, and what cannot be read is left out.
pub(super) fn agents_checkouts(workspace: &Path) -> impl Iterator<Item = (PathBuf, String)> {
    let agents = std::fs::read_dir(workspace.join("agents")).into_iter().flatten().filter_map(Result::ok);
    let agents = agents.filter(|agent| real_folder(&agent.path())).filter_map(|agent| {
        let name = agent.file_name().to_str().map(str::to_owned).filter(|name| valid_agent_name(name))?;
        Some((name, std::fs::read_dir(agent.path()).ok()?))
    });
    agents.flat_map(|(agent, tasks)| {
        tasks.filter_map(Result::ok).filter(|task| real_folder(&task.path())).filter_map(move |task| {
            let rel = format!("agents/{agent}/{}", task.file_name().to_str()?);
            agent_clean_shape(Path::new(&rel)).is_ok().then(|| (task.path(), rel))
        })
    })
}

/// Every controller-owned read-only checkout of main with its path in the workspace
/// (`masters/<project>/<name>`).
pub(super) fn masters_checkouts(workspace: &Path) -> impl Iterator<Item = (PathBuf, String)> {
    let entries = read_dir_no_links(&workspace.join("masters")).unwrap_or_default().into_iter();
    entries
        .filter(|(_, project, name)| valid_project(project) && valid_project(name))
        .map(|(path, project, name)| (path, format!("masters/{project}/{name}")))
}

/// Whether git can use the checkout at `work` with the git directory `git`, without running git.
///
/// # Errors
/// Why it cannot.
pub(super) fn usable(work: &Path, git: &Path) -> Result<(), String> {
    if let Err(e) = std::fs::read_dir(work) {
        return Err(format!("the work tree cannot be read: {e}"));
    }
    if !real_folder(git) {
        return Err("no usable git directory".to_owned());
    }
    git_dir_layout(git)
}
