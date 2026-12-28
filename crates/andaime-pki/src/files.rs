//! Owner-only files and directories, written so a crash never leaves a half-written file.

use crate::PkiError;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Writes `contents` to `path`, owner-only (0600 on Unix), replacing it atomically: the bytes go
/// to a temporary file in the same directory, which is synced and renamed over `path`, and the
/// directory is synced so the rename itself survives a crash.
///
/// # Errors
/// Any I/O failure, with the path it concerns.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<(), PkiError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    create_private_dir(dir)?;
    let tmp = temp_path(path);
    let written = write_synced(&tmp, contents).map_err(|source| PkiError::Io { path: tmp.clone(), source });
    let replaced = written.and_then(|()| {
        unless_held(|| fs::rename(&tmp, path)).map_err(|source| PkiError::Io { path: path.to_owned(), source })
    });
    if replaced.is_err() {
        let _ = fs::remove_file(&tmp);
        return replaced;
    }
    sync_dir(dir).map_err(|source| PkiError::Io { path: dir.to_owned(), source })
}

/// Does `op`, which writes, replaces or removes a file. On Windows a scanner or an indexer often
/// opens a file just after it was written, and `op` fails while it does: it is tried again for up
/// to a second.
fn unless_held<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    {
        /// `ERROR_ACCESS_DENIED` and `ERROR_SHARING_VIOLATION`.
        const HELD: [i32; 2] = [5, 32];
        const TRIES: u32 = 50;
        for _ in 1..TRIES {
            match op() {
                Err(e) if e.raw_os_error().is_some_and(|code| HELD.contains(&code)) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                done => return done,
            }
        }
    }
    op()
}

/// `create_dir_all` whose new directories are owner-only (0700) on Unix.
///
/// # Errors
/// Any I/O failure, with the path.
pub fn create_private_dir(path: &Path) -> Result<(), PkiError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|source| PkiError::Io { path: path.to_owned(), source })
}

/// Reads a whole text file, naming the path in the error.
///
/// # Errors
/// The file is missing, unreadable or not UTF-8.
pub fn read_text(path: &Path) -> Result<String, PkiError> {
    fs::read_to_string(path).map_err(|source| PkiError::Io { path: path.to_owned(), source })
}

/// Removes a file if it is there, with the directory synced so the removal survives a crash.
///
/// # Errors
/// Any I/O failure but the file's absence, with the path.
pub(crate) fn remove_private(path: &Path) -> Result<(), PkiError> {
    match unless_held(|| fs::remove_file(path)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(PkiError::Io { path: path.to_owned(), source }),
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    sync_dir(dir).map_err(|source| PkiError::Io { path: dir.to_owned(), source })
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(std::ffi::OsStr::to_os_string).unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

fn write_synced(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = unless_held(|| opts.open(path))?;
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    // Windows cannot open a directory as a file; NTFS journals the rename itself.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_write_replaces_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/dir/secret.key");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(read_text(&path).unwrap(), "two");
        let names: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("secret.key")]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_file_someone_has_open_for_a_moment_is_still_written_and_removed() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.next.key");
        // As a scanner opens it: nobody else may touch the file meanwhile.
        let hold_for_a_moment = |path: &Path| {
            let held = fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap();
            assert!(fs::remove_file(path).is_err());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                drop(held);
            })
        };
        write_private(&path, b"one").unwrap();
        let scanner = hold_for_a_moment(&path);
        write_private(&path, b"two").unwrap();
        scanner.join().unwrap();
        assert_eq!(read_text(&path).unwrap(), "two");
        // The temporary file of a write that was cut short.
        fs::write(temp_path(&path), "thr").unwrap();
        let scanner = hold_for_a_moment(&temp_path(&path));
        write_private(&path, b"three").unwrap();
        scanner.join().unwrap();
        assert_eq!(read_text(&path).unwrap(), "three");
        let scanner = hold_for_a_moment(&path);
        remove_private(&path).unwrap();
        scanner.join().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn removing_a_missing_file_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.next.key");
        remove_private(&path).unwrap();
        write_private(&path, b"k").unwrap();
        remove_private(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn temp_files_of_siblings_do_not_collide() {
        assert_ne!(temp_path(Path::new("d/ca.key")), temp_path(Path::new("d/ca.pem")));
    }

    #[test]
    fn errors_name_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_text(&dir.path().join("missing.pem")).unwrap_err();
        assert!(err.to_string().contains("missing.pem"), "{err}");
    }
}
