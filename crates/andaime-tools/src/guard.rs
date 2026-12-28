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
mod tests {
    use super::*;
    use crate::testutil::real_dir;

    #[test]
    fn relative_paths_resolve_against_cwd_and_dots_are_applied() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        std::fs::create_dir(cwd.join("src")).unwrap();
        let guard = PathGuard::default();
        assert_eq!(guard.resolve(&cwd, "src/main.rs").unwrap(), cwd.join("src").join("main.rs"));
        assert_eq!(guard.resolve(&cwd, "./src/../a/./b.txt").unwrap(), cwd.join("a").join("b.txt"));
        assert_eq!(guard.resolve(&cwd, ".").unwrap(), cwd);
        assert_eq!(guard.resolve(&cwd, "  src  ").unwrap(), cwd.join("src"), "surrounding whitespace is trimmed");
        // Missing directories are fine: `write` creates them.
        assert_eq!(guard.resolve(&cwd, "new/dir/f.txt").unwrap(), cwd.join("new").join("dir").join("f.txt"));
    }

    #[test]
    fn absolute_paths_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        let target = real_dir(other.path()).join("x.txt");
        let resolved = PathGuard::default().resolve(&cwd, target.to_str().unwrap()).unwrap();
        assert_eq!(resolved, target);
    }

    #[test]
    fn forbidden_roots_and_everything_below_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        let data = cwd.join("data");
        std::fs::create_dir(&data).unwrap();
        let guard = PathGuard::new(vec![data.clone()]);
        for path in ["data", "data/key.pem", "data/missing/deeper", "./data", "src/../data/x", "data/."] {
            let err = guard.resolve(&cwd, path).unwrap_err();
            assert!(matches!(err, GuardError::Forbidden(_)), "{path}: {err}");
        }
        assert!(guard.resolve(&cwd, data.to_str().unwrap()).is_err(), "absolute spelling too");
        assert!(guard.resolve(&cwd, "src/data/x").is_ok());
        assert!(guard.resolve(&cwd, "data2/x").is_ok(), "a shared name prefix is not containment");
        assert!(guard.resolve(&data, "..").is_ok(), "leaving the root is fine");
        let msg = guard.resolve(&cwd, "data/key.pem").unwrap_err().to_string();
        assert!(msg.contains("may not access") && msg.contains("key.pem"), "{msg}");
    }

    #[test]
    fn walks_check_entries_without_resolving() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        let guard = PathGuard::new(vec![cwd.join("data")]);
        assert!(guard.is_forbidden(&cwd.join("data")));
        assert!(guard.is_forbidden(&cwd.join("data").join("x")));
        assert!(!guard.is_forbidden(&cwd.join("database")));
        assert!(!guard.is_forbidden(&cwd));
        assert!(!PathGuard::default().is_forbidden(&cwd));
    }

    #[test]
    fn empty_nul_and_relative_inputs_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        let guard = PathGuard::default();
        assert!(matches!(guard.resolve(&cwd, ""), Err(GuardError::Empty)));
        assert!(matches!(guard.resolve(&cwd, "   "), Err(GuardError::Empty)));
        assert!(matches!(guard.resolve(&cwd, "a\0b"), Err(GuardError::Nul)));
        assert!(matches!(guard.resolve(Path::new("relative/cwd"), "x"), Err(GuardError::NotAbsolute(_))));
    }

    #[test]
    fn an_empty_root_is_ignored_rather_than_refusing_everything() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        let guard = PathGuard::new(vec![PathBuf::new()]);
        assert!(guard.resolve(&cwd, "x").is_ok());
    }

    /// A workspace with two agent folders and the worker's data directory beside them; the
    /// guard is confined to `agents/a` and may not touch `data`.
    fn confined_layout() -> (tempfile::TempDir, PathBuf, PathGuard) {
        let dir = tempfile::tempdir().unwrap();
        let root = real_dir(dir.path());
        for d in ["ws/agents/a/T-1", "ws/agents/b", "data"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("data/worker.key"), "secret").unwrap();
        let guard = PathGuard::new(vec![root.join("data")]).confined(&root.join("ws/agents/a"), Some("/work"));
        (dir, root, guard)
    }

    #[test]
    fn a_confined_guard_keeps_paths_in_its_root() {
        let (_dir, root, guard) = confined_layout();
        let a = root.join("ws/agents/a");
        let cwd = a.join("T-1");
        assert_eq!(guard.allowed_root(), Some(a.as_path()));
        assert_eq!(guard.resolve(&cwd, "src/main.rs").unwrap(), cwd.join("src").join("main.rs"));
        assert_eq!(guard.resolve(&cwd, "..").unwrap(), a);
        assert_eq!(guard.resolve(&cwd, a.to_str().unwrap()).unwrap(), a, "the root itself, absolute");
        for path in ["../..", "../../b", "../../b/x", "./../../a/../b", "../../../.."] {
            let err = guard.resolve(&cwd, path).unwrap_err();
            assert!(matches!(err, GuardError::Outside { .. }), "{path}: {err}");
        }
        let outside = root.join("ws/agents/b/x");
        let err = guard.resolve(&cwd, outside.to_str().unwrap()).unwrap_err();
        assert!(matches!(err, GuardError::Outside { .. }), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("the only folder these tools may access") && msg.contains("agents"), "{msg}");
        // The data directory stays forbidden whichever way it is named.
        let key = root.join("data/worker.key");
        assert!(guard.resolve(&cwd, key.to_str().unwrap()).is_err());
        assert!(guard.is_forbidden(&key));
        assert!(guard.is_forbidden(&root.join("ws/agents/b")), "walks skip what is outside");
        assert!(!guard.is_forbidden(&cwd.join("x")));
        assert!(!guard.is_forbidden(&a), "the root itself is inside");
    }

    #[test]
    fn the_alias_names_the_root_and_cannot_climb_out() {
        let (_dir, root, guard) = confined_layout();
        let a = root.join("ws/agents/a");
        let cwd = a.join("T-1");
        assert_eq!(guard.resolve(&cwd, "/work").unwrap(), a);
        assert_eq!(guard.resolve(&cwd, "/work/").unwrap(), a);
        assert_eq!(guard.resolve(&cwd, "/work/T-1/f.txt").unwrap(), cwd.join("f.txt"));
        assert_eq!(guard.resolve(&a, "/work//T-1/./x").unwrap(), cwd.join("x"));
        for path in ["/work/..", "/work/../b", "/work/T-1/../../b/x", "/work/../../../data/worker.key"] {
            let err = guard.resolve(&cwd, path).unwrap_err();
            assert!(matches!(err, GuardError::Outside { .. } | GuardError::Forbidden(_)), "{path}: {err}");
        }
        // Only the alias as a whole path part: `/workshop` is just another path, outside.
        assert!(matches!(guard.resolve(&cwd, "/workshop/x"), Err(GuardError::Outside { .. })));
        // An unconfined guard has no alias.
        assert!(PathGuard::default().through_alias("/work/x").is_none());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn case_differences_do_not_get_past_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = real_dir(dir.path());
        std::fs::create_dir(cwd.join("Data")).unwrap();
        let guard = PathGuard::new(vec![cwd.join("Data")]);
        assert!(matches!(guard.resolve(&cwd, "DATA/x"), Err(GuardError::Forbidden(_))));
        assert!(matches!(guard.resolve(&cwd, "data"), Err(GuardError::Forbidden(_))));
    }

    #[cfg(unix)]
    mod links {
        use super::*;
        use std::os::unix::fs::symlink;

        /// A workspace and a forbidden data directory beside it.
        fn layout() -> (tempfile::TempDir, PathBuf, PathBuf, PathGuard) {
            let dir = tempfile::tempdir().unwrap();
            let root = real_dir(dir.path());
            let work = root.join("work");
            let data = root.join("data");
            std::fs::create_dir_all(data.join("sub")).unwrap();
            std::fs::create_dir(&work).unwrap();
            std::fs::write(data.join("key.pem"), "secret").unwrap();
            let guard = PathGuard::new(vec![data.clone()]);
            (dir, work, data, guard)
        }

        #[test]
        fn a_link_into_a_forbidden_root_is_refused() {
            let (_dir, work, data, guard) = layout();
            symlink(&data, work.join("to-data")).unwrap();
            symlink(data.join("key.pem"), work.join("key")).unwrap();
            symlink("../data/sub", work.join("relative")).unwrap();
            for path in ["to-data", "to-data/key.pem", "key", "relative", "relative/new.txt"] {
                let err = guard.resolve(&work, path).unwrap_err();
                assert!(matches!(err, GuardError::Forbidden(_)), "{path}: {err}");
            }
        }

        #[test]
        fn dot_dot_after_a_link_leaves_the_target_not_the_link() {
            let (_dir, work, data, guard) = layout();
            symlink(data.join("sub"), work.join("sub-link")).unwrap();
            // The kernel resolves `sub-link/..` to `data`, so the guard must too.
            let err = guard.resolve(&work, "sub-link/../key.pem").unwrap_err();
            assert!(matches!(err, GuardError::Forbidden(_)), "{err}");
            // A missing component followed by `..` and a link is resolved the same way.
            let err = guard.resolve(&work, "missing/../sub-link/x").unwrap_err();
            assert!(matches!(err, GuardError::Forbidden(_)), "{err}");
        }

        #[test]
        fn links_that_stay_outside_resolve_to_their_target() {
            let (_dir, work, _data, guard) = layout();
            std::fs::create_dir(work.join("real")).unwrap();
            symlink("real", work.join("alias")).unwrap();
            assert_eq!(guard.resolve(&work, "alias/f.txt").unwrap(), work.join("real").join("f.txt"));
        }

        #[test]
        fn a_link_inside_a_forbidden_root_is_refused_even_if_it_points_out() {
            let (_dir, work, data, guard) = layout();
            symlink(&work, data.join("back")).unwrap();
            assert!(matches!(guard.resolve(&work, "../data/back/x"), Err(GuardError::Forbidden(_))));
        }

        #[test]
        fn a_root_named_through_a_link_is_resolved() {
            let (_dir, work, data, _guard) = layout();
            let alias = work.join("data-alias");
            symlink(&data, &alias).unwrap();
            let guard = PathGuard::new(vec![alias]);
            assert!(matches!(guard.resolve(&work, data.to_str().unwrap()), Err(GuardError::Forbidden(_))));
            assert!(guard.is_forbidden(&data.join("key.pem")));
        }

        /// What an agent's shell can do inside its folder: make links that point out of it.
        #[test]
        fn a_confined_guard_refuses_links_that_lead_out() {
            let (_dir, work, data, _guard) = layout();
            let agent = work.join("agents").join("a");
            let other = work.join("agents").join("b");
            std::fs::create_dir_all(agent.join("src")).unwrap();
            std::fs::create_dir_all(&other).unwrap();
            std::fs::write(other.join("notes.txt"), "theirs").unwrap();
            symlink(data.join("key.pem"), agent.join("key")).unwrap();
            symlink(&data, agent.join("data")).unwrap();
            symlink("../b", agent.join("neighbour")).unwrap();
            symlink("/", agent.join("root")).unwrap();
            symlink("src/../../b/notes.txt", agent.join("sneaky")).unwrap();
            symlink("src", agent.join("inside")).unwrap();
            // The guard has no forbidden roots: confinement alone must refuse these.
            let guard = PathGuard::default().confined(&agent, Some("/work"));
            for path in [
                "key",
                "data/key.pem",
                "neighbour/notes.txt",
                "neighbour",
                "root/etc/passwd",
                "sneaky",
                "/work/key",
                "/work/root",
                "inside/../neighbour/notes.txt",
            ] {
                let err = guard.resolve(&agent, path).unwrap_err();
                assert!(matches!(err, GuardError::Outside { .. }), "{path}: {err}");
            }
            assert_eq!(guard.resolve(&agent, "inside/x.rs").unwrap(), agent.join("src").join("x.rs"));
            assert_eq!(guard.resolve(&agent, "/work/inside").unwrap(), agent.join("src"));
        }

        #[test]
        fn a_root_named_through_a_link_is_confined_to_its_target() {
            let (_dir, work, _data, _guard) = layout();
            let real = work.join("real-agent");
            std::fs::create_dir(&real).unwrap();
            let alias = work.join("agent-link");
            symlink(&real, &alias).unwrap();
            let guard = PathGuard::default().confined(&alias, None);
            assert_eq!(guard.allowed_root(), Some(real.as_path()));
            assert_eq!(guard.resolve(&alias, "x").unwrap(), real.join("x"));
            assert!(matches!(guard.resolve(&alias, ".."), Err(GuardError::Outside { .. })));
        }

        #[test]
        fn link_loops_are_reported() {
            let (_dir, work, _data, guard) = layout();
            symlink("b", work.join("a")).unwrap();
            symlink("a", work.join("b")).unwrap();
            assert!(matches!(guard.resolve(&work, "a/x"), Err(GuardError::LinkLoop(_))));
        }
    }
}
