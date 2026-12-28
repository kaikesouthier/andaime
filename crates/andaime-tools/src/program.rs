//! Where a program is.

use std::path::{Path, PathBuf};

/// The file that `name` is by this process's `PATH`: to start it by, instead of by its name. A path stays
/// as it is, and so does a name that no folder there has.
///
/// A program started by its bare name with a `PATH` of its own takes a copy of this whole process (`fork`)
/// that looks for it. After that every page of memory this process writes to is copied once more. With
/// 1.4 GB and a dozen `git` a second the controller spent four times as long on that as on its work. One
/// started by its path does without.
#[must_use]
pub fn program(name: impl AsRef<Path>) -> PathBuf {
    let name = name.as_ref();
    found(name).unwrap_or_else(|| name.to_owned())
}

#[cfg(unix)]
fn found(name: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    if name.components().count() != 1 {
        return None;
    }
    let runs =
        |file: &PathBuf| std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let dirs = std::env::var_os("PATH")?;
    std::env::split_paths(&dirs).filter(|dir| dir.is_absolute()).map(|dir| dir.join(name)).find(runs)
}

/// Windows has no `fork`, and finds `git.exe` by `git`.
#[cfg(not(unix))]
fn found(_: &Path) -> Option<PathBuf> {
    None
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[test]
    fn a_name_becomes_the_file_that_would_run_and_anything_else_stays() {
        let sh = program("sh");
        assert!(sh.is_absolute() && sh.ends_with("sh"), "{}", sh.display());
        for as_it_is in ["no-such-program-anywhere", "/opt/none/git", "./git", ""] {
            assert_eq!(program(as_it_is), Path::new(as_it_is));
        }
    }
}
