//! File-system helpers for the file tools: atomic replacement, per-file locks, binary sniffing
//! and how paths are shown to the model.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Bytes at the start of a file checked for NUL to tell binary files from text.
pub(crate) const SNIFF_BYTES: usize = 8192;

/// Whether `head` (the start of a file) holds binary data.
pub(crate) fn looks_binary(head: &[u8]) -> bool {
    head.iter().take(SNIFF_BYTES).any(|&b| b == 0)
}

/// Writes `bytes` to `path` so that readers see the old content or the new, never a mix: the
/// bytes go to a new file in the same directory, are synced, and the file is renamed over
/// `path`. `permissions` (an existing file's) are given to the new file; without them it gets the
/// defaults of a newly created file.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], permissions: Option<Permissions>) -> io::Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{} has no parent directory", path.display()))
    })?;
    let (temp, mut file) = create_temp(dir)?;
    let mut temp = TempFile { path: temp, keep: false };
    file.write_all(bytes)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp.path, path)?;
    temp.keep = true;
    sync_dir(dir);
    Ok(())
}

/// Temporary files made by this process, for unique names.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates a new, empty temporary file in `dir`; never opens one that already exists.
fn create_temp(dir: &Path) -> io::Result<(PathBuf, File)> {
    const ATTEMPTS: usize = 16;
    for _ in 0..ATTEMPTS {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".andaime-{}-{n}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not pick a free temporary file name"))
}

/// Removes a temporary file on drop unless it was kept (renamed into place).
struct TempFile {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.keep
            && let Err(e) = std::fs::remove_file(&self.path)
        {
            tracing::warn!(path = %self.path.display(), error = %e, "could not remove a temporary file");
        }
    }
}

/// Makes a rename in `dir` durable. Best effort: the new content is already in place.
#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
        tracing::warn!(dir = %dir.display(), error = %e, "could not sync a directory");
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

/// Serializes read-modify-write cycles (`edit`, `write`) on one file, so two calls on the same
/// file cannot lose each other's changes. Keyed by the resolved path.
#[derive(Debug, Default)]
pub(crate) struct FileLocks {
    locks: Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>,
}

/// Size at which unused entries are pruned from [`FileLocks`]; an entry lives while its lock is
/// held or awaited, so the map stays near the number of files being changed at once.
const PRUNE_AT: usize = 64;

impl FileLocks {
    pub(crate) async fn lock(&self, path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            if locks.len() >= PRUNE_AT {
                locks.retain(|_, lock| lock.strong_count() > 0);
            }
            if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.locks.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// `path` as the model sees it: relative to `base` with `/` separators when it is inside, else
/// absolute.
pub(crate) fn display_path(path: &Path, base: &Path) -> String {
    match path.strip_prefix(base) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_owned(),
        Ok(rel) => rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"),
        Err(_) => path.display().to_string(),
    }
}

/// Lines in `text` as an editor counts them: a final newline does not start another line.
pub(crate) fn count_lines(text: &str) -> usize {
    text.lines().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn atomic_write_creates_and_replaces_without_leaving_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        atomic_write(&path, b"one", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        atomic_write(&path, b"two", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(names(dir.path()), ["f.txt"]);
    }

    #[test]
    fn a_failed_atomic_write_leaves_the_old_file_and_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("inside"), "x").unwrap();
        // Renaming a file over a non-empty directory fails on every platform.
        assert!(atomic_write(&target, b"data", None).is_err());
        assert!(target.is_dir());
        assert_eq!(names(dir.path()), ["target"]);
        assert!(atomic_write(Path::new("relative-without-parent"), b"", None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_the_permissions_it_is_given() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o750)).unwrap();
        let existing = std::fs::metadata(&path).unwrap().permissions();
        atomic_write(&path, b"new", Some(existing)).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o750);
    }

    #[tokio::test(start_paused = true)]
    async fn file_locks_serialize_one_path_and_prune_unused_entries() {
        let locks = FileLocks::default();
        let a = Path::new("/w/a.txt");
        let held = locks.lock(a).await;
        // Another call on the same file waits (`timeout` polls once before looking at the clock)...
        assert!(tokio::time::timeout(Duration::ZERO, locks.lock(a)).await.is_err());
        // ...while another file is free.
        let _b = locks.lock(Path::new("/w/b.txt")).await;
        drop(held);
        let _again = locks.lock(a).await;
        for i in 0..PRUNE_AT * 2 {
            drop(locks.lock(&PathBuf::from(format!("/w/{i}"))).await);
        }
        assert!(locks.len() <= PRUNE_AT + 2, "unused entries are pruned: {}", locks.len());
    }

    #[test]
    fn paths_are_shown_relative_to_the_base_when_inside_it() {
        let base = Path::new("/w");
        assert_eq!(display_path(&base.join("src").join("main.rs"), base), "src/main.rs");
        assert_eq!(display_path(base, base), ".");
        assert_eq!(display_path(Path::new("/elsewhere/x"), base), Path::new("/elsewhere/x").display().to_string());
    }

    #[test]
    fn binary_sniffing_and_line_counts() {
        assert!(looks_binary(b"ab\0cd"));
        assert!(!looks_binary(b"plain text\n"));
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
    }
}
