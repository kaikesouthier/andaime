//! A finished checkout goes only when its work is safe elsewhere.

use super::*;
use crate::repo::tests::{checkout, commit, local};

#[tokio::test]
async fn checkout_status_recover_doctor_and_clean_checkout_guard_agent_checkouts() {
    let w = local::world();
    let dir = "agents/a/T-1";
    let missing = w.call(json!({"action": "checkout_status", "dir": dir})).await;
    assert_eq!(
        (missing["exists"].as_bool(), missing["git_dir"].as_bool(), missing["held"].as_bool()),
        (Some(false), Some(false), Some(false)),
        "{missing}"
    );
    let recovered = w.call(json!({"action": "recover_checkout", "dir": dir})).await;
    assert_eq!((recovered["exists"].as_bool(), recovered["held"].as_bool()), (Some(false), Some(false)));

    w.call(checkout(dir, "task/T-1")).await;
    let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
    assert_eq!(
        (status["exists"].as_bool(), status["git_dir"].as_bool(), status["clean"].as_bool()),
        (Some(true), Some(true), Some(true)),
        "{status}"
    );
    assert_eq!(status["branch"].as_str(), Some("task/T-1"));

    // What the project ignores is no work: nothing would commit it.
    w.write("agents/a/T-1/.gitignore", ".tools/\n");
    w.call(commit(dir, "task/T-1", "ignore")).await;
    std::fs::create_dir_all(w.ctx.cwd.join("agents/a/T-1/.tools")).unwrap();
    w.write("agents/a/T-1/.tools/ruff", "x\n");
    let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
    assert_eq!(
        (status["clean"].as_bool(), status["changed"].as_array().map(Vec::len)),
        (Some(true), Some(0)),
        "{status}"
    );
    let synced = w.call(json!({"action": "sync", "dir": dir, "base": "main"})).await;
    assert_eq!(synced["clean"].as_bool(), Some(true), "{synced}");

    // Dirty work is never removed, and the status names it.
    w.write("agents/a/T-1/app.py", "print('dirty')\n");
    w.write("agents/a/T-1/n\u{e9}w [id].txt", "y\n");
    let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
    assert_eq!(status["clean"].as_bool(), Some(false), "{status}");
    assert_eq!(status["changed"], json!(["app.py", "n\u{e9}w [id].txt"]), "{status}");
    assert_eq!(status["changed_count"], 2, "{status}");
    let msg = w.fails(json!({"action": "clean_checkout", "dir": dir, "min_age_secs": 0})).await;
    assert!(msg.contains("uncommitted changes"), "{msg}");
    // Committed and pushed work is cleanable.
    w.call(commit(dir, "task/T-1", "one")).await;
    for bad in ["gate/demo", "agents/a", "agents/a/T-1/deeper", "agents/.git/T-1", "tasks/a/b"] {
        let msg = w.fails(json!({"action": "clean_checkout", "dir": bad, "min_age_secs": 0})).await;
        assert!(msg.contains("not an agent checkout") || msg.contains("relative"), "{bad}: {msg}");
    }
    w.ctx.live.begin("other", vec![dir.into()]);
    let msg = w.fails(json!({"action": "clean_checkout", "dir": dir, "min_age_secs": 0})).await;
    assert!(msg.contains("in use by a running call"), "{msg}");
    w.ctx.live.end("other");

    let doctor = w.call(json!({"action": "doctor"})).await;
    assert_eq!(doctor["workspace"], true);
    assert!(doctor["checkouts"].as_u64().unwrap() >= 1, "{doctor}");
    assert_eq!(doctor["healthy"], doctor["checkouts"], "{doctor}");

    // A folder with no git directory and files in it cannot be proven pushed: left alone.
    let bare_dir = w.ctx.cwd.join("agents/a/T-2");
    std::fs::create_dir_all(&bare_dir).unwrap();
    std::fs::write(bare_dir.join("mine.txt"), "x").unwrap();
    let msg = w.fails(json!({"action": "clean_checkout", "dir": "agents/a/T-2", "min_age_secs": 0})).await;
    assert!(msg.contains("no git directory"), "{msg}");
    std::fs::remove_file(bare_dir.join("mine.txt")).unwrap();
    let cleaned = w.call(json!({"action": "clean_checkout", "dir": "agents/a/T-2", "min_age_secs": 0})).await;
    assert_eq!(cleaned, json!({"cleaned": true, "existed": true}), "an empty folder is removed");

    let cleaned = w.call(json!({"action": "clean_checkout", "dir": dir, "min_age_secs": 0})).await;
    assert_eq!(cleaned, json!({"cleaned": true, "existed": true}));
    assert!(!w.ctx.cwd.join(dir).exists());
    assert!(!w.tool.git_dir_for(&w.ctx.cwd.join(dir)).exists());
}

#[tokio::test]
async fn a_finished_checkout_kept_only_by_a_crash_dump_is_removed() {
    let w = local::world();
    let (dir, branch) = ("agents/a/T-1", "task/T-1");
    w.call(checkout(dir, branch)).await;
    w.write(&format!("{dir}/.gitignore"), "node_modules/\n");
    w.call(commit(dir, branch, "ignore")).await;
    std::fs::write(w.ctx.cwd.join(dir).join("core.1234"), super::super::left_out::tests::elf(4, 1)).unwrap();
    let done = w.call(json!({"action": "tidy_checkouts", "dirs": [dir], "min_age_secs": 0})).await;
    assert_eq!(done["removed"], json!([dir]), "{done}");
    assert!(!w.ctx.cwd.join(dir).exists(), "the dump was removed and then the clean checkout");
    assert!(done["free_disk_mb"].as_u64().is_some(), "the answer says how much room is left: {done}");
}

/// 2,090 folders of finished tasks filled a worker's disk: nothing ever gave their room back.
#[tokio::test]
async fn finished_checkouts_go_and_unsaved_work_stays_without_what_can_be_made_again() {
    let w = local::world();
    for task in ["T-1", "T-2", "T-3"] {
        let (dir, branch) = (format!("agents/a/{task}"), format!("task/{task}"));
        w.call(checkout(&dir, &branch)).await;
        w.write(&format!("{dir}/.gitignore"), "node_modules/\n");
        w.call(commit(&dir, &branch, "ignore")).await;
        std::fs::create_dir_all(w.ctx.cwd.join(&dir).join("node_modules/x")).unwrap();
        w.write(&format!("{dir}/node_modules/x/index.js"), "x\n");
    }
    w.write("agents/a/T-2/draft.txt", "not saved anywhere else\n");
    w.ctx.live.begin("other", vec!["agents/a/T-3".into()]);

    let listed = w.call(json!({"action": "task_checkouts"})).await;
    assert_eq!(listed, json!({"agents": {"a": ["T-1", "T-2"]}}), "one in use is not named");
    let young = w.call(json!({"action": "task_checkouts", "min_age_secs": 3600})).await;
    assert_eq!(young, json!({"agents": {}}));

    let dirs = ["agents/a/T-1", "agents/a/T-2", "agents/a/T-3", "agents/a/T-9", "gate/demo"];
    let done = w.call(json!({"action": "tidy_checkouts", "dirs": dirs, "min_age_secs": 0})).await;
    assert_eq!(done["removed"], json!(["agents/a/T-1", "agents/a/T-9"]), "{done}");
    assert_eq!(done["stripped"], json!(["agents/a/T-2"]), "{done}");
    let kept: Vec<_> = done["kept"].as_array().unwrap().iter().map(|k| k["dir"].as_str().unwrap()).collect();
    assert_eq!(kept, ["agents/a/T-3", "gate/demo"], "{done}");

    let at = |rel: &str| w.ctx.cwd.join("agents/a").join(rel);
    assert!(!at("T-1").exists() && !w.tool.git_dir_for(&at("T-1")).exists());
    assert!(at("T-2/draft.txt").exists() && at("T-2/.gitignore").exists() && !at("T-2/node_modules").exists());
    assert!(at("T-3/node_modules/x/index.js").exists(), "a call is at work in it");
    w.ctx.live.end("other");
}
