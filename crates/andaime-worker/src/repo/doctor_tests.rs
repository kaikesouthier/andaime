//! The doctor finds what is broken, and the repair sets it aside.

use super::*;
use crate::repo::tests::{checkout, corrupt_reflog, local, sync_readonly};
use std::path::PathBuf;
use std::sync::Arc;

#[tokio::test]
async fn the_doctor_does_not_hold_up_the_runtime() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let w = local::world();
    // On this test's single thread the counter stands still while anything blocks.
    let turns = Arc::new(AtomicU32::new(0));
    let counter = tokio::spawn({
        let turns = Arc::clone(&turns);
        async move {
            loop {
                turns.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        }
    });
    let report = w.call(json!({"action": "doctor"})).await;
    counter.abort();
    assert!(report["toolchain"].is_object(), "{report}");
    let turns = turns.load(Ordering::Relaxed);
    assert!(turns > 500, "the runtime ran only {turns} other turns while the doctor started its programs");
}

fn find_named(root: &Path, name: &str) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).ok()?;
        for entry in entries.filter_map(Result::ok) {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_file() && entry.file_name() == name {
                return Some(entry.path());
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    None
}

#[tokio::test]
async fn doctor_reports_masters_layout_toolchain_and_repair_quarantines_bad_checkouts() {
    let w = local::world();
    let main = w.remote_rev("main");
    w.call(checkout("agents/a/T-1", "task/T-1")).await;
    let dir = "masters/demo/main";
    w.call(sync_readonly(dir, "demo", &main)).await;
    let doctor = w.call(json!({"action": "doctor"})).await;
    assert_eq!(
        (
            doctor["workspace"].as_bool(),
            doctor["checkouts"].as_u64(),
            doctor["healthy"].as_u64(),
            doctor["masters"].as_u64(),
            doctor["masters_healthy"].as_u64(),
            doctor["ok"].as_bool(),
            doctor["problem_count"].as_u64(),
        ),
        (Some(true), Some(1), Some(1), Some(1), Some(1), Some(true), Some(0)),
        "{doctor}"
    );
    assert_eq!(doctor["toolchain"]["git"]["present"], true, "{doctor}");
    assert!(doctor["toolchain"]["python3"].is_object() && doctor["toolchain"]["python"].is_object(), "{doctor}");
    assert!(doctor["free_disk_mb"].as_u64().is_some(), "{doctor}");

    // Corruption in an agent checkout and in a read-only master is reported, not hidden.
    corrupt_reflog(&w, "agents/a/T-1");
    corrupt_reflog(&w, dir);
    let doctor = w.call(json!({"action": "doctor"})).await;
    assert_eq!(
        (doctor["ok"].as_bool(), doctor["healthy"].as_u64(), doctor["masters_healthy"].as_u64()),
        (Some(false), Some(0), Some(0)),
        "{doctor}"
    );
    let problems: Vec<&str> = doctor["problems"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(problems.iter().any(|p| p.contains("agents/a/T-1") && p.contains("reflog")), "{problems:?}");
    assert!(problems.iter().any(|p| p.contains("masters/demo/main") && p.contains("reflog")), "{problems:?}");

    // Repair moves the corrupt agent checkout aside with its files and removes the bad master.
    let repaired = w.call(json!({"action": "repair_workspace"})).await;
    assert_eq!(
        (repaired["quarantined"].as_u64(), repaired["masters_removed"].as_u64()),
        (Some(1), Some(1)),
        "{repaired}"
    );
    assert!(!w.ctx.cwd.join("agents/a/T-1").exists(), "moved out of agents/");
    assert!(!w.ctx.cwd.join(dir).exists(), "bad read-only checkout removed");
    let quarantine_root = w.ctx.cwd.join(".andaime-quarantine");
    assert!(find_named(&quarantine_root, "app.py").is_some(), "quarantine keeps the checkout's files");
    assert!(find_named(&quarantine_root, "T-1.manifest.json").is_some(), "quarantine keeps a manifest");
    assert_eq!(repaired["doctor"]["ok"], true, "{repaired}");
    assert_eq!(w.call(json!({"action": "doctor"})).await["ok"], true);
}
