//! Key files that only their owner can open: mode 0600 on Unix, an access list with nobody else on
//! it on Windows, where a new file otherwise takes on whatever its folder allows.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

/// Writes `secret` to a new file that nobody else could open at any moment. A file that is there
/// already is never touched.
pub(crate) fn create(path: &Path, secret: &[u8]) -> io::Result<()> {
    let file = crate::files::create_new(path, 0o600)?;
    // Until this file is known to be closed to others, it stays empty.
    let written = os::seal(path, file).and_then(|mut file| {
        file.write_all(secret)?;
        file.sync_all()
    });
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// An error when anyone but the owner could read the file.
pub(crate) fn check(path: &Path) -> io::Result<()> {
    os::check(path)
}

fn open_to_others() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "others can read this file; only its owner should")
}

#[cfg(unix)]
mod os {
    use super::{File, Path, io, open_to_others};
    use std::os::unix::fs::PermissionsExt;

    pub(super) fn seal(path: &Path, file: File) -> io::Result<File> {
        // A file system without modes (a mounted Windows disk) takes the mode and forgets it.
        check(path)?;
        Ok(file)
    }

    pub(super) fn check(path: &Path) -> io::Result<()> {
        let mode = std::fs::metadata(path)?.permissions().mode();
        if mode & 0o077 == 0 { Ok(()) } else { Err(open_to_others()) }
    }
}

#[cfg(windows)]
mod os {
    use super::{File, Path, io, open_to_others};
    use std::ffi::OsStr;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    pub(super) fn seal(path: &Path, file: File) -> io::Result<File> {
        drop(file);
        let grant = format!("*{}:F", own_sid()?);
        tool("icacls.exe", &[path.as_os_str(), "/inheritance:r".as_ref(), "/grant:r".as_ref(), grant.as_ref()])?;
        check(path)?;
        // Somebody may have opened the empty file before it was closed to them, and would read
        // what is written now. Opening it unshared fails while they hold it. (So may a virus
        // scanner, for a moment.)
        let mut tries = 0;
        loop {
            match File::options().write(true).share_mode(0).open(path) {
                Err(_) if tries < 30 => tries += 1,
                result => return result,
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub(super) fn check(path: &Path) -> io::Result<()> {
        if only_owner(&access_list(path)?, &own_sid()?) { Ok(()) } else { Err(open_to_others()) }
    }

    /// The file's access list in Windows' own notation (SDDL), which no language setting changes.
    fn access_list(path: &Path) -> io::Result<String> {
        let saved = crate::files::beside(path, &format!("{}.acl", std::process::id()));
        tool("icacls.exe", &[path.as_os_str(), "/save".as_ref(), saved.as_os_str()])?;
        let bytes = std::fs::read(&saved);
        let _ = std::fs::remove_file(&saved);
        // UTF-16: the file's name on one line, its access list on the next.
        let units: Vec<u16> = bytes?.as_chunks().0.iter().copied().map(u16::from_le_bytes).collect();
        let text = String::from_utf16_lossy(&units);
        text.lines().nth(1).map(str::to_owned).ok_or_else(|| io::Error::other("icacls saved no access list"))
    }

    /// Whether `list` lets in nobody but `owner`, the system and the administrators, who can open
    /// every file anyway, and takes nothing over from the folder.
    pub(super) fn only_owner(list: &str, owner: &str) -> bool {
        let Some((flags, entries)) = list.trim().strip_prefix("D:").and_then(|l| l.split_once('(')) else {
            return false;
        };
        // The built-in administrator account is written as `LA`.
        let known = |who: &str| who == owner || ["SY", "BA"].contains(&who) || (who == "LA" && owner.ends_with("-500"));
        flags.contains('P')
            && entries.trim_end_matches(')').split(")(").all(|entry| {
                let mut fields = entry.split(';');
                fields.next() == Some("A") && fields.nth(4).is_some_and(known) && fields.next().is_none()
            })
    }

    fn own_sid() -> io::Result<String> {
        // `"machine\user","S-1-5-21-..."`
        let line = tool("whoami.exe", &["/user".as_ref(), "/fo".as_ref(), "csv".as_ref(), "/nh".as_ref()])?;
        let sid = line.trim().rsplit(',').next().unwrap_or_default().trim_matches('"');
        if sid.starts_with("S-1-") && sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            Ok(sid.to_owned())
        } else {
            Err(io::Error::other("whoami did not say who runs this"))
        }
    }

    /// Runs a program from the system folder by its full path: `PATH` may hold others of its name.
    fn tool(name: &str, args: &[&OsStr]) -> io::Result<String> {
        let root = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is not set"))?;
        let program = PathBuf::from(root).join("System32").join(name);
        let output = Command::new(program).args(args).stdin(Stdio::null()).output()?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(io::Error::other(format!("{name} could not read or set who may open the file ({})", output.status)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_file_is_closed_to_everyone_else_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.key");
        create(&path, b"first").unwrap();
        check(&path).unwrap();
        assert_eq!(create(&path, b"second").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "nothing is left beside it");
    }

    #[test]
    fn a_file_others_can_read_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.key");
        fs::write(&path, "x").unwrap();
        crate::files::set_mode(&path, 0o640).unwrap();
        assert_eq!(check(&path).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(windows)]
    #[test]
    fn an_access_list_is_read_strictly() {
        let me = "S-1-5-21-1-2-3-1001";
        assert!(os::only_owner(&format!("D:PAI(A;;FA;;;{me})"), me));
        assert!(os::only_owner(&format!("D:P(A;;FA;;;{me})(A;;FA;;;SY)(A;;FA;;;BA)"), me));
        assert!(!os::only_owner(&format!("D:AI(A;;FA;;;{me})"), me), "takes over what the folder allows");
        assert!(!os::only_owner(&format!("D:PAI(A;;FA;;;{me})(A;;FR;;;WD)"), me), "everyone");
        assert!(!os::only_owner(&format!("D:PAI(A;;FA;;;{me})(A;;FR;;;S-1-5-21-1-2-3-1002)"), me));
        assert!(!os::only_owner("D:PAI(A;;FA;;;LA)", me));
        assert!(!os::only_owner("D:NO_ACCESS_CONTROL", me));
        assert!(!os::only_owner("", me));
    }
}
