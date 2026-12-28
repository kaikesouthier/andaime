//! Opening what the guard resolved, so that a link swapped in after the check cannot lead out.
//!
//! [`PathGuard::resolve`] follows every link and checks where the path ends. Between that check
//! and the open, a process that can write the folder could turn a folder on the path into a
//! link. Under a confined guard on Linux (an agent's folder, which the agent's own processes
//! can change), a file is therefore reached from the guard's root one folder at a time, each
//! opened relative to the one before with `O_NOFOLLOW`, and the file itself too. The path
//! `resolve` returned has no link left in it, so any link met here appeared after the check:
//! the call is refused, and nothing outside the root is ever opened, read or written.
//!
//! Without confinement, and where sandboxes do not run (Windows, macOS), the path is used as it
//! is: there the guard keeps out mistakes, not an adversary.

use crate::guard::PathGuard;
use std::fs::{File, Metadata, Permissions};
use std::io;
use std::path::{Path, PathBuf};

/// What [`Target::open`] found.
#[derive(Debug)]
pub(crate) enum Opened {
    /// A regular file, open for reading, and its metadata.
    File(File, Metadata),
    Dir,
    /// A device, socket or pipe: never read.
    Other,
}

/// A path the guard resolved, ready to open, inspect or replace.
#[derive(Debug)]
pub(crate) struct Target {
    path: PathBuf,
    /// Under a confined guard: the folder that holds it, reached without following a link.
    #[cfg(target_os = "linux")]
    beneath: Option<linux::Beneath>,
}

impl Target {
    /// `path`, as `guard` resolved it. With `create`, missing folders up to its parent are made
    /// (inside the confined root, never through a link).
    ///
    /// # Errors
    /// A folder on the path is missing (without `create`), is not a folder, or is a link.
    pub(crate) fn new(guard: &PathGuard, path: &Path, create: bool) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        if let Some(root) = guard.allowed_root() {
            let beneath = linux::Beneath::new(root, path, create)?;
            return Ok(Self { path: path.to_owned(), beneath: Some(beneath) });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = guard;
        if create && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self {
            path: path.to_owned(),
            #[cfg(target_os = "linux")]
            beneath: None,
        })
    }

    /// Opens the file for reading. A directory or anything but a regular file is reported, not
    /// opened (a pipe would block the read).
    ///
    /// # Errors
    /// It does not exist, cannot be read, or is a link.
    pub(crate) fn open(&self) -> io::Result<Opened> {
        #[cfg(target_os = "linux")]
        if let Some(beneath) = &self.beneath {
            return beneath.open();
        }
        let meta = std::fs::metadata(&self.path)?;
        if meta.is_dir() {
            return Ok(Opened::Dir);
        }
        if !meta.is_file() {
            return Ok(Opened::Other);
        }
        let file = File::open(&self.path)?;
        let meta = file.metadata()?;
        Ok(if meta.is_file() { Opened::File(file, meta) } else { Opened::Other })
    }

    /// What is there now, `None` when nothing is. Under a confined guard a link is reported as
    /// a link, never followed.
    ///
    /// # Errors
    /// It cannot be looked at.
    pub(crate) fn metadata(&self) -> io::Result<Option<Metadata>> {
        #[cfg(target_os = "linux")]
        if let Some(beneath) = &self.beneath {
            return beneath.metadata();
        }
        match std::fs::metadata(&self.path) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Replaces the file with `bytes`, atomically: readers see the old content or the new.
    /// `permissions` (an existing file's) go to the new file.
    ///
    /// # Errors
    /// The file could not be written or moved into place.
    pub(crate) fn replace(&self, bytes: &[u8], permissions: Option<Permissions>) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(beneath) = &self.beneath {
            return beneath.replace(bytes, permissions);
        }
        crate::fsutil::atomic_write(&self.path, bytes, permissions)
    }

    /// Removes the file, never following a link in its place (a link is removed as the link).
    ///
    /// # Errors
    /// The file does not exist, is a directory, or cannot be removed.
    pub(crate) fn remove(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(beneath) = &self.beneath {
            return beneath.remove();
        }
        std::fs::remove_file(&self.path)
    }
}

/// The first `max` bytes of the regular file at `path`, and whether they are all of it; `None`
/// when nothing is there. For a file of an agent's checkout that the worker itself needs: under
/// a confined guard on Linux no link is followed, neither the file itself nor a folder on the way.
///
/// # Errors
/// It is a link, a folder or something else than a file, or it cannot be read.
pub fn read_start(guard: &PathGuard, path: &Path, max: usize) -> io::Result<Option<(Vec<u8>, bool)>> {
    use io::Read as _;
    let target = Target::new(guard, path, false)?;
    match target.metadata()? {
        None => return Ok(None),
        Some(meta) if meta.file_type().is_symlink() => return Err(io::Error::other("it is a link, not a file")),
        Some(meta) if !meta.is_file() => return Err(io::Error::other("it is not a file")),
        Some(_) => {}
    }
    let Opened::File(file, _) = target.open()? else { return Err(io::Error::other("it is not a file")) };
    let mut bytes = Vec::new();
    file.take(u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1)).read_to_end(&mut bytes)?;
    let whole = bytes.len() <= max;
    bytes.truncate(max);
    Ok(Some((bytes, whole)))
}

/// Whether `path` (one a walk found, by path) is in the confined root, reached through no link:
/// a walk reads folders by their path, so one swapped for a link mid-walk could list another
/// folder's names, which this leaves out. Always true without confinement.
pub(crate) fn is_beneath(guard: &PathGuard, path: &Path) -> bool {
    if guard.allowed_root().is_none() || !cfg!(target_os = "linux") {
        return true;
    }
    Target::new(guard, path, false).and_then(|t| t.metadata()).is_ok_and(|meta| meta.is_some())
}

/// The error for a link met where the guard saw none.
#[cfg(target_os = "linux")]
fn link_appeared() -> io::Error {
    io::Error::other("a link appeared on the path after it was checked, and links are not followed here")
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Opened, link_appeared};
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat, renameat};
    use nix::sys::stat::{Mode, mkdirat};
    use nix::unistd::{UnlinkatFlags, fsync, unlinkat};
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, Metadata, Permissions};
    use std::io::{self, Write as _};
    use std::os::fd::OwnedFd;
    use std::path::{Component, Path};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A folder opened by walking from the root without following a link, and the name of the
    /// file in it (`None` for the root itself).
    #[derive(Debug)]
    pub(super) struct Beneath {
        dir: OwnedFd,
        name: Option<OsString>,
    }

    /// Folders are opened to look up names in them, never followed through a link.
    fn dir_flags() -> OFlag {
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
    }

    /// `ELOOP` means `O_NOFOLLOW` met a link.
    fn io_error(e: Errno) -> io::Error {
        if e == Errno::ELOOP { link_appeared() } else { io::Error::from(e) }
    }

    /// Whether `name` in `dir` is a link, looked at without following it.
    fn is_link(dir: &OwnedFd, name: &OsStr) -> bool {
        openat(dir, name, OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC, Mode::empty())
            .ok()
            .and_then(|fd| File::from(fd).metadata().ok())
            .is_some_and(|meta| meta.file_type().is_symlink())
    }

    /// The folder `name` in `dir`, never reached through a link. (Linux answers `ENOTDIR`, not
    /// `ELOOP`, when `O_DIRECTORY` meets a link.)
    fn open_dir(dir: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
        openat(dir, name, dir_flags(), Mode::empty())
            .map_err(|e| if e == Errno::ENOTDIR && is_link(dir, name) { link_appeared() } else { io_error(e) })
    }

    impl Beneath {
        pub(super) fn new(root: &Path, path: &Path, create: bool) -> io::Result<Self> {
            let outside = || io::Error::new(io::ErrorKind::InvalidInput, "the path is outside the confined folder");
            let rel = path.strip_prefix(root).map_err(|_| outside())?;
            let mut names = Vec::new();
            for part in rel.components() {
                let Component::Normal(name) = part else { return Err(outside()) };
                names.push(name);
            }
            // The root's own path is the worker's; only its last part could be a link.
            let mut dir = open(root, dir_flags(), Mode::empty()).map_err(io_error)?;
            let Some((last, parents)) = names.split_last() else {
                return Ok(Self { dir, name: None });
            };
            for name in parents {
                if create {
                    match mkdirat(&dir, *name, Mode::from_bits_truncate(0o777)) {
                        Ok(()) | Err(Errno::EEXIST) => {}
                        Err(e) => return Err(io_error(e)),
                    }
                }
                dir = open_dir(&dir, name)?;
            }
            Ok(Self { dir, name: Some(last.to_os_string()) })
        }

        /// The file's name, or `.` for the root.
        fn name(&self) -> &OsStr {
            self.name.as_deref().unwrap_or_else(|| OsStr::new("."))
        }

        pub(super) fn open(&self) -> io::Result<Opened> {
            // Non-blocking: a pipe opens at once (and is then refused) instead of waiting for a
            // writer. Reading a regular file is not affected.
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
            let fd = match openat(&self.dir, self.name(), flags, Mode::empty()) {
                Ok(fd) => fd,
                // A socket cannot be opened.
                Err(Errno::ENXIO | Errno::EOPNOTSUPP) => return Ok(Opened::Other),
                Err(e) => return Err(io_error(e)),
            };
            let file = File::from(fd);
            let meta = file.metadata()?;
            Ok(if meta.is_dir() {
                Opened::Dir
            } else if meta.is_file() {
                Opened::File(file, meta)
            } else {
                Opened::Other
            })
        }

        pub(super) fn metadata(&self) -> io::Result<Option<Metadata>> {
            // `O_PATH` opens anything, a link itself included, without reading it.
            let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            match openat(&self.dir, self.name(), flags, Mode::empty()) {
                Ok(fd) => File::from(fd).metadata().map(Some),
                Err(Errno::ENOENT) => Ok(None),
                Err(e) => Err(io_error(e)),
            }
        }

        pub(super) fn replace(&self, bytes: &[u8], permissions: Option<Permissions>) -> io::Result<()> {
            let Some(name) = &self.name else {
                return Err(io::Error::new(io::ErrorKind::IsADirectory, "the folder itself cannot be replaced"));
            };
            let (temp, file) = create_temp(&self.dir)?;
            let mut temp = Temp { dir: &self.dir, name: temp, keep: false };
            let mut file = file;
            file.write_all(bytes)?;
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            file.sync_all()?;
            drop(file);
            // Renaming over a link replaces the link; it is never followed.
            renameat(&self.dir, temp.name.as_os_str(), &self.dir, name.as_os_str()).map_err(io_error)?;
            temp.keep = true;
            if let Err(e) = fsync(&self.dir) {
                tracing::warn!(error = %e, "could not sync a directory");
            }
            Ok(())
        }

        pub(super) fn remove(&self) -> io::Result<()> {
            let Some(name) = &self.name else {
                return Err(io::Error::new(io::ErrorKind::IsADirectory, "the folder itself cannot be removed"));
            };
            unlinkat(&self.dir, name.as_os_str(), UnlinkatFlags::NoRemoveDir).map_err(io_error)?;
            if let Err(e) = fsync(&self.dir) {
                tracing::warn!(error = %e, "could not sync a directory");
            }
            Ok(())
        }
    }

    /// Temporary files made by this process, for unique names.
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A new, empty temporary file in `dir`; never one that already exists, nor through a link.
    fn create_temp(dir: &OwnedFd) -> io::Result<(OsString, File)> {
        const ATTEMPTS: usize = 16;
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        for _ in 0..ATTEMPTS {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = OsString::from(format!(".andaime-{}-{n}.tmp", std::process::id()));
            match openat(dir, name.as_os_str(), flags, Mode::from_bits_truncate(0o666)) {
                Ok(fd) => return Ok((name, File::from(fd))),
                Err(Errno::EEXIST) => {}
                Err(e) => return Err(io_error(e)),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not pick a free temporary file name"))
    }

    /// Removes a temporary file on drop unless it was kept (renamed into place).
    struct Temp<'a> {
        dir: &'a OwnedFd,
        name: OsString,
        keep: bool,
    }

    impl Drop for Temp<'_> {
        fn drop(&mut self) {
            if !self.keep
                && let Err(e) = unlinkat(self.dir, self.name.as_os_str(), UnlinkatFlags::NoRemoveDir)
            {
                tracing::warn!(error = %e, "could not remove a temporary file");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::real_dir;
    use std::io::Read as _;

    fn read(target: &Target) -> io::Result<String> {
        match target.open()? {
            Opened::File(mut file, _) => {
                let mut text = String::new();
                file.read_to_string(&mut text)?;
                Ok(text)
            }
            other => Err(io::Error::other(format!("not a file: {other:?}"))),
        }
    }

    #[test]
    fn files_are_read_created_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = real_dir(dir.path());
        for guard in [PathGuard::default(), PathGuard::default().confined(&root, None)] {
            let path = root.join("a").join("b").join("f.txt");
            let target = Target::new(&guard, &path, true).unwrap();
            assert!(target.metadata().unwrap().is_none());
            target.replace(b"one", None).unwrap();
            assert_eq!(read(&target).unwrap(), "one");
            let meta = target.metadata().unwrap().unwrap();
            target.replace(b"two", Some(meta.permissions())).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
            let names: Vec<_> = std::fs::read_dir(root.join("a/b")).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(names, ["f.txt"], "no temporary file is left");
            assert!(matches!(Target::new(&guard, &root.join("a"), false).unwrap().open().unwrap(), Opened::Dir));
            assert!(matches!(Target::new(&guard, &root, false).unwrap().open().unwrap(), Opened::Dir));
            let missing = Target::new(&guard, &root.join("nope/x"), false).and_then(|t| t.open()).unwrap_err();
            assert_eq!(missing.kind(), io::ErrorKind::NotFound);
            std::fs::remove_dir_all(root.join("a")).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    mod links {
        use super::*;
        use std::os::unix::fs::symlink;

        /// An agent's folder with `T-1/f.txt`, the worker's data beside it, and a guard
        /// confined to the agent's folder.
        fn layout() -> (tempfile::TempDir, PathBuf, PathBuf, PathGuard) {
            let dir = tempfile::tempdir().unwrap();
            let base = real_dir(dir.path());
            let (agent, data) = (base.join("agent"), base.join("data"));
            std::fs::create_dir_all(agent.join("T-1")).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            std::fs::write(agent.join("T-1/f.txt"), "mine").unwrap();
            std::fs::write(data.join("f.txt"), "secret").unwrap();
            let guard = PathGuard::new(vec![data.clone()]).confined(&agent, Some("/work"));
            (dir, agent, data, guard)
        }

        /// The race the guard alone loses: the path is checked while `T-1` is a folder, then
        /// `T-1` becomes a link to the worker's data before the open.
        #[test]
        fn a_folder_swapped_for_a_link_after_the_check_is_not_followed() {
            let (_dir, agent, data, guard) = layout();
            let checked = guard.resolve(&agent, "T-1/f.txt").unwrap();
            std::fs::rename(agent.join("T-1"), agent.join("T-1.real")).unwrap();
            symlink(&data, agent.join("T-1")).unwrap();
            let err = Target::new(&guard, &checked, false).unwrap_err();
            assert!(err.to_string().contains("a link appeared"), "{err}");
            // Made to create folders, it still never writes through the link.
            let err = Target::new(&guard, &checked, true).unwrap_err();
            assert!(err.to_string().contains("a link appeared"), "{err}");
            assert_eq!(std::fs::read_to_string(data.join("f.txt")).unwrap(), "secret");
            // Unconfined, the same path is followed: that is what confinement adds.
            assert_eq!(read(&Target::new(&PathGuard::default(), &checked, false).unwrap()).unwrap(), "secret");
            // A walk that read the folder by its path is told its entries are not the agent's.
            assert!(!is_beneath(&guard, &checked));
            assert!(is_beneath(&guard, &agent.join("T-1.real/f.txt")));
            assert!(!is_beneath(&guard, &agent.join("T-1.real/missing")));
        }

        #[test]
        fn a_file_swapped_for_a_link_is_neither_read_nor_written_through() {
            let (_dir, agent, data, guard) = layout();
            let checked = guard.resolve(&agent, "T-1/f.txt").unwrap();
            std::fs::remove_file(&checked).unwrap();
            symlink(data.join("f.txt"), &checked).unwrap();
            let target = Target::new(&guard, &checked, false).unwrap();
            let err = target.open().unwrap_err();
            assert!(err.to_string().contains("a link appeared"), "{err}");
            assert!(target.metadata().unwrap().unwrap().file_type().is_symlink(), "seen as the link it is");
            // Replacing replaces the link itself, never its target.
            target.replace(b"new", None).unwrap();
            assert_eq!(std::fs::read_to_string(data.join("f.txt")).unwrap(), "secret");
            assert!(!checked.is_symlink() && std::fs::read_to_string(&checked).unwrap() == "new");
        }

        #[test]
        fn a_pipe_is_reported_without_blocking() {
            let (_dir, agent, _data, guard) = layout();
            let fifo = agent.join("T-1/fifo");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
            assert!(matches!(Target::new(&guard, &fifo, false).unwrap().open().unwrap(), Opened::Other));
        }

        #[test]
        fn a_path_outside_the_root_is_refused() {
            let (_dir, _agent, data, guard) = layout();
            let err = Target::new(&guard, &data.join("f.txt"), false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        }
    }
}
