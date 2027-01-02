//! Orphaned git directories and empty folders go; live, held and claimed ones stay.

use super::*;
use crate::repo::git_dir::{HALF_MADE, work_tree_hash};
use crate::repo::hold::HELD;
use crate::repo::tests::{checkout, local};

fn sweep(w: &local::World, min_age: Duration) -> Swept {
    sweep_sync(&plain(&w.tool.workspace), &plain(&w.tool.git_dirs), &w.tool.claims, &w.ctx.live, min_age)
}

#[tokio::test]
async fn orphan_git_dirs_go_but_live_held_and_claimed_checkouts_stay() {
    let w = local::world();
    let dir = "agents/a/T-1";
    w.call(checkout(dir, "task/T-1")).await;
    let work = w.ctx.cwd.join(dir);
    let git = w.tool.git_dir_for(&work);
    let key = work_tree_hash(&work);
    assert!(git.is_dir());
    assert_eq!(sweep(&w, Duration::ZERO), Swept::default(), "a live work tree keeps its git directory");

    // Held in `.andaime-held` (the move left the work tree there): its git directory stays.
    let held = w.ctx.cwd.join(HELD).join(&key);
    std::fs::create_dir_all(&held).unwrap();
    std::fs::remove_dir_all(&work).unwrap();
    let swept = sweep(&w, Duration::ZERO);
    assert_eq!(swept.git_dirs, 0, "a held checkout keeps its git directory");
    assert!(git.is_dir(), "held");
    std::fs::remove_dir_all(&held).unwrap();

    // Claimed by a running repo call: it stays too.
    w.tool.claims.lock().unwrap().insert(OsString::from(&key));
    let swept = sweep(&w, Duration::ZERO);
    assert_eq!(swept.git_dirs, 0, "a claimed checkout keeps its git directory");
    assert!(git.is_dir(), "claimed");
    w.tool.claims.lock().unwrap().remove(OsStr::new(&key));

    // A young orphan stays, an old one goes (and the empty agent folders with it).
    let swept = sweep(&w, Duration::from_secs(3600));
    assert_eq!(swept.git_dirs, 0, "young orphans stay");
    assert!(git.is_dir());
    let swept = sweep(&w, Duration::ZERO);
    assert_eq!(swept.git_dirs, 1, "{swept:?}");
    assert!(!git.exists(), "the orphaned git directory is gone");
    assert!(!w.ctx.cwd.join("agents/a").exists(), "the empty agent folder is gone too");
    assert!(!w.tool.git_dirs.join("agents/a").exists(), "and its empty git folder");
}

#[tokio::test]
async fn the_empty_folders_of_old_preflights_go() {
    let w = local::world();
    for dir in ["preflight/demo/T-1", "preflight/demo/T-2/abc-1", "preflight/demo/T-3", "preflight/other/T-1"] {
        std::fs::create_dir_all(w.ctx.cwd.join(dir)).unwrap();
    }
    assert_eq!(sweep(&w, Duration::from_secs(60)).empty_dirs, 0, "a new one may be about to get its checkout");
    w.ctx.live.begin("c1", vec!["preflight/demo/T-3/new".into()]);
    assert_eq!(sweep(&w, Duration::ZERO).empty_dirs, 2);
    w.ctx.live.end("c1");
    let left = |dir: &str| w.ctx.cwd.join(dir).is_dir();
    assert!(!left("preflight/demo/T-1") && !left("preflight/other/T-1"));
    assert!(left("preflight/demo/T-2/abc-1"), "a checkout is not this sweep's to remove");
    assert!(left("preflight/demo/T-3"), "a call makes its checkout there");
}

#[tokio::test]
async fn half_made_git_dirs_empty_task_folders_and_gate_roots() {
    let w = local::world();
    // A gate checkout's git directory is expected, so it is not an orphan.
    let gate = "gate-attempts/demo/1.0.a";
    let gate_work = w.ctx.cwd.join(gate);
    std::fs::create_dir_all(&gate_work).unwrap();
    let gate_git = w.tool.git_dir_for(&gate_work);
    std::fs::create_dir_all(&gate_git).unwrap();
    // A half-made git directory left by a killed checkout.
    let partial = w.tool.git_dirs.join(format!("deadbeef.{HALF_MADE}"));
    std::fs::create_dir_all(&partial).unwrap();
    // Empty task and agent folders.
    std::fs::create_dir_all(w.ctx.cwd.join("agents/b/T-0")).unwrap();
    // A non-empty task folder stays.
    std::fs::create_dir_all(w.ctx.cwd.join("agents/c/T-0")).unwrap();
    std::fs::write(w.ctx.cwd.join("agents/c/T-0/keep.txt"), "x").unwrap();

    let swept = sweep(&w, Duration::ZERO);
    assert_eq!((swept.partials, swept.empty_dirs), (1, 2), "{swept:?}");
    assert!(gate_git.is_dir(), "a gate checkout's git directory is expected");
    assert!(!partial.exists(), "a half-made git directory is gone");
    assert!(!w.ctx.cwd.join("agents/b").exists(), "an empty agent folder is gone");
    assert!(w.ctx.cwd.join("agents/c/T-0/keep.txt").is_file(), "a non-empty checkout stays");
    // A live call's empty folder is not removed either.
    std::fs::create_dir_all(w.ctx.cwd.join("agents/d/T-0")).unwrap();
    w.ctx.live.begin("c1", vec!["agents/d/T-0".into()]);
    let swept = sweep(&w, Duration::ZERO);
    assert_eq!(swept.empty_dirs, 0, "{swept:?}");
    assert!(w.ctx.cwd.join("agents/d/T-0").is_dir());
    w.ctx.live.end("c1");
}
