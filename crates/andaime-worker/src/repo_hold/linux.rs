//! The hold on Linux: the checkout is moved out of its agent's folder, and back.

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
#[path = "linux_tests.rs"]
mod tests;
