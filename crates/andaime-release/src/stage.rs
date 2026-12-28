//! The folder where the worker's user puts a release for root to install, seen from both sides.
//!
//! `<worker data>/update/` holds the release's three files and, written last, the request
//! (`staged`), whose appearance starts the root unit. It also holds the health mark (`healthy`), in
//! which a worker says which build it is once the controller has welcomed it.
//!
//! The worker's side ([`Staging`]) is an ordinary writer. Root's side ([`Staged`]) treats everything
//! here as hostile: it opens the folder once, reaches each file from it without following a link,
//! reads only regular files, and never more than it expects.

use crate::ReleaseError;
use crate::files;
use crate::manifest::{BINARY_FILE, MANIFEST_FILE, SIGNATURE_FILE};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

const FOLDER: &str = "update";
/// The request: its content is the id the result will carry.
pub(crate) const REQUEST_FILE: &str = "staged";
const HEALTH_FILE: &str = "healthy";
const PARTIAL_FILE: &str = "andaime.part";
const MAX_REQUEST: u64 = 64;
const MAX_HEALTH: u64 = 256;

/// Which worker process said that the controller welcomed it.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Health {
    pub(crate) build: u64,
    /// systemd's id of this start of the unit. A mark an earlier process left is worth nothing.
    pub(crate) invocation: String,
}

pub(crate) fn request_is_valid(request: &str) -> bool {
    (1..=64).contains(&request.len()) && request.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// The worker's side: puts a release in place for the root unit.
#[derive(Clone, Debug)]
pub struct Staging {
    folder: PathBuf,
}

impl Staging {
    /// In the worker's data directory.
    #[must_use]
    pub fn new(worker_data: &Path) -> Self {
        Self { folder: worker_data.join(FOLDER) }
    }

    /// Starts receiving a release. What was downloaded of this same release before stays, to be
    /// resumed; anything else goes.
    ///
    /// # Errors
    /// The folder cannot be written.
    pub fn begin(&self, manifest: &[u8], signature: &str) -> Result<(), ReleaseError> {
        let same = files::read_if_there(&self.folder.join(MANIFEST_FILE), manifest.len() as u64)
            .is_ok_and(|old| old.as_deref() == Some(manifest));
        if !same {
            self.clear()?;
        }
        fs::create_dir_all(&self.folder).map_err(ReleaseError::io(&self.folder))?;
        self.write(MANIFEST_FILE, manifest)?;
        self.write(SIGNATURE_FILE, signature.as_bytes())
    }

    /// Where the binary's bytes go as they arrive. Its length says where to resume.
    #[must_use]
    pub fn partial(&self) -> PathBuf {
        self.folder.join(PARTIAL_FILE)
    }

    /// Hands the received release to root. The result will carry `request`.
    ///
    /// # Errors
    /// `request` is not 1 to 64 letters, digits, `-` or `_`, or the files cannot be put in place.
    pub fn commit(&self, request: &str) -> Result<(), ReleaseError> {
        if !request_is_valid(request) {
            return Err(ReleaseError::refused("an update request's id is 1 to 64 letters, digits, '-' or '_'"));
        }
        let partial = self.partial();
        // Everything is on the disk before the request appears, which is what root waits for.
        File::options()
            .write(true)
            .open(&partial)
            .and_then(|f| f.sync_all())
            .and_then(|()| fs::rename(&partial, self.folder.join(BINARY_FILE)))
            .map_err(ReleaseError::io(&partial))?;
        self.write(REQUEST_FILE, request.as_bytes())
    }

    /// Takes the request back, unless root has it already. Returns whether it was still there.
    ///
    /// # Errors
    /// It is there but cannot be removed.
    pub fn withdraw(&self) -> Result<bool, ReleaseError> {
        let path = self.folder.join(REQUEST_FILE);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(ReleaseError::io(&path)(e)),
        }
    }

    /// Removes a release that was handed over, or no longer matters.
    ///
    /// # Errors
    /// A file cannot be removed.
    pub fn clear(&self) -> Result<(), ReleaseError> {
        // The request first: root must not start on what is about to go.
        for name in [REQUEST_FILE, PARTIAL_FILE, BINARY_FILE, SIGNATURE_FILE, MANIFEST_FILE] {
            let path = self.folder.join(name);
            files::remove_if_there(&path).map_err(ReleaseError::io(&path))?;
        }
        Ok(())
    }

    /// Says that this process, of build `build`, reached the controller and was welcomed.
    /// `invocation` is the `INVOCATION_ID` systemd gave the process in its environment.
    ///
    /// # Errors
    /// The mark cannot be written.
    pub fn mark_healthy(&self, build: u64, invocation: &str) -> Result<(), ReleaseError> {
        fs::create_dir_all(&self.folder).map_err(ReleaseError::io(&self.folder))?;
        let mark = Health { build, invocation: invocation.to_owned() };
        let path = self.folder.join(HEALTH_FILE);
        let bytes = serde_json::to_vec(&mark)
            .map_err(|e| ReleaseError::Io { path: path.clone(), source: io::Error::other(e) })?;
        self.write(HEALTH_FILE, &bytes)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), ReleaseError> {
        let path = self.folder.join(name);
        files::replace(&path, bytes, 0o600).map_err(ReleaseError::io(&path))
    }
}

/// Root's side: the same folder, opened once.
pub(crate) struct Staged {
    folder: os::Folder,
}

impl Staged {
    /// `None` when the worker has no such folder.
    pub(crate) fn open(worker_data: &Path) -> Result<Option<Self>, ReleaseError> {
        let path = worker_data.join(FOLDER);
        match os::Folder::open(worker_data, FOLDER) {
            Ok(folder) => Ok(Some(Self { folder })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ReleaseError::io(&path)(e)),
        }
    }

    /// The request that waits, if one does; inside, its id, or `None` when that is not one.
    pub(crate) fn request(&self) -> Option<Option<String>> {
        match self.read(REQUEST_FILE, MAX_REQUEST) {
            Ok(bytes) => Some(String::from_utf8(bytes).ok().filter(|r| request_is_valid(r))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // Something lies there, and it is what started this run.
            Err(_) => Some(None),
        }
    }

    /// Takes the request away, whatever it is, so that it does not start the unit again.
    pub(crate) fn take_request(&self) -> io::Result<()> {
        self.folder.remove(REQUEST_FILE)
    }

    pub(crate) fn health(&self) -> Option<Health> {
        serde_json::from_slice(&self.read(HEALTH_FILE, MAX_HEALTH).ok()?).ok()
    }

    pub(crate) fn read(&self, name: &str, max: u64) -> io::Result<Vec<u8>> {
        files::read_bounded(self.file(name)?, max)
    }

    /// A regular file, open for reading.
    pub(crate) fn file(&self, name: &str) -> io::Result<File> {
        let file = self.folder.file(name)?;
        if file.metadata()?.is_file() { Ok(file) } else { Err(io::Error::other("not a regular file")) }
    }
}

#[cfg(unix)]
mod os {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::path::Path;

    /// The open folder: what is reached from it stays in it, whatever its path leads to by then.
    pub(super) struct Folder(OwnedFd);

    fn no_link(e: Errno) -> io::Error {
        match e {
            Errno::ELOOP => io::Error::other("a symbolic link, which is never followed here"),
            e => e.into(),
        }
    }

    impl Folder {
        /// `parent` is root's to name; `name` in it is the worker's, and must be a real folder.
        pub(super) fn open(parent: &Path, name: &str) -> io::Result<Self> {
            let folder = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
            let parent = open(parent, folder, Mode::empty())?;
            openat(&parent, name, folder | OFlag::O_NOFOLLOW, Mode::empty()).map(Self).map_err(no_link)
        }

        pub(super) fn file(&self, name: &str) -> io::Result<File> {
            // Without `O_NONBLOCK`, opening a pipe would wait for a writer that never comes.
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            openat(&self.0, name, flags, Mode::empty()).map(File::from).map_err(no_link)
        }

        /// A link is removed as the link. An empty folder in the file's place goes too.
        pub(super) fn remove(&self, name: &str) -> io::Result<()> {
            match unlinkat(&self.0, name, UnlinkatFlags::NoRemoveDir) {
                Err(Errno::EISDIR | Errno::EPERM) => Ok(unlinkat(&self.0, name, UnlinkatFlags::RemoveDir)?),
                Err(Errno::ENOENT) => Ok(()),
                result => Ok(result?),
            }
        }
    }
}

/// Only tests install anything here, so this keeps to what they check: no links, no folders.
#[cfg(not(unix))]
mod os {
    use std::fs::{self, File};
    use std::io;
    use std::path::{Path, PathBuf};

    pub(super) struct Folder(PathBuf);

    fn is_link(path: &Path) -> io::Result<bool> {
        Ok(fs::symlink_metadata(path)?.file_type().is_symlink())
    }

    impl Folder {
        pub(super) fn open(parent: &Path, name: &str) -> io::Result<Self> {
            let path = parent.join(name);
            if is_link(&path)? { Err(io::Error::other("a symbolic link")) } else { Ok(Self(path)) }
        }

        pub(super) fn file(&self, name: &str) -> io::Result<File> {
            let path = self.0.join(name);
            if is_link(&path)? { Err(io::Error::other("a symbolic link")) } else { File::open(path) }
        }

        pub(super) fn remove(&self, name: &str) -> io::Result<()> {
            let path = self.0.join(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => fs::remove_dir(path),
                Ok(_) => fs::remove_file(path),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged(dir: &Path) -> Staged {
        Staged::open(dir).unwrap().unwrap()
    }

    #[test]
    fn root_sees_a_request_only_once_everything_is_in_place() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Staged::open(dir.path()).unwrap().is_none());
        let staging = Staging::new(dir.path());
        staging.begin(b"manifest", "sig").unwrap();
        fs::write(staging.partial(), "bin").unwrap();
        assert!(staged(dir.path()).request().is_none());
        assert!(staging.commit("../x").is_err());
        assert!(staged(dir.path()).request().is_none());
        staging.commit("op-7").unwrap();
        let root = staged(dir.path());
        assert_eq!(root.request(), Some(Some("op-7".into())));
        assert_eq!(root.read(MANIFEST_FILE, 100).unwrap(), b"manifest");
        assert_eq!(root.read(SIGNATURE_FILE, 100).unwrap(), b"sig");
        assert_eq!(root.read(BINARY_FILE, 100).unwrap(), b"bin");
        root.take_request().unwrap();
        assert_eq!(root.request(), None);
        root.take_request().unwrap();
    }

    #[test]
    fn a_request_is_taken_back_only_while_root_does_not_have_it() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path());
        assert!(!staging.withdraw().unwrap());
        for taken in [false, true] {
            staging.begin(b"manifest", "sig").unwrap();
            fs::write(staging.partial(), "bin").unwrap();
            staging.commit("op-7").unwrap();
            if taken {
                staged(dir.path()).take_request().unwrap();
            }
            assert_eq!(staging.withdraw().unwrap(), !taken);
            assert_eq!(staged(dir.path()).request(), None);
        }
    }

    #[test]
    fn a_download_resumes_for_the_same_release_and_starts_over_for_another() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path());
        staging.begin(b"one", "sig").unwrap();
        fs::write(staging.partial(), "half").unwrap();
        staging.begin(b"one", "sig").unwrap();
        assert_eq!(fs::read(staging.partial()).unwrap(), b"half");
        staging.begin(b"two, longer", "sig").unwrap();
        assert!(!staging.partial().exists());
        fs::write(staging.partial(), "half").unwrap();
        staging.begin(b"two", "sig").unwrap();
        assert!(!staging.partial().exists());
    }

    #[test]
    fn a_request_that_is_no_file_or_no_id_is_still_seen_and_taken_away() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(FOLDER);
        fs::create_dir_all(folder.join(REQUEST_FILE)).unwrap();
        assert_eq!(staged(dir.path()).request(), Some(None));
        staged(dir.path()).take_request().unwrap();
        for text in ["", "a b", "x\n", &"y".repeat(65), &"z".repeat(100_000)] {
            fs::write(folder.join(REQUEST_FILE), text).unwrap();
            assert_eq!(staged(dir.path()).request(), Some(None), "{}", text.len());
            staged(dir.path()).take_request().unwrap();
            assert_eq!(staged(dir.path()).request(), None);
        }
    }

    #[test]
    fn a_health_mark_says_who_wrote_it() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path());
        staging.mark_healthy(7, "abc").unwrap();
        assert_eq!(staged(dir.path()).health(), Some(Health { build: 7, invocation: "abc".into() }));
        fs::write(dir.path().join(FOLDER).join(HEALTH_FILE), vec![b' '; 10_000]).unwrap();
        assert_eq!(staged(dir.path()).health(), None);
    }

    #[cfg(unix)]
    #[test]
    fn root_follows_no_link_and_waits_for_no_pipe() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("shadow");
        fs::write(&secret, "root's").unwrap();
        let staging = Staging::new(dir.path());
        staging.begin(b"manifest", "sig").unwrap();
        let folder = dir.path().join(FOLDER);
        symlink(&secret, folder.join(BINARY_FILE)).unwrap();
        let error = staged(dir.path()).file(BINARY_FILE).unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
        nix::unistd::mkfifo(&folder.join("pipe"), nix::sys::stat::Mode::S_IRUSR).unwrap();
        assert!(staged(dir.path()).file("pipe").unwrap_err().to_string().contains("not a regular file"));

        // A request that is a link to root's file is removed; the file stays.
        symlink(&secret, folder.join(REQUEST_FILE)).unwrap();
        assert_eq!(staged(dir.path()).request(), Some(None));
        staged(dir.path()).take_request().unwrap();
        assert_eq!(fs::read(&secret).unwrap(), b"root's");

        // The folder itself swapped for a link after it was opened, and before.
        let root = staged(dir.path());
        fs::rename(&folder, dir.path().join("moved")).unwrap();
        symlink(dir.path(), &folder).unwrap();
        assert_eq!(root.read(MANIFEST_FILE, 100).unwrap(), b"manifest");
        assert!(Staged::open(dir.path()).is_err());
    }
}
