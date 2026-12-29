//! [`PathGuard`]: the locations tools must never touch, and the one way a tool turns a path from
//! the model into a path on disk.
//!
//! The guard keeps tools out of the worker's own files (its key, its journal). For a sandboxed
//! agent it is also confined to the agent's folder ([`PathGuard::confined`]): every path must
//! stay inside it once symbolic links are followed, since the agent's shell can make a link to
//! anywhere. Without confinement it is a guard against mistakes, not a sandbox: `shell` runs as
//! the worker's user and can read anything that user can.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, MAIN_SEPARATOR_STR, Path, PathBuf, Prefix};

/// The most symbolic links followed while resolving one path, as on Linux.
const MAX_LINKS: usize = 40;

/// Whether names compare without regard to case: the default file systems of Windows and macOS
/// do. Folding on a case-sensitive volume only refuses more, never less.
const FOLD_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// Why the guard refused a path.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GuardError {
    #[error("the path is empty")]
    Empty,
    #[error("the path contains a NUL byte")]
    Nul,
    #[error("the path {0} begins or ends with a quotation mark, and there is no such file: leave the mark out")]
    Quoted(String),
    #[error("{} is not an absolute path", .0.display())]
    NotAbsolute(PathBuf),
    #[error("{} is in a location the tools may not access", .0.display())]
    Forbidden(PathBuf),
    #[error("{} is outside {}, the only folder these tools may access", path.display(), root.display())]
    Outside { path: PathBuf, root: PathBuf },
    #[error("too many levels of symbolic links in {}", .0.display())]
    LinkLoop(PathBuf),
    #[error("cannot read the symbolic link {}: {source}", path.display())]
    Link {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Roots the tools must never touch, optionally the one root they must stay in, and path
/// resolution that enforces them.
#[derive(Clone, Debug, Default)]
pub struct PathGuard {
    /// Each forbidden root in comparison form, both as given and with its symbolic links
    /// resolved, so a path is refused whichever way it names the root.
    roots: Vec<Key>,
    /// When confined: the only root allowed, with its links resolved.
    allowed: Option<Allowed>,
}

/// The root a confined guard keeps paths in.
#[derive(Clone, Debug)]
struct Allowed {
    /// On disk, links resolved.
    root: PathBuf,
    key: Key,
    /// An absolute path that names `root`, such as `/work` inside a container.
    alias: Option<String>,
}

/// A path as a list of comparable components.
type Key = Vec<OsString>;

impl PathGuard {
    /// A guard refusing `forbidden` and everything below. Roots should be absolute; a relative
    /// root is taken relative to the process's working directory. Symbolic links in the roots are
    /// resolved once, here.
    #[must_use]
    pub fn new(forbidden: Vec<PathBuf>) -> Self {
        let mut roots = Vec::with_capacity(forbidden.len() * 2);
        for root in forbidden {
            if root.as_os_str().is_empty() {
                tracing::warn!("ignoring an empty forbidden root");
                continue;
            }
            let root = if root.is_absolute() {
                root
            } else {
                match std::env::current_dir() {
                    Ok(dir) => dir.join(root),
                    Err(e) => {
                        tracing::warn!(root = %root.display(), error = %e, "cannot make a forbidden root absolute");
                        root
                    }
                }
            };
            roots.push(key(&lexical(&root)));
            match real_path(&root) {
                Ok(real) => roots.push(key(&real)),
                Err(e) => tracing::warn!(root = %root.display(), error = %e, "cannot resolve a forbidden root"),
            }
        }
        roots.sort();
        roots.dedup();
        Self { roots, allowed: None }
    }

    /// Refuses to make the file `path`, given as `shown`, when that begins or ends with a
    /// quotation mark: a model put it around the name, and the file, and maybe its folder, would
    /// get a wrong one. A file that is there already is fine whatever its name.
    pub(crate) fn new_name(path: &Path, shown: &str) -> Result<(), GuardError> {
        let name = shown.trim();
        let quotes = ['"', '\'', '`'];
        if (name.starts_with(quotes) || name.ends_with(quotes)) && !path.exists() {
            return Err(GuardError::Quoted(name.to_owned()));
        }
        Ok(())
    }

    /// Resolves `path` (absolute, or relative to `cwd`) to the path on disk: `.` and `..` are
    /// applied and symbolic links in the part that exists are followed. Refuses the path when it
    /// lies in a forbidden root, whether the root is reached directly, through `..`, or through a
    /// link. Missing components are fine: `write` creates them.
    pub fn resolve(&self, cwd: &Path, path: &str) -> Result<PathBuf, GuardError> {
        let path = path.trim();
        if path.is_empty() {
            return Err(GuardError::Empty);
        }
        if path.contains('\0') {
            return Err(GuardError::Nul);
        }
        let joined = match self.through_alias(path) {
            Some(inside) => inside,
            None => cwd.join(path),
        };
        if !joined.is_absolute() {
            return Err(GuardError::NotAbsolute(joined));
        }
        let plain = lexical(&joined);
        let real = real_path(&joined)?;
        if self.is_denied(&plain) || self.is_denied(&real) {
            return Err(GuardError::Forbidden(plain));
        }
        if let Some(allowed) = &self.allowed
            && !key(&real).starts_with(&allowed.key)
        {
            return Err(GuardError::Outside { path: plain, root: allowed.root.clone() });
        }
        Ok(real)
    }

    /// A copy of this guard that also refuses every path outside `root` once links are
    /// followed: a link inside `root` that points out is refused too. `alias`, such as `/work`,
    /// is an absolute path that names `root` (where a container mounts it), so `/work/src` is
    /// `root/src`. Links in `root` itself are resolved here.
    #[must_use]
    pub fn confined(&self, root: &Path, alias: Option<&str>) -> Self {
        let root = real_path(root).unwrap_or_else(|_| lexical(root));
        let alias = alias.map(|a| a.trim_end_matches('/').to_owned()).filter(|a| a.starts_with('/'));
        Self { roots: self.roots.clone(), allowed: Some(Allowed { key: key(&root), root, alias }) }
    }

    /// The root a confined guard keeps paths in.
    #[must_use]
    pub fn allowed_root(&self) -> Option<&Path> {
        self.allowed.as_ref().map(|a| a.root.as_path())
    }

    /// `path` on disk when it starts with the confined root's alias (`/work`, `/work/x`).
    fn through_alias(&self, path: &str) -> Option<PathBuf> {
        let allowed = self.allowed.as_ref()?;
        let rest = path.strip_prefix(allowed.alias.as_deref()?)?;
        if rest.is_empty() {
            return Some(allowed.root.clone());
        }
        let rest = rest.strip_prefix('/')?;
        let mut out = allowed.root.clone();
        // Joined part by part: `rest` is relative, so it can never replace the root, and `..`
        // is applied by the resolution that follows, like any other path.
        out.extend(rest.split('/').filter(|p| !p.is_empty()));
        Some(out)
    }

    /// Whether `path`, taken as it is, lies in a forbidden root, or outside the confined root.
    /// No links are followed: walks use this for entries below a root that
    /// [`PathGuard::resolve`] already resolved.
    #[must_use]
    pub fn is_forbidden(&self, path: &Path) -> bool {
        self.is_denied(path) || self.allowed.as_ref().is_some_and(|a| !key(path).starts_with(&a.key))
    }

    /// Whether `path` lies in a forbidden root.
    fn is_denied(&self, path: &Path) -> bool {
        let candidate = key(path);
        self.roots.iter().any(|root| candidate.starts_with(root))
    }
}

/// One step of resolving a path.
enum Part {
    /// A prefix or root, which restarts the path.
    Base(PathBuf),
    Up,
    Name(OsString),
}

fn parts(path: &Path) -> impl DoubleEndedIterator<Item = Part> + '_ {
    path.components().filter_map(|c| match c {
        Component::Prefix(p) => Some(Part::Base(PathBuf::from(p.as_os_str()))),
        Component::RootDir => Some(Part::Base(PathBuf::from(MAIN_SEPARATOR_STR))),
        Component::CurDir => None,
        Component::ParentDir => Some(Part::Up),
        Component::Normal(name) => Some(Part::Name(name.to_os_string())),
    })
}

/// `path` with every symbolic link in its existing part followed, component by component, the
/// way the kernel walks it: `link/..` is the parent of the link's target, not the directory that
/// holds the link. Components that do not exist are kept as they are.
fn real_path(path: &Path) -> Result<PathBuf, GuardError> {
    let mut out = PathBuf::new();
    // Still to walk, in reverse order: the next component is at the end.
    let mut todo: Vec<Part> = parts(path).rev().collect();
    let mut links = 0usize;
    while let Some(part) = todo.pop() {
        match part {
            Part::Base(base) => out.push(base),
            Part::Up => {
                out.pop();
            }
            Part::Name(name) => {
                let next = out.join(&name);
                let is_link = std::fs::symlink_metadata(&next).is_ok_and(|m| m.file_type().is_symlink());
                if !is_link {
                    out = next;
                    continue;
                }
                links += 1;
                if links > MAX_LINKS {
                    return Err(GuardError::LinkLoop(path.to_path_buf()));
                }
                let target = std::fs::read_link(&next).map_err(|source| GuardError::Link { path: next, source })?;
                // A relative target continues from the link's directory, which `out` still is;
                // an absolute one restarts from its root.
                todo.extend(parts(&target).rev());
            }
        }
    }
    Ok(out)
}

/// `path` with `.` and `..` applied by name only (`..` at the root stays at the root).
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in parts(path) {
        match part {
            Part::Base(base) => out.push(base),
            Part::Up => {
                out.pop();
            }
            Part::Name(name) => out.push(name),
        }
    }
    out
}

/// `path` in comparison form: Windows drive and UNC prefixes in one spelling (`\\?\C:` is `C:`),
/// names case-folded where the file system ignores case.
fn key(path: &Path) -> Key {
    path.components()
        .filter_map(|c| match c {
            Component::Prefix(p) => Some(prefix_key(p.kind(), p.as_os_str())),
            Component::RootDir => Some(OsString::from("/")),
            Component::CurDir => None,
            Component::ParentDir => Some(OsString::from("..")),
            Component::Normal(name) => Some(fold(name)),
        })
        .collect()
}

fn prefix_key(kind: Prefix<'_>, raw: &OsStr) -> OsString {
    match kind {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
            OsString::from(format!("{}:", char::from(drive.to_ascii_uppercase())))
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            let mut s = OsString::from(r"\\");
            s.push(fold(server));
            s.push(r"\");
            s.push(fold(share));
            s
        }
        Prefix::Verbatim(_) | Prefix::DeviceNS(_) => fold(raw),
    }
}

fn fold(name: &OsStr) -> OsString {
    if FOLD_CASE { OsString::from(name.to_string_lossy().to_lowercase()) } else { name.to_os_string() }
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;
