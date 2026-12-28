//! Holding an agent's checkout out of the agent's reach while the worker's git runs on it.
//!
//! Git takes its work tree by name and goes there by name: it turns `--work-tree` (a
//! `/proc/self/fd/<n>` path or a descriptor's folder as its `cwd` alike) back into a path,
//! then changes into that path. In an agent's folder the agent's own processes can rename
//! what is there, so no check of the path, before or after, says where git went: a folder
//! swapped for a link to the worker's data directory in between makes git commit and push
//! that directory, or check a branch out into it.
//!
//! So on Linux the checkout is moved, for the length of the call, into a folder of the
//! worker's ([`HELD`] in the workspace) that no sandbox mounts, and git is given that path,
//! every part of which is the worker's. The move is checked: the folder is opened from the
//! workspace down, one name at a time and following no link (`O_NOFOLLOW`, as `beneath.rs`
//! opens the file tools' paths), its device and inode are noted, it is moved by name from the
//! folder so opened, and what arrived must be that folder. [`Held::check`] tells whether it
//! still is, around every git command, and dropping the hold moves it back. A process in the
//! container whose current folder is inside it cannot follow it out (`..` from a folder moved
//! out of a bind mount fails).
//!
//! A checkout still held when the worker stopped goes back when the worker next starts (or
//! before one of the agent's tool calls runs): a small sidecar file beside it in [`HELD`]
//! records which folder it belongs to. Elsewhere (Windows, macOS: no sandboxes) the path is
//! used as it is.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

/// The folder in the workspace where agents' checkouts are held while git runs on them.
pub(crate) const HELD: &str = ".andaime-held";

/// The set of held checkouts' names in [`HELD`].
type HeldNames = Mutex<HashSet<OsString>>;

/// The checkouts held by this worker's calls now, by their name in [`HELD`]: a second call
/// on one waits for no one and is refused.
pub(crate) type Claims = Arc<HeldNames>;

/// The claims of the checkouts held in `workspace`, shared by every call in this process: a
/// call restoring what a crash left in [`HELD`] must not take a checkout another call holds.
pub(crate) fn claims_for(workspace: &Path) -> Claims {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<HeldNames>>>> = OnceLock::new();
    let mut registry =
        REGISTRY.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(claims) = registry.get(workspace).and_then(Weak::upgrade) {
        return claims;
    }
    if registry.len() >= 64 {
        registry.retain(|_, weak| weak.strong_count() > 0);
    }
    let claims = Claims::default();
    registry.insert(workspace.to_owned(), Arc::downgrade(&claims));
    claims
}

#[cfg(target_os = "linux")]
pub(crate) use linux::Held;
#[cfg(target_os = "linux")]
pub(crate) use linux::restore_stranded;

/// Workspaces a restore is running on now: one restore per workspace at a time.
#[cfg(target_os = "linux")]
static RESTORING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Holds the one-restore-at-a-time place for `workspace`; `None` when another restore has it.
#[cfg(target_os = "linux")]
fn restore_lock(workspace: &Path) -> Option<RestoreGuard> {
    let mut running =
        RESTORING.get_or_init(|| Mutex::new(HashSet::new())).lock().unwrap_or_else(PoisonError::into_inner);
    if running.insert(workspace.to_owned()) { Some(RestoreGuard { path: workspace.to_owned() }) } else { None }
}

/// Releases the workspace's restore place when dropped.
#[cfg(target_os = "linux")]
struct RestoreGuard {
    path: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if let Some(running) = RESTORING.get() {
            running.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.path);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) use elsewhere::Held;
#[cfg(not(target_os = "linux"))]
pub(crate) use elsewhere::restore_stranded;

#[cfg(target_os = "linux")]
mod linux {
    use super::{Claims, HELD, claims_for, restore_lock};
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat, renameat};
    use nix::sys::stat::{Mode, mkdirat};
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Component, Path, PathBuf};
    use std::sync::PoisonError;

    /// The suffix of the sidecar in [`HELD`] that records where a held checkout belongs.
    const SIDECAR: &str = ".path";
    /// The longest relative path a sidecar may hold, in bytes.
    const MAX_REL_PATH: usize = 4096;
    /// The longest name a held checkout may have in [`HELD`] (a hash, 32 hex digits).
    const MAX_KEY: usize = 64;

    /// A checkout moved into [`HELD`]: moved back when dropped.
    #[derive(Debug)]
    pub(crate) struct Held {
        /// The folder the checkout was in, reached through no link, and its name there.
        parent: OwnedFd,
        name: OsString,
        /// [`HELD`], and the checkout's name in it.
        held: OwnedFd,
        key: OsString,
        /// The checkout's path while held: what git is given.
        path: PathBuf,
        /// The checkout's device and inode.
        id: (u64, u64),
        /// Dropped after the checkout is back.
        _claim: Claim,
    }

    /// Folders are opened to look up names in them, never followed through a link.
    fn dir_flags() -> OFlag {
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
    }

    fn link_appeared() -> io::Error {
        io::Error::other("a link appeared on the path after it was checked, and links are not followed here")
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
        openat(dir, name, dir_flags(), Mode::empty()).map_err(|e| match e {
            Errno::ELOOP => link_appeared(),
            Errno::ENOTDIR if is_link(dir, name) => link_appeared(),
            e => io::Error::from(e),
        })
    }

    /// Makes the folder `name` in `dir` unless something is there.
    fn make_dir(dir: &OwnedFd, name: &OsStr, mode: u32) -> io::Result<()> {
        match mkdirat(dir, name, Mode::from_bits_truncate(mode)) {
            Ok(()) | Err(Errno::EEXIST) => Ok(()),
            Err(e) => Err(io::Error::from(e)),
        }
    }

    /// A folder's device and inode.
    fn identity(dir: OwnedFd) -> io::Result<(u64, u64)> {
        let meta = File::from(dir).metadata()?;
        Ok((meta.dev(), meta.ino()))
    }

    /// The name of the sidecar recording where the checkout held as `key` belongs.
    fn sidecar_name(key: &OsStr) -> OsString {
        let mut name = key.to_os_string();
        name.push(SIDECAR);
        name
    }

    /// A held checkout's name in [`HELD`]: a short hex hash, nothing else.
    fn valid_key(key: &str) -> bool {
        (1..=MAX_KEY).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_hexdigit())
    }

    /// Records in [`HELD`] that the checkout held as `key` belongs at `parts` (relative to the
    /// workspace), before it is moved there, so a worker that stops mid-call can put it back.
    fn write_sidecar(held: &OwnedFd, key: &OsStr, parts: &[&OsStr]) -> io::Result<()> {
        let mut bytes = Vec::new();
        for (at, part) in parts.iter().enumerate() {
            if at > 0 {
                bytes.push(b'/');
            }
            bytes.extend_from_slice(part.as_bytes());
        }
        let name = sidecar_name(key);
        let mut temp = name.clone();
        temp.push(".tmp");
        match unlinkat(held, temp.as_os_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => return Err(io::Error::from(e)),
        }
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let fd = openat(held, temp.as_os_str(), flags, Mode::from_bits_truncate(0o600)).map_err(io::Error::from)?;
        let mut file = File::from(fd);
        file.write_all(&bytes)?;
        // The record must be on disk before the checkout moves: a crash between the two leaves
        // the checkout held with a record that names where it belongs.
        file.sync_all()?;
        drop(file);
        renameat(held, temp.as_os_str(), held, name.as_os_str()).map_err(io::Error::from)?;
        File::from(held.try_clone()?).sync_all()?;
        Ok(())
    }

    /// Removes the sidecar of `key` from [`HELD`], if there is one.
    fn remove_sidecar(held: &OwnedFd, key: &OsStr) -> io::Result<()> {
        match unlinkat(held, sidecar_name(key).as_os_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(io::Error::from(e)),
        }
    }

    /// The plain relative parts recorded for `key`, read without following any link. `None`
    /// when there is no usable sidecar (missing, a link, too long, or not a plain path).
    fn read_sidecar(held: &OwnedFd, key: &OsStr) -> io::Result<Option<Vec<OsString>>> {
        let name = sidecar_name(key);
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let fd = match openat(held, name.as_os_str(), flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => {
                tracing::warn!(key = %key.to_string_lossy(), "a checkout is held with no record of where it belongs; it stays held");
                return Ok(None);
            }
            Err(Errno::ELOOP) => {
                tracing::warn!(key = %key.to_string_lossy(), "the record of a held checkout is a link; it stays held");
                return Ok(None);
            }
            Err(e) => return Err(io::Error::from(e)),
        };
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            tracing::warn!(key = %key.to_string_lossy(), "the record of a held checkout is not a file; it stays held");
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.take(MAX_REL_PATH as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > MAX_REL_PATH {
            tracing::warn!(key = %key.to_string_lossy(), "the record of a held checkout is empty or too long; it stays held");
            return Ok(None);
        }
        let mut parts = Vec::new();
        for raw in bytes.split(|&b| b == b'/') {
            if raw.is_empty() || raw == b"." || raw == b".." || raw.contains(&0) {
                tracing::warn!(key = %key.to_string_lossy(), "the record of a held checkout is not a plain path; it stays held");
                return Ok(None);
            }
            let part = OsString::from_vec(raw.to_vec());
            if part.to_string_lossy().eq_ignore_ascii_case(HELD) {
                tracing::warn!(key = %key.to_string_lossy(), "the record of a held checkout names the held folder itself; it stays held");
                return Ok(None);
            }
            parts.push(part);
        }
        if parts.is_empty() {
            return Ok(None);
        }
        Ok(Some(parts))
    }

    /// Whether anything at all is named `name` in `dir`, without following a link. `Ok(true)`
    /// for anything there, a file, folder or link alike.
    fn occupied(dir: &OwnedFd, name: &OsStr) -> io::Result<bool> {
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        match openat(dir, name, flags, Mode::empty()) {
            Ok(fd) => {
                drop(fd);
                Ok(true)
            }
            Err(Errno::ENOENT) => Ok(false),
            Err(e) => Err(io::Error::from(e)),
        }
    }

    /// Puts one held checkout back where its sidecar says, unless another call holds it or its
    /// folder is occupied; never through a link, never over anything. Returns whether it went
    /// back.
    fn restore_one(root: &OwnedFd, held: &OwnedFd, key: &OsStr, claims: &Claims) -> io::Result<bool> {
        let Some(rest) = key.to_str() else { return Ok(false) };
        if !valid_key(rest) {
            return Ok(false);
        }
        // Another call on this checkout holds it now: leave it to that call. The claims lock
        // stays held while the checkout is checked and moved, so a concurrent `Held::take`
        // waits for this restore instead of failing `ResourceBusy`; and a take that claimed
        // first is seen here.
        let active = claims.lock().unwrap_or_else(PoisonError::into_inner);
        if active.contains(key) {
            return Ok(false);
        }
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        match openat(held, key, flags, Mode::empty()) {
            Ok(fd) => {
                let meta = File::from(fd).metadata()?;
                if !meta.is_dir() {
                    tracing::warn!(key = %rest, "what is held under a checkout's name is not a folder; it stays held");
                    return Ok(false);
                }
            }
            Err(Errno::ENOENT) => {
                // The sidecar outlived the hold (the call failed before the move, or the
                // checkout went back already): nothing to put back.
                remove_sidecar(held, key)?;
                return Ok(false);
            }
            Err(e) => return Err(io::Error::from(e)),
        }
        let Some(parts) = read_sidecar(held, key)? else { return Ok(false) };
        let Some((last, parents)) = parts.split_last() else { return Ok(false) };
        let mut parent = root.try_clone()?;
        for name in parents {
            make_dir(&parent, name, 0o777)?;
            parent = open_dir(&parent, name)?;
        }
        let path = parts.iter().fold(PathBuf::new(), |path, part| path.join(part));
        if occupied(&parent, last)? {
            tracing::warn!(
                key = %rest, path = %path.display(),
                "a checkout held since an earlier call was not moved back: its folder is occupied; it stays held"
            );
            return Ok(false);
        }
        renameat(held, key, &parent, last.as_os_str()).map_err(io::Error::from)?;
        if let Err(e) = remove_sidecar(held, key) {
            tracing::warn!(key = %rest, error = %e, "could not remove the record of a restored checkout");
        }
        tracing::warn!(path = %path.display(), "moved back a checkout held since an earlier call");
        Ok(true)
    }

    /// Moves every checkout left in [`HELD`] with a usable sidecar back into its agent's folder,
    /// skipping any another call holds now and leaving any whose folder is occupied. Returns how
    /// many went back. Follows no link.
    pub(crate) fn restore_stranded(workspace: &Path) -> io::Result<usize> {
        let Some(_restoring) = restore_lock(workspace) else {
            // Another call is restoring this workspace right now; it will put back what it can.
            return Ok(0);
        };
        let root = open(workspace, dir_flags(), Mode::empty()).map_err(io::Error::from)?;
        let held = match open_dir(&root, OsStr::new(HELD)) {
            Ok(held) => held,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        // Read the folder opened above, never a path an agent could swap under us.
        let opened = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
        let claims = claims_for(workspace);
        let mut keys = Vec::new();
        for entry in std::fs::read_dir(&opened)? {
            let name = entry?.file_name();
            let Some(rest) = name.to_str().and_then(|name| name.strip_suffix(SIDECAR)) else { continue };
            if valid_key(rest) {
                keys.push(OsString::from(rest));
            }
        }
        keys.sort();
        let mut restored = 0;
        for key in keys {
            match restore_one(&root, &held, &key, &claims) {
                Ok(true) => restored += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(key = %key.to_string_lossy(), error = %e, "could not restore a held checkout; it stays held");
                }
            }
        }
        Ok(restored)
    }

    /// The checkout's place among the held ones, taken by one call at a time.
    #[derive(Debug)]
    struct Claim {
        claims: Claims,
        key: OsString,
    }

    impl Claim {
        fn new(claims: &Claims, key: &OsStr) -> io::Result<Self> {
            if !claims.lock().unwrap_or_else(PoisonError::into_inner).insert(key.to_owned()) {
                return Err(io::Error::new(io::ErrorKind::ResourceBusy, "another repo call is using this checkout"));
            }
            Ok(Self { claims: claims.clone(), key: key.to_owned() })
        }
    }

    impl Drop for Claim {
        fn drop(&mut self) {
            self.claims.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
        }
    }

    impl Held {
        /// Moves the checkout `work` (in `workspace`, a real path) into [`HELD`] as `key`.
        /// With `create`, missing folders on the way are made (never through a link).
        ///
        /// # Errors
        /// A folder on the way is a link, is missing (`NotFound`, without `create`), or the
        /// folder moved is not the one opened; another call holds it; the move failed.
        pub(crate) fn take(
            workspace: &Path,
            work: &Path,
            create: bool,
            key: &str,
            claims: &Claims,
        ) -> io::Result<Option<Self>> {
            let outside = || io::Error::new(io::ErrorKind::InvalidInput, "the checkout is not in the workspace");
            let mut names = Vec::new();
            for part in work.strip_prefix(workspace).map_err(|_| outside())?.components() {
                let Component::Normal(name) = part else { return Err(outside()) };
                names.push(name);
            }
            let Some((last, parents)) = names.split_last() else { return Err(outside()) };
            let key = OsString::from(key);
            let claim = Claim::new(claims, &key)?;
            // The workspace's own path is the worker's.
            let root = open(workspace, dir_flags(), Mode::empty()).map_err(io::Error::from)?;
            make_dir(&root, OsStr::new(HELD), 0o700)?;
            let held = open_dir(&root, OsStr::new(HELD))?;
            let mut parent = root;
            for name in parents {
                if create {
                    make_dir(&parent, name, 0o777)?;
                }
                parent = open_dir(&parent, name)?;
            }
            let path = workspace.join(HELD).join(&key);
            if std::fs::symlink_metadata(&path).is_ok() {
                // Held when the worker stopped: back first. A rename never replaces anything
                // but an empty folder.
                renameat(&held, key.as_os_str(), &parent, *last).map_err(|e| {
                    io::Error::other(format!(
                        "a checkout held since an earlier call is in {}, and could not be moved back ({e}): move it \
                         back or away",
                        path.display()
                    ))
                })?;
                tracing::warn!(path = %work.display(), "moved back a checkout held since an earlier call");
            }
            if create {
                make_dir(&parent, last, 0o777)?;
            }
            let id = identity(open_dir(&parent, last)?)?;
            write_sidecar(&held, &key, &names)?;
            renameat(&parent, *last, &held, key.as_os_str()).map_err(io::Error::from)?;
            let this = Self { parent, name: last.to_os_string(), held, key, path, id, _claim: claim };
            // Whatever took the folder's place between the open and the move goes back when
            // `this` is dropped, and the call is refused.
            this.check()?;
            Ok(Some(this))
        }

        /// The checkout's path while held.
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }

        /// Whether the held path is still the folder that was opened: a folder, not a link.
        ///
        /// # Errors
        /// It is not.
        pub(crate) fn check(&self) -> io::Result<()> {
            let meta = std::fs::symlink_metadata(&self.path)?;
            if meta.is_dir() && (meta.dev(), meta.ino()) == self.id {
                Ok(())
            } else {
                Err(io::Error::other("the checkout is no longer the folder that was checked"))
            }
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // A rename never replaces anything but an empty folder: what an agent's process
            // put in its place meanwhile stays, and so does the checkout, until the next call.
            match renameat(&self.held, self.key.as_os_str(), &self.parent, self.name.as_os_str()) {
                Ok(()) => {
                    if let Err(e) = remove_sidecar(&self.held, &self.key) {
                        tracing::warn!(
                            path = %self.path.display(), error = %e,
                            "could not remove the record of a checkout moved back"
                        );
                    }
                }
                Err(e) => tracing::error!(
                    path = %self.path.display(), error = %e,
                    "could not move a checkout back into its agent's folder; the next call on it tries again"
                ),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;

        const KEY: &str = "0123456789abcdef0123456789abcdef";

        fn workspace() -> (tempfile::TempDir, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let ws = std::fs::canonicalize(dir.path()).unwrap();
            (dir, ws)
        }

        /// A checkout `rel` with one file, and its folder in [`HELD`] with a sidecar naming `rel`.
        fn stranded(ws: &Path, key: &str, rel: &str) -> PathBuf {
            let held = ws.join(HELD).join(key);
            fs::create_dir_all(&held).unwrap();
            fs::write(held.join("keep.txt"), "kept").unwrap();
            fs::write(ws.join(HELD).join(format!("{key}{SIDECAR}")), rel).unwrap();
            held
        }

        #[test]
        fn a_held_checkout_records_where_it_belongs_and_goes_back_after_a_failed_move_back() {
            let (_dir, ws) = workspace();
            let work = ws.join("agents/a/T-1");
            fs::create_dir_all(&work).unwrap();
            fs::write(work.join("keep.txt"), "kept").unwrap();
            let claims = Claims::default();
            let held = Held::take(&ws, &work, true, KEY, &claims).unwrap().unwrap();
            assert_eq!(held.path(), ws.join(HELD).join(KEY).as_path());
            assert!(!work.exists(), "the checkout is held");
            let record = ws.join(HELD).join(format!("{KEY}{SIDECAR}"));
            assert_eq!(fs::read_to_string(&record).unwrap(), "agents/a/T-1");
            // An agent's process puts its own folder back in the way, so moving back fails.
            fs::create_dir_all(&work).unwrap();
            fs::write(work.join("agent-file"), "mine").unwrap();
            drop(held);
            assert!(ws.join(HELD).join(KEY).is_dir(), "the checkout stays held");
            assert_eq!(fs::read_to_string(&record).unwrap(), "agents/a/T-1");
            assert!(claims.lock().unwrap().is_empty(), "the claim is released");
            // Once the way is clear the next restore puts it back.
            fs::remove_dir_all(&work).unwrap();
            assert_eq!(restore_stranded(&ws).unwrap(), 1);
            assert_eq!(fs::read_to_string(work.join("keep.txt")).unwrap(), "kept");
            assert!(!ws.join(HELD).join(KEY).exists());
            assert!(!record.exists(), "the record goes with it");
        }

        #[test]
        fn a_checkout_left_held_by_a_crash_goes_back_without_a_repo_call() {
            let (_dir, ws) = workspace();
            let held = stranded(&ws, KEY, "agents/a/T-1");
            assert_eq!(restore_stranded(&ws).unwrap(), 1);
            assert_eq!(fs::read_to_string(ws.join("agents/a/T-1/keep.txt")).unwrap(), "kept");
            assert!(!held.exists());
            assert!(!ws.join(HELD).join(format!("{KEY}{SIDECAR}")).exists());
            assert_eq!(restore_stranded(&ws).unwrap(), 0, "nothing left to do");
        }

        #[test]
        fn a_record_with_nothing_held_is_removed() {
            let (_dir, ws) = workspace();
            let record = ws.join(HELD).join(format!("{KEY}{SIDECAR}"));
            fs::create_dir_all(ws.join(HELD)).unwrap();
            fs::write(&record, "agents/a/T-1").unwrap();
            assert_eq!(restore_stranded(&ws).unwrap(), 0);
            assert!(!record.exists());
        }

        #[test]
        fn restore_never_overwrites_an_occupied_folder() {
            let (_dir, ws) = workspace();
            let held = stranded(&ws, KEY, "agents/a/T-1");
            let work = ws.join("agents/a/T-1");
            fs::create_dir_all(&work).unwrap();
            fs::write(work.join("mine.txt"), "mine").unwrap();
            assert_eq!(restore_stranded(&ws).unwrap(), 0);
            assert_eq!(fs::read_dir(&work).unwrap().count(), 1, "nothing else was put there");
            assert_eq!(fs::read_to_string(work.join("mine.txt")).unwrap(), "mine");
            assert!(held.join("keep.txt").is_file(), "the checkout stays held");
            assert!(ws.join(HELD).join(format!("{KEY}{SIDECAR}")).is_file());
            // A link in the folder's place counts as occupied too.
            fs::remove_dir_all(&work).unwrap();
            let elsewhere = ws.join("elsewhere");
            fs::create_dir_all(&elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &work).unwrap();
            assert_eq!(restore_stranded(&ws).unwrap(), 0);
            assert!(work.is_symlink() && fs::read_dir(&elsewhere).unwrap().next().is_none());
            // With the way clear, it goes back.
            fs::remove_file(&work).unwrap();
            assert_eq!(restore_stranded(&ws).unwrap(), 1);
            assert_eq!(fs::read_to_string(work.join("keep.txt")).unwrap(), "kept");
        }

        #[test]
        fn restore_refuses_bad_records_and_follows_no_link() {
            let (_dir, ws) = workspace();
            let outside = ws.join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::create_dir_all(ws.join("agents")).unwrap();
            std::os::unix::fs::symlink(&outside, ws.join("agents/evil")).unwrap();
            let child = |name: &str| format!("{name:0>32}");
            let cases = [
                (child("a"), "../outside/T"),
                (child("b"), "/agents/a/T"),
                (child("c"), "agents/a/../b"),
                (child("d"), "agents/a//T"),
                (child("e"), ".andaime-held/T"),
                (child("f"), "agents/evil/T"),
            ];
            let mut held = Vec::new();
            for (key, rel) in &cases {
                held.push(stranded(&ws, key, rel));
            }
            // A record that is a link, and one that is not a file, are no records.
            for key in ["1".repeat(32), "2".repeat(32)] {
                held.push(ws.join(HELD).join(&key));
                fs::create_dir_all(ws.join(HELD).join(&key)).unwrap();
                fs::write(ws.join(HELD).join(&key).join("keep.txt"), "kept").unwrap();
            }
            let real = ws.join("real-record");
            fs::write(&real, "agents/a/T").unwrap();
            std::os::unix::fs::symlink(&real, ws.join(HELD).join(format!("{}{SIDECAR}", "1".repeat(32)))).unwrap();
            fs::create_dir_all(ws.join(HELD).join(format!("{}{SIDECAR}", "2".repeat(32)))).unwrap();
            assert_eq!(restore_stranded(&ws).unwrap(), 0);
            for path in held {
                assert!(path.join("keep.txt").is_file(), "{} stays held", path.display());
            }
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "nothing went through a link");
            assert!(!ws.join("T").exists() && !ws.join("agents/a/../b").exists());
        }

        #[test]
        fn a_checkout_another_call_holds_is_left_to_that_call() {
            let (_dir, ws) = workspace();
            let held = stranded(&ws, KEY, "agents/a/T-1");
            let claims = claims_for(&ws);
            claims.lock().unwrap().insert(OsString::from(KEY));
            assert_eq!(restore_stranded(&ws).unwrap(), 0, "another call holds it now");
            assert!(held.is_dir() && !ws.join("agents/a/T-1").exists());
            claims.lock().unwrap().remove(OsStr::new(KEY));
            assert_eq!(restore_stranded(&ws).unwrap(), 1);
            assert!(ws.join("agents/a/T-1/keep.txt").is_file());
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod elsewhere {
    use super::Claims;
    use std::io;
    use std::path::Path;

    /// Nothing is ever held here.
    ///
    /// # Errors
    /// Never.
    pub(crate) fn restore_stranded(_: &Path) -> io::Result<usize> {
        Ok(0)
    }

    /// Never made: without sandboxes the checkout is used where it is.
    #[derive(Debug)]
    pub(crate) enum Held {}

    impl Held {
        /// Always `None`: the checkout stays where it is.
        ///
        /// # Errors
        /// Never.
        pub(crate) fn take(_: &Path, _: &Path, _: bool, _: &str, _: &Claims) -> io::Result<Option<Self>> {
            Ok(None)
        }

        pub(crate) fn path(&self) -> &Path {
            match *self {}
        }

        /// # Errors
        /// Never.
        pub(crate) fn check(&self) -> io::Result<()> {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_are_shared_per_workspace() {
        let a = Path::new("/nonexistent/workspace-a");
        let b = Path::new("/nonexistent/workspace-b");
        assert!(Arc::ptr_eq(&claims_for(a), &claims_for(a)));
        assert!(!Arc::ptr_eq(&claims_for(a), &claims_for(b)));
    }

    #[test]
    fn restoring_with_no_held_folder_is_no_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(restore_stranded(dir.path()).unwrap(), 0);
    }
}
