//! The names and folders a call may give.

use std::path::{Component, Path, PathBuf};

/// A branch name the repo tool accepts: `main`, or `task/<id>` and `gate/<id>`.
pub(super) fn valid_branch(b: &str) -> bool {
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

pub(super) fn valid_project(p: &str) -> bool {
    (1..=64).contains(&p.len())
        && !p.starts_with('.')
        && p.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// A folder below the workspace: relative, plain parts only.
pub(super) fn relative_dir(dir: &str) -> Result<&Path, String> {
    let p = Path::new(dir);
    let plain = !dir.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)));
    if plain { Ok(p) } else { Err(format!("`{dir}` must be a relative folder without `..`")) }
}

/// Whether `rel` is one of the gate checkout paths `clean_gate` may remove: the new roots (with
/// one folder under the project, or one under the task for preflight) and exactly the legacy
/// `gate/<project>`. Everything else (`gate` itself, `gate-attempts` itself, other roots, deeper
/// nesting) is refused.
pub(super) fn gate_clean_shape(rel: &Path) -> Result<(), String> {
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
pub(super) const PROJECT_ROOTS: [&str; 9] = [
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
pub(super) fn valid_agent_name(agent: &str) -> bool {
    (1..=64).contains(&agent.len())
        && !agent.starts_with('.')
        && !agent.to_ascii_lowercase().ends_with(".git")
        && agent.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `rel` is one of the agent checkout paths the guarded cleanup may remove:
/// `agents/<agent>/<task>` exactly (nothing deeper, nothing under the gate roots).
pub(super) fn agent_clean_shape(rel: &Path) -> Result<(), String> {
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
pub(super) fn readonly_shape(rel: &Path, project: &str) -> Result<(), String> {
    let parts: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or_default()).collect();
    let allowed = match parts.as_slice() {
        ["masters", p, name] => valid_project(project) && *p == project && valid_project(name),
        _ => false,
    };
    if allowed { Ok(()) } else { Err(format!("`{}` is not a read-only checkout path Andaime manages", rel.display())) }
}

/// Refuses a path with any symbolic link on the way from `workspace`, including its leaf.
pub(super) fn check_no_links(workspace: &Path, rel: &Path) -> Result<(), String> {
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

/// A commit named by its full or abbreviated hash: never an option or a revision expression.
pub(super) fn check_commit(c: &str) -> Result<(), String> {
    if (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("`{c}` is not a commit hash"))
    }
}

pub(super) fn check_branch(b: &str) -> Result<(), String> {
    if valid_branch(b) { Ok(()) } else { Err(format!("`{b}` is not a branch the repo tool uses")) }
}

/// `path` without a Windows verbatim prefix (`\\?\C:\x` is `C:\x`); other paths as they are.
pub(super) fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
#[path = "shape_tests.rs"]
mod tests;
