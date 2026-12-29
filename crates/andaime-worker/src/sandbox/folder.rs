//! The agent's folder: inside the workspace, its own, and never a link.

use super::{SandboxError, Sandboxes, WORK_DIR, lock};
use crate::repo::CONTAINER_GIT_DIRS;
use andaime_proto::{DEFAULT_IMAGE, Network, Sandbox, gate_sandbox_name};
use std::path::{Component, Path, PathBuf};

impl Sandboxes {
    /// The folder of `sandbox`'s agent: `agents/<name>` in the workspace, created if missing.
    /// The controller names it too (`sandbox.dir`); anything but exactly that is refused, so an
    /// agent never reaches another's folder, nor the one that holds them all. Or the gate
    /// checkout the sandbox is named after, which must be there.
    ///
    /// # Errors
    /// `sandbox.dir` is not the sandbox's own folder, or the folder is not usable.
    pub fn folder_of(&self, sandbox: &Sandbox) -> Result<PathBuf, SandboxError> {
        if sandbox.dir == agent_dir(&sandbox.name) {
            return self.agent_root(&sandbox.dir);
        }
        if gate_sandbox_name(&sandbox.dir).as_ref() != Some(&sandbox.name) {
            return Err(SandboxError::NotItsFolder { name: sandbox.name.clone(), dir: sandbox.dir.clone() });
        }
        let root = self.own_folder(&sandbox.dir, false)?;
        lock(&self.gates).insert(sandbox.name.clone(), root.clone());
        Ok(root)
    }

    /// The agent folder `dir` (relative to the workspace), created if missing.
    ///
    /// # Errors
    /// `dir` is not a plain relative folder, or the folder is not usable.
    pub fn agent_root(&self, dir: &str) -> Result<PathBuf, SandboxError> {
        self.own_folder(dir, true)
    }

    /// The folder `dir` of a sandbox (relative to the workspace). It must be a real
    /// folder: no component may be a link, since the container mounts it and the file tools are
    /// confined to it. It must not hold the worker's own files, nor lie among them.
    ///
    /// # Errors
    /// `dir` is not a plain relative folder, or the folder is not usable.
    fn own_folder(&self, dir: &str, create: bool) -> Result<PathBuf, SandboxError> {
        let probe = Sandbox { dir: dir.to_owned(), ..placeholder() };
        probe.validate()?;
        let expected = dir.split('/').fold(self.workspace.clone(), |path, part| path.join(part));
        let folder = |problem: String| SandboxError::Folder { path: expected.clone(), problem };
        if create {
            std::fs::create_dir_all(&expected).map_err(|e| folder(format!("cannot be created: {e}")))?;
        }
        let real = std::fs::canonicalize(&expected).map_err(|e| folder(format!("cannot be resolved: {e}")))?;
        if real != expected {
            return Err(folder(format!("is a link (to {}); it must be a real folder", real.display())));
        }
        if self.data_dir.starts_with(&real) || real.starts_with(&self.data_dir) {
            return Err(folder("overlaps the worker's data directory".to_owned()));
        }
        Ok(real)
    }

    /// The git directories the sandbox gets to see, read-only, and where. For an agent, those of
    /// all checkouts in its folder (the folder is made if missing); for a gate checkout, its own,
    /// if it has one, where the worker has it: its `.git` file names that path.
    pub(super) fn git_dirs_of(
        &self,
        sandbox: &Sandbox,
        root: &Path,
    ) -> Result<Option<(PathBuf, String)>, SandboxError> {
        if self.is_gate(&sandbox.name) {
            let git = crate::repo::git_dir_of(&self.data_dir, &self.workspace, root);
            if !git.is_dir() {
                return Ok(None);
            }
            let shown = mountable(&git)?.to_owned();
            return Ok(Some((git, shown)));
        }
        let path = crate::repo::agent_git_dirs(&self.data_dir, &sandbox.name);
        std::fs::create_dir_all(&path).map_err(|e| SandboxError::Folder {
            path: path.clone(),
            problem: format!("(for the agent's git directories) cannot be created: {e}"),
        })?;
        Ok(Some((path, CONTAINER_GIT_DIRS.to_owned())))
    }
}

/// The folder of the agent `name`, relative to the workspace.
#[must_use]
pub fn agent_dir(name: &str) -> String {
    format!("agents/{name}")
}

/// A sandbox with valid fields, for checking one field at a time.
pub(super) fn placeholder() -> Sandbox {
    Sandbox {
        name: "agent".to_owned(),
        dir: "agent".to_owned(),
        image: DEFAULT_IMAGE.to_owned(),
        cpus: 1.0,
        memory_mb: 1024,
        pids: 256,
        network: Network::Disabled,
        egress: None,
    }
}

/// The uid and gid that own the agent's folder: the user its commands run as.
#[cfg(unix)]
pub(super) fn owner(root: &Path) -> Result<(u32, u32), SandboxError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(root)
        .map_err(|e| SandboxError::Folder { path: root.to_owned(), problem: format!("cannot be read: {e}") })?;
    let (uid, gid) = (meta.uid(), meta.gid());
    if uid == 0 || uid == 65_534 {
        return Err(SandboxError::Folder {
            path: root.to_owned(),
            problem: format!("is owned by uid {uid}; its commands would run as that user, which is not allowed"),
        });
    }
    Ok((uid, gid))
}

#[cfg(not(unix))]
pub(super) fn owner(_root: &Path) -> Result<(u32, u32), SandboxError> {
    Err(SandboxError::Unsupported)
}

/// What tells the folder `root` from another made later at the same path: a container mounts the
/// folder itself, not the path, and would go on showing one that was deleted.
#[cfg(unix)]
pub(super) fn folder_id(root: &Path) -> String {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(root).map_or_else(
        |_| "-".to_owned(),
        |meta| {
            let made = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            format!("{}.{}", meta.ino(), made.unwrap_or_default().as_nanos())
        },
    )
}

#[cfg(not(unix))]
pub(super) fn folder_id(_root: &Path) -> String {
    "-".to_owned()
}

/// `path` as a Docker mount option takes it.
///
/// # Errors
/// It cannot be written in one.
pub(crate) fn mountable(path: &Path) -> Result<&str, SandboxError> {
    path.to_str().filter(|s| s.starts_with('/') && !s.contains([',', '"', '\n', '\r'])).ok_or_else(|| {
        SandboxError::Folder {
            path: path.to_owned(),
            problem: "must be an absolute path without commas, quotes or line breaks to be mounted".to_owned(),
        }
    })
}

/// `host` (a directory inside `root`) as the container sees it, below [`WORK_DIR`].
pub(crate) fn container_path(root: &Path, host: &Path) -> Option<String> {
    let rest = host.strip_prefix(root).ok()?;
    let mut out = WORK_DIR.to_owned();
    for part in rest.components() {
        let Component::Normal(name) = part else { return None };
        out.push('/');
        out.push_str(name.to_str()?);
    }
    Some(out)
}

#[cfg(test)]
#[path = "folder_tests.rs"]
mod tests;
