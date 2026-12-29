//! Names and folders that lead elsewhere are refused.

use super::*;

#[test]
fn names_and_folders_are_checked() {
    for ok in ["main", "task/T-001", "gate/T-001.2"] {
        assert!(valid_branch(ok), "{ok}");
    }
    for bad in ["", "master", "task/", "task/a/b", "task/..", "gate/-x", "refs/heads/main"] {
        assert!(!valid_branch(bad), "{bad:?}");
    }
    assert!(relative_dir("agents/builder-01/T-001").is_ok());
    for bad in ["", "/abs", "../up", "a/../b", "./a"] {
        assert!(relative_dir(bad).is_err(), "{bad:?}");
    }
    assert!(valid_project("linkshort"));
    assert!(!valid_project("../x"));
}

#[test]
fn verbatim_drive_paths_lose_their_prefix() {
    assert_eq!(plain(Path::new(r"\\?\C:\work\a")), PathBuf::from(r"C:\work\a"));
    assert_eq!(plain(Path::new(r"\\?\UNC\server\share")), PathBuf::from(r"\\?\UNC\server\share"));
    assert_eq!(plain(Path::new("/srv/work")), PathBuf::from("/srv/work"));
}
