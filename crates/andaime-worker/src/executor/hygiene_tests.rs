//! Headroom before a call: cleanup first, then a typed refusal without creating anything.

use super::*;
use crate::caps::Disk;
use crate::executor::tests::{call, run_new};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn space(free_mb: u64) -> Disk {
    Disk { free_mb, total_mb: 150_000, free_files: 5_000_000, total_files: 10_000_000 }
}

#[tokio::test]
async fn a_full_disk_refuses_writes_and_creates_nothing_but_reads_still_run() {
    let dir = tempfile::tempdir().unwrap();
    let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_disk_probe(|_| space(500));
    std::fs::write(dir.path().join("ws/hi.txt"), "hello").unwrap();
    let out = run_new(&ex, call("w1", "write", json!({"path": "made.txt", "content": "x"}))).await;
    assert!(out.is_error && out.content.contains("disk is too full"), "{}", out.content);
    assert_eq!(out.metadata.get("code").and_then(|v| v.as_str()), Some("fs_full"));
    assert_eq!(out.metadata.get("worker_fault").and_then(serde_json::Value::as_bool), Some(false));
    assert!(!dir.path().join("ws/made.txt").exists(), "no partial file or folder was made");
    let out = run_new(&ex, call("r1", "read", json!({"path": "hi.txt"}))).await;
    assert!(!out.is_error && out.content.contains("hello"), "{}", out.content);
}

#[tokio::test]
async fn a_low_disk_refuses_a_heavy_call_but_not_a_small_write() {
    let dir = tempfile::tempdir().unwrap();
    let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_disk_probe(|_| space(5_000));
    let heavy = run_new(&ex, call("h1", "shell", json!({"command": "echo x > marker.txt"}))).await;
    assert!(heavy.is_error && heavy.content.contains("disk is too full"), "{}", heavy.content);
    assert_eq!(heavy.metadata.get("code").and_then(|v| v.as_str()), Some("fs_full"));
    assert!(!dir.path().join("ws/marker.txt").exists(), "the command did not run");
    let small = run_new(&ex, call("w2", "write", json!({"path": "made.txt", "content": "x"}))).await;
    assert!(!small.is_error, "{}", small.content);
    assert!(dir.path().join("ws/made.txt").is_file());
}

#[tokio::test]
async fn a_disk_that_stays_full_is_not_cleaned_for_every_call() {
    let dir = tempfile::tempdir().unwrap();
    let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_disk_probe(|_| space(500));
    let old = dir.path().join("data/.npm/old");
    let make_old = || {
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "x").unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(long_ago).unwrap();
    };
    make_old();
    let refused = run_new(&ex, call("w1", "write", json!({"path": "made.txt", "content": "x"}))).await;
    assert!(refused.is_error && !old.exists(), "the first call has the disk cleaned: {}", refused.content);
    make_old();
    let refused = run_new(&ex, call("w2", "write", json!({"path": "made.txt", "content": "x"}))).await;
    assert!(refused.is_error && old.exists(), "the next one is told at once: {}", refused.content);
}

#[tokio::test]
async fn cleanup_runs_first_when_the_disk_is_short_and_the_call_goes_on_once_it_has_room() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_disk_probe(move |_| {
        // The first reading (workspace and data) is full; after hygiene it has room.
        if seen.fetch_add(1, Ordering::SeqCst) < 2 { space(500) } else { space(50_000) }
    });
    let old = dir.path().join("data/.npm/old");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, vec![b'x'; 64]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(10 * 24 * 3600))
        .unwrap();
    let out = run_new(&ex, call("w3", "write", json!({"path": "made.txt", "content": "x"}))).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(dir.path().join("ws/made.txt").is_file(), "the call ran after cleanup");
    assert!(!old.exists(), "the hygiene pass removed the old cache file first");
}
