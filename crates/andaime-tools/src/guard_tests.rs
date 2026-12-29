use super::*;
use crate::testutil::real_dir;

#[test]
fn relative_paths_resolve_against_cwd_and_dots_are_applied() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    std::fs::create_dir(cwd.join("src")).unwrap();
    let guard = PathGuard::default();
    assert_eq!(guard.resolve(&cwd, "src/main.rs").unwrap(), cwd.join("src").join("main.rs"));
    assert_eq!(guard.resolve(&cwd, "./src/../a/./b.txt").unwrap(), cwd.join("a").join("b.txt"));
    assert_eq!(guard.resolve(&cwd, ".").unwrap(), cwd);
    assert_eq!(guard.resolve(&cwd, "  src  ").unwrap(), cwd.join("src"), "surrounding whitespace is trimmed");
    // Missing directories are fine: `write` creates them.
    assert_eq!(guard.resolve(&cwd, "new/dir/f.txt").unwrap(), cwd.join("new").join("dir").join("f.txt"));
}

#[test]
fn absolute_paths_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    let target = real_dir(other.path()).join("x.txt");
    let resolved = PathGuard::default().resolve(&cwd, target.to_str().unwrap()).unwrap();
    assert_eq!(resolved, target);
}

#[test]
fn forbidden_roots_and_everything_below_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    let data = cwd.join("data");
    std::fs::create_dir(&data).unwrap();
    let guard = PathGuard::new(vec![data.clone()]);
    for path in ["data", "data/key.pem", "data/missing/deeper", "./data", "src/../data/x", "data/."] {
        let err = guard.resolve(&cwd, path).unwrap_err();
        assert!(matches!(err, GuardError::Forbidden(_)), "{path}: {err}");
    }
    assert!(guard.resolve(&cwd, data.to_str().unwrap()).is_err(), "absolute spelling too");
    assert!(guard.resolve(&cwd, "src/data/x").is_ok());
    assert!(guard.resolve(&cwd, "data2/x").is_ok(), "a shared name prefix is not containment");
    assert!(guard.resolve(&data, "..").is_ok(), "leaving the root is fine");
    let msg = guard.resolve(&cwd, "data/key.pem").unwrap_err().to_string();
    assert!(msg.contains("may not access") && msg.contains("key.pem"), "{msg}");
}

#[test]
fn walks_check_entries_without_resolving() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    let guard = PathGuard::new(vec![cwd.join("data")]);
    assert!(guard.is_forbidden(&cwd.join("data")));
    assert!(guard.is_forbidden(&cwd.join("data").join("x")));
    assert!(!guard.is_forbidden(&cwd.join("database")));
    assert!(!guard.is_forbidden(&cwd));
    assert!(!PathGuard::default().is_forbidden(&cwd));
}

#[test]
fn empty_nul_and_relative_inputs_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    let guard = PathGuard::default();
    assert!(matches!(guard.resolve(&cwd, ""), Err(GuardError::Empty)));
    assert!(matches!(guard.resolve(&cwd, "   "), Err(GuardError::Empty)));
    assert!(matches!(guard.resolve(&cwd, "a\0b"), Err(GuardError::Nul)));
    assert!(matches!(guard.resolve(Path::new("relative/cwd"), "x"), Err(GuardError::NotAbsolute(_))));
}

#[test]
fn an_empty_root_is_ignored_rather_than_refusing_everything() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    let guard = PathGuard::new(vec![PathBuf::new()]);
    assert!(guard.resolve(&cwd, "x").is_ok());
}

/// A workspace with two agent folders and the worker's data directory beside them; the
/// guard is confined to `agents/a` and may not touch `data`.
fn confined_layout() -> (tempfile::TempDir, PathBuf, PathGuard) {
    let dir = tempfile::tempdir().unwrap();
    let root = real_dir(dir.path());
    for d in ["ws/agents/a/T-1", "ws/agents/b", "data"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(root.join("data/worker.key"), "secret").unwrap();
    let guard = PathGuard::new(vec![root.join("data")]).confined(&root.join("ws/agents/a"), Some("/work"));
    (dir, root, guard)
}

#[test]
fn a_confined_guard_keeps_paths_in_its_root() {
    let (_dir, root, guard) = confined_layout();
    let a = root.join("ws/agents/a");
    let cwd = a.join("T-1");
    assert_eq!(guard.allowed_root(), Some(a.as_path()));
    assert_eq!(guard.resolve(&cwd, "src/main.rs").unwrap(), cwd.join("src").join("main.rs"));
    assert_eq!(guard.resolve(&cwd, "..").unwrap(), a);
    assert_eq!(guard.resolve(&cwd, a.to_str().unwrap()).unwrap(), a, "the root itself, absolute");
    for path in ["../..", "../../b", "../../b/x", "./../../a/../b", "../../../.."] {
        let err = guard.resolve(&cwd, path).unwrap_err();
        assert!(matches!(err, GuardError::Outside { .. }), "{path}: {err}");
    }
    let outside = root.join("ws/agents/b/x");
    let err = guard.resolve(&cwd, outside.to_str().unwrap()).unwrap_err();
    assert!(matches!(err, GuardError::Outside { .. }), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("the only folder these tools may access") && msg.contains("agents"), "{msg}");
    // The data directory stays forbidden whichever way it is named.
    let key = root.join("data/worker.key");
    assert!(guard.resolve(&cwd, key.to_str().unwrap()).is_err());
    assert!(guard.is_forbidden(&key));
    assert!(guard.is_forbidden(&root.join("ws/agents/b")), "walks skip what is outside");
    assert!(!guard.is_forbidden(&cwd.join("x")));
    assert!(!guard.is_forbidden(&a), "the root itself is inside");
}

#[test]
fn the_alias_names_the_root_and_cannot_climb_out() {
    let (_dir, root, guard) = confined_layout();
    let a = root.join("ws/agents/a");
    let cwd = a.join("T-1");
    assert_eq!(guard.resolve(&cwd, "/work").unwrap(), a);
    assert_eq!(guard.resolve(&cwd, "/work/").unwrap(), a);
    assert_eq!(guard.resolve(&cwd, "/work/T-1/f.txt").unwrap(), cwd.join("f.txt"));
    assert_eq!(guard.resolve(&a, "/work//T-1/./x").unwrap(), cwd.join("x"));
    for path in ["/work/..", "/work/../b", "/work/T-1/../../b/x", "/work/../../../data/worker.key"] {
        let err = guard.resolve(&cwd, path).unwrap_err();
        assert!(matches!(err, GuardError::Outside { .. } | GuardError::Forbidden(_)), "{path}: {err}");
    }
    // Only the alias as a whole path part: `/workshop` is just another path, outside.
    assert!(matches!(guard.resolve(&cwd, "/workshop/x"), Err(GuardError::Outside { .. })));
    // An unconfined guard has no alias.
    assert!(PathGuard::default().through_alias("/work/x").is_none());
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn case_differences_do_not_get_past_the_guard() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = real_dir(dir.path());
    std::fs::create_dir(cwd.join("Data")).unwrap();
    let guard = PathGuard::new(vec![cwd.join("Data")]);
    assert!(matches!(guard.resolve(&cwd, "DATA/x"), Err(GuardError::Forbidden(_))));
    assert!(matches!(guard.resolve(&cwd, "data"), Err(GuardError::Forbidden(_))));
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A workspace and a forbidden data directory beside it.
    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf, PathGuard) {
        let dir = tempfile::tempdir().unwrap();
        let root = real_dir(dir.path());
        let work = root.join("work");
        let data = root.join("data");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::fs::create_dir(&work).unwrap();
        std::fs::write(data.join("key.pem"), "secret").unwrap();
        let guard = PathGuard::new(vec![data.clone()]);
        (dir, work, data, guard)
    }

    #[test]
    fn a_link_into_a_forbidden_root_is_refused() {
        let (_dir, work, data, guard) = layout();
        symlink(&data, work.join("to-data")).unwrap();
        symlink(data.join("key.pem"), work.join("key")).unwrap();
        symlink("../data/sub", work.join("relative")).unwrap();
        for path in ["to-data", "to-data/key.pem", "key", "relative", "relative/new.txt"] {
            let err = guard.resolve(&work, path).unwrap_err();
            assert!(matches!(err, GuardError::Forbidden(_)), "{path}: {err}");
        }
    }

    #[test]
    fn dot_dot_after_a_link_leaves_the_target_not_the_link() {
        let (_dir, work, data, guard) = layout();
        symlink(data.join("sub"), work.join("sub-link")).unwrap();
        // The kernel resolves `sub-link/..` to `data`, so the guard must too.
        let err = guard.resolve(&work, "sub-link/../key.pem").unwrap_err();
        assert!(matches!(err, GuardError::Forbidden(_)), "{err}");
        // A missing component followed by `..` and a link is resolved the same way.
        let err = guard.resolve(&work, "missing/../sub-link/x").unwrap_err();
        assert!(matches!(err, GuardError::Forbidden(_)), "{err}");
    }

    #[test]
    fn links_that_stay_outside_resolve_to_their_target() {
        let (_dir, work, _data, guard) = layout();
        std::fs::create_dir(work.join("real")).unwrap();
        symlink("real", work.join("alias")).unwrap();
        assert_eq!(guard.resolve(&work, "alias/f.txt").unwrap(), work.join("real").join("f.txt"));
    }

    #[test]
    fn a_link_inside_a_forbidden_root_is_refused_even_if_it_points_out() {
        let (_dir, work, data, guard) = layout();
        symlink(&work, data.join("back")).unwrap();
        assert!(matches!(guard.resolve(&work, "../data/back/x"), Err(GuardError::Forbidden(_))));
    }

    #[test]
    fn a_root_named_through_a_link_is_resolved() {
        let (_dir, work, data, _guard) = layout();
        let alias = work.join("data-alias");
        symlink(&data, &alias).unwrap();
        let guard = PathGuard::new(vec![alias]);
        assert!(matches!(guard.resolve(&work, data.to_str().unwrap()), Err(GuardError::Forbidden(_))));
        assert!(guard.is_forbidden(&data.join("key.pem")));
    }

    /// What an agent's shell can do inside its folder: make links that point out of it.
    #[test]
    fn a_confined_guard_refuses_links_that_lead_out() {
        let (_dir, work, data, _guard) = layout();
        let agent = work.join("agents").join("a");
        let other = work.join("agents").join("b");
        std::fs::create_dir_all(agent.join("src")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("notes.txt"), "theirs").unwrap();
        symlink(data.join("key.pem"), agent.join("key")).unwrap();
        symlink(&data, agent.join("data")).unwrap();
        symlink("../b", agent.join("neighbour")).unwrap();
        symlink("/", agent.join("root")).unwrap();
        symlink("src/../../b/notes.txt", agent.join("sneaky")).unwrap();
        symlink("src", agent.join("inside")).unwrap();
        // The guard has no forbidden roots: confinement alone must refuse these.
        let guard = PathGuard::default().confined(&agent, Some("/work"));
        for path in [
            "key",
            "data/key.pem",
            "neighbour/notes.txt",
            "neighbour",
            "root/etc/passwd",
            "sneaky",
            "/work/key",
            "/work/root",
            "inside/../neighbour/notes.txt",
        ] {
            let err = guard.resolve(&agent, path).unwrap_err();
            assert!(matches!(err, GuardError::Outside { .. }), "{path}: {err}");
        }
        assert_eq!(guard.resolve(&agent, "inside/x.rs").unwrap(), agent.join("src").join("x.rs"));
        assert_eq!(guard.resolve(&agent, "/work/inside").unwrap(), agent.join("src"));
    }

    #[test]
    fn a_root_named_through_a_link_is_confined_to_its_target() {
        let (_dir, work, _data, _guard) = layout();
        let real = work.join("real-agent");
        std::fs::create_dir(&real).unwrap();
        let alias = work.join("agent-link");
        symlink(&real, &alias).unwrap();
        let guard = PathGuard::default().confined(&alias, None);
        assert_eq!(guard.allowed_root(), Some(real.as_path()));
        assert_eq!(guard.resolve(&alias, "x").unwrap(), real.join("x"));
        assert!(matches!(guard.resolve(&alias, ".."), Err(GuardError::Outside { .. })));
    }

    #[test]
    fn link_loops_are_reported() {
        let (_dir, work, _data, guard) = layout();
        symlink("b", work.join("a")).unwrap();
        symlink("a", work.join("b")).unwrap();
        assert!(matches!(guard.resolve(&work, "a/x"), Err(GuardError::LinkLoop(_))));
    }
}
