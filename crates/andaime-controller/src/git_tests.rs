use super::*;

#[test]
fn names_are_checked() {
    for ok in ["linkshort", "rack-holm_2", "a.b"] {
        assert!(valid_project(ok), "{ok}");
    }
    for bad in ["", ".git", "a/b", "a b", "..", &"x".repeat(65)] {
        assert!(!valid_project(bad), "{bad:?}");
    }
    for ok in ["task/T-001", "gate/T-001.2"] {
        assert!(valid_branch(ok), "{ok}");
    }
    for bad in ["main", "task/", "task/a/b", "task/..x", "task/-x", "feature/x", "gate/a b"] {
        assert!(!valid_branch(bad), "{bad:?}");
    }
}

/// By its name alone it would be started by a copy of the whole controller, many times a second.
#[cfg(unix)]
#[test]
fn git_is_started_by_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let git = Repos::new(dir.path()).unwrap().command(None);
    assert!(Path::new(git.as_std().get_program()).is_absolute(), "{git:?}");
}

#[test]
fn full_commit_ids_are_told_from_anything_else() {
    assert!(full_sha(&"a".repeat(40)) && full_sha(&"0123456789abcdef".repeat(4)));
    for bad in ["", "abc1234", &"A".repeat(40), &"g".repeat(40), &"a".repeat(41), "--all", "HEAD~1"] {
        assert!(!full_sha(bad), "{bad:?}");
    }
}
