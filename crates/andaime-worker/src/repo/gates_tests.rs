//! Only what the gate made is removed, and nothing that a call uses.

use super::*;
use crate::repo::GIT_DIRS;
use crate::repo::git_dir::{HALF_MADE, set_half_made_aside};
use crate::repo::tests::{checkout, local, sync_readonly};

#[tokio::test]
async fn clean_gate_removes_only_gate_roots_with_their_git_dirs() {
    let w = local::world();
    for dir in [
        "gate-attempts/demo/1.0.a",
        "gate-batches/demo/2.b",
        "gate-main/demo/1.0.x",
        "gate-audit/demo/1.0",
        "gate-test/demo/1.0",
        "gate-baselines/demo/1.0.2.abc",
        "preflight/demo/T-1/abc",
        "gate/demo",
    ] {
        let work = w.ctx.cwd.join(dir);
        std::fs::create_dir_all(work.join("nested")).unwrap();
        std::fs::write(work.join("f.txt"), "x").unwrap();
        let git = w.tool.git_dir_for(&work);
        std::fs::create_dir_all(&git).unwrap();
        let git_nested = w.tool.git_dir_for(&work.join("nested"));
        std::fs::create_dir_all(&git_nested).unwrap();
        let half = git.with_extension(HALF_MADE);
        std::fs::create_dir_all(half.join("objects")).unwrap();
        let out = w.call(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
        assert_eq!(out, json!({"cleaned": true, "existed": true}), "{dir}");
        assert!(!work.exists(), "{dir} removed");
        assert!(!git.exists() && !git_nested.exists(), "{dir}: nested git dirs removed");
        assert!(!half.exists(), "{dir}: and the one that was never finished");
    }
    for bad in [
        "gate",
        "gate-attempts",
        "gate-attempts/demo",
        "gate-attempts/demo/a/b",
        "gate-attempts/demo/.git",
        "gate-baselines",
        "gate-baselines/demo",
        "other/demo/x",
        "../gate-attempts/demo/x",
        "/abs/gate-attempts/demo/x",
        "gate/demo/sub",
        "preflight/demo/T-1",
    ] {
        let msg = w.fails(json!({"action": "clean_gate", "dir": bad, "min_age_secs": 0})).await;
        assert!(msg.contains("relative folder") || msg.contains("not a gate checkout"), "{bad}: {msg}");
    }
    let gone = "gate-attempts/demo/9.9.none";
    let half = w.tool.git_dir_for(&w.ctx.cwd.join(gone)).with_extension(HALF_MADE);
    std::fs::create_dir_all(&half).unwrap();
    let out = w.call(json!({"action": "clean_gate", "dir": gone, "min_age_secs": 0})).await;
    assert_eq!(out, json!({"cleaned": false, "existed": false}), "a missing directory is not an error");
    assert!(!half.exists(), "its git directory was begun, and nothing else");
}

#[test]
fn what_an_earlier_run_left_half_made_is_set_aside() {
    let data = tempfile::tempdir().unwrap();
    assert_eq!(set_half_made_aside(data.path()), None);
    let dirs = data.path().join(GIT_DIRS);
    let whole = ["0a.git", "agents/builder-01/0b.git"].map(|d| dirs.join(d));
    let half = ["0c.git.partial", "agents/builder-01/0d.git.partial"].map(|d| dirs.join(d));
    for dir in whole.iter().chain(&half) {
        std::fs::create_dir_all(dir.join("objects")).unwrap();
    }
    let aside = set_half_made_aside(data.path()).unwrap();
    assert!(half.iter().all(|dir| !dir.exists()) && whole.iter().all(|dir| dir.join("objects").is_dir()));
    assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 2);
    // The next start still has them, if nobody came to remove them.
    assert_eq!(set_half_made_aside(data.path()), Some(aside));
}

#[tokio::test]
async fn clean_gate_honours_min_age_and_refuses_a_directory_a_running_call_uses() {
    let w = local::world();
    let dir = "gate-attempts/demo/1.0.a";
    std::fs::create_dir_all(w.ctx.cwd.join(dir)).unwrap();
    let out = w.call(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 60})).await;
    assert_eq!(out, json!({"cleaned": false, "existed": true, "young": true}), "it stays, and nothing failed");
    assert!(w.ctx.cwd.join(dir).is_dir());
    w.ctx.live.begin("other", vec![dir.into()]);
    let msg = w.fails(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
    assert!(msg.contains("in use by a running call"), "{msg}");
    w.ctx.live.end("other");
    w.ctx.live.begin("other", vec!["gate-attempts/demo".into()]);
    let msg = w.fails(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
    assert!(msg.contains("in use by a running call"), "an ancestor path overlaps too: {msg}");
    w.ctx.live.end("other");
    let out = w.call(json!({"action": "clean_gate", "dir": dir, "min_age_secs": 0})).await;
    assert_eq!(out, json!({"cleaned": true, "existed": true}));
}

#[test]
fn a_gate_checkout_is_not_removed_further_once_its_call_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (workspace, git_dirs) = (dir.path().join("ws"), dir.path().join("git-dirs"));
    let work = workspace.join("gate-attempts/demo/1.0.a");
    let git = git_dir_for_sync(&workspace, &git_dirs, &work.join("packages/deep"));
    for made in [work.join("packages/deep"), git.clone()] {
        std::fs::create_dir_all(made).unwrap();
    }
    let ended = CancellationToken::new();
    ended.cancel();
    assert!(remove_gate_checkout(&workspace, &git_dirs, &work, &ended).is_err());
    assert!(work.exists() && git.exists());
    remove_gate_checkout(&workspace, &git_dirs, &work, &CancellationToken::new()).unwrap();
    assert!(!work.exists() && !git.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn clean_gate_refuses_a_link_under_the_gate_root() {
    let w = local::world();
    let elsewhere = w.ctx.cwd.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep.txt"), "keep").unwrap();
    std::fs::create_dir_all(w.ctx.cwd.join("gate-attempts/demo")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, w.ctx.cwd.join("gate-attempts/demo/link")).unwrap();
    let msg = w.fails(json!({"action": "clean_gate", "dir": "gate-attempts/demo/link", "min_age_secs": 0})).await;
    assert!(msg.contains("link"), "{msg}");
    assert!(elsewhere.join("keep.txt").exists(), "the link target is untouched");
}

#[tokio::test]
async fn sweep_gate_dirs_removes_old_new_root_dirs_and_never_touches_legacy_gate() {
    let w = local::world();
    let dirs = [
        "gate-attempts/demo/old",
        "gate-batches/demo/old",
        "gate-main/demo/old",
        "gate-audit/demo/old",
        "gate-test/demo/old",
        "preflight/demo/T-1/old",
    ];
    for dir in dirs {
        let work = w.ctx.cwd.join(dir);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("f.txt"), "x").unwrap();
        std::fs::create_dir_all(w.tool.git_dir_for(&work)).unwrap();
    }
    std::fs::create_dir_all(w.ctx.cwd.join("gate/demo")).unwrap();
    let removed = w.tool.sweep_gate_dirs(std::time::Duration::ZERO);
    assert_eq!(removed, dirs.len());
    for dir in dirs {
        let work = w.ctx.cwd.join(dir);
        assert!(!work.exists(), "{dir} swept");
        assert!(!w.tool.git_dir_for(&work).exists(), "{dir}: git dir swept");
    }
    assert!(w.ctx.cwd.join("gate/demo").exists(), "the legacy gate checkout is never swept");
}

#[tokio::test]
async fn gate_checkouts_names_the_old_ones_nobody_uses() {
    let w = local::world();
    let dirs = ["gate-attempts/demo/1.0.a", "gate-main/demo/1.0.b", "gate-audit/demo/1.0", "preflight/demo/T-1/c"];
    for dir in dirs.into_iter().chain(["gate/demo", "masters/demo/main", "agents/a/T-1", "preflight/demo/T-2"]) {
        std::fs::create_dir_all(w.ctx.cwd.join(dir)).unwrap();
    }
    std::fs::write(w.ctx.cwd.join("gate-attempts/demo/note.txt"), "x").unwrap();
    w.ctx.live.begin("exec-1", vec!["gate-main/demo/1.0.b/panel".to_owned()]);
    let out = w.call(json!({"action": "gate_checkouts", "min_age_secs": 0})).await;
    assert_eq!(out, json!({"dirs": ["gate-attempts/demo/1.0.a", "gate-audit/demo/1.0", "preflight/demo/T-1/c"]}));
    w.ctx.live.end("exec-1");
    let out = w.call(json!({"action": "gate_checkouts", "min_age_secs": 3600})).await;
    assert_eq!(out, json!({"dirs": []}), "a new one is its maker's");
    assert!(dirs.iter().all(|dir| w.ctx.cwd.join(dir).is_dir()), "it only looks");
}

#[tokio::test]
async fn sweep_gates_action_removes_old_gate_dirs_skips_live_and_keeps_legacy() {
    let w = local::world();
    let old = ["gate-attempts/demo/old", "gate-main/demo/old", "preflight/demo/T-1/old"];
    for dir in old {
        let work = w.ctx.cwd.join(dir);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("f.txt"), "x").unwrap();
        std::fs::create_dir_all(w.tool.git_dir_for(&work)).unwrap();
    }
    let live = "gate-attempts/demo/live";
    let live_work = w.ctx.cwd.join(live);
    std::fs::create_dir_all(&live_work).unwrap();
    std::fs::write(live_work.join("f.txt"), "x").unwrap();
    std::fs::create_dir_all(w.tool.git_dir_for(&live_work)).unwrap();
    w.ctx.live.begin("exec-1", vec![live.to_owned()]);
    std::fs::create_dir_all(w.ctx.cwd.join("gate/demo")).unwrap();

    let out = w.call(json!({"action": "sweep_gates", "min_age_secs": 0})).await;
    assert_eq!(
        (out["cleaned"].as_u64(), out["skipped"].as_u64(), out["failed"].as_u64()),
        (Some(3), Some(1), Some(0)),
        "{out}"
    );
    for dir in old {
        let work = w.ctx.cwd.join(dir);
        assert!(!work.exists(), "{dir} swept");
        assert!(!w.tool.git_dir_for(&work).exists(), "{dir}: git dir swept");
    }
    assert!(live_work.exists() && w.tool.git_dir_for(&live_work).exists(), "a live call's checkout is skipped");
    assert!(w.ctx.cwd.join("gate/demo").exists(), "the legacy gate checkout is never swept");

    // The default age protects a fresh checkout.
    let fresh = w.ctx.cwd.join("gate-attempts/demo/fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    let out = w.call(json!({"action": "sweep_gates"})).await;
    assert_eq!(out["cleaned"].as_u64(), Some(0), "{out}");
    assert!(fresh.exists(), "a fresh checkout is younger than the default grace");
    w.ctx.live.end("exec-1");
}

#[tokio::test]
async fn a_deleted_project_goes_with_all_it_has_and_no_other_loses_anything() {
    let w = local::world();
    for (dir, task) in [("agents/shop_a/T-1", "T-1"), ("agents/a/T-2", "T-2"), ("agents/shop-2_a/T-3", "T-3")] {
        w.call(checkout(dir, &format!("task/{task}"))).await;
        w.write(&format!("{dir}/draft.txt"), "not saved anywhere else\n");
    }
    let main = w.remote_rev("main");
    w.call(sync_readonly("masters/demo/main", "demo", &main)).await;
    let of = |rel: &str| (w.ctx.cwd.join(rel), w.tool.git_dir_for(&w.ctx.cwd.join(rel)));
    let there = |rel: &str| {
        let (work, git) = of(rel);
        (work.exists(), git.exists())
    };
    let store = w.tool.git_dirs.with_file_name("git-stores").join("demo.git");
    assert!(store.exists() && there("masters/demo/main") == (true, true));

    // A call still at work in one of them: nothing goes.
    w.ctx.live.begin("other", vec!["agents/shop_a/T-1".into()]);
    let why = w.fails(json!({"action": "forget", "project": "demo", "agents": "shop_"})).await;
    assert!(why.contains("in use"), "{why}");
    w.ctx.live.end("other");
    assert!(store.exists() && there("masters/demo/main") == (true, true));

    for bad in ["../demo", ""] {
        w.fails(json!({"action": "forget", "project": bad})).await;
    }
    for bad in ["shop", "../_", "a_b_"] {
        w.fails(json!({"action": "forget", "project": "demo", "agents": bad})).await;
    }
    // A new project has its name: only what was its agents' goes.
    let done = w.call(json!({"action": "forget", "agents": "shop_"})).await;
    assert_eq!(done, json!({"agents": ["shop_a"]}));
    assert_eq!((there("agents/shop_a/T-1"), there("masters/demo/main")), ((false, false), (true, true)));
    assert!(store.exists());
    let done = w.call(json!({"action": "forget", "project": "demo", "agents": "shop_"})).await;
    assert_eq!(done, json!({"agents": []}));
    for gone in ["agents/shop_a/T-1", "masters/demo/main"] {
        assert_eq!(there(gone), (false, false), "{gone}");
    }
    assert!(!store.exists() && !w.ctx.cwd.join("agents/shop_a").exists());
    for kept in ["agents/a/T-2", "agents/shop-2_a/T-3"] {
        assert_eq!(there(kept), (true, true), "{kept} is another project's");
        assert!(w.ctx.cwd.join(kept).join("draft.txt").exists());
    }

    // Again, and for the plain names: another project's agents never count among them.
    let done = w.call(json!({"action": "forget", "project": "demo", "agents": ""})).await;
    assert_eq!(done, json!({"agents": ["a"]}));
    assert_eq!((there("agents/a/T-2"), there("agents/shop-2_a/T-3")), ((false, false), (true, true)));
    w.call(checkout("agents/b/T-4", "task/T-4")).await;
    assert!(store.exists(), "a new project of that name is fetched anew");
}
