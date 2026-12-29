use super::*;
use std::fs;

const KEY: &str = "0123456789abcdef0123456789abcdef";

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(dir.path()).unwrap();
    (dir, ws)
}

/// A checkout `rel` with one file, and its folder in [`HELD`] with a sidecar naming `rel`.
fn stranded(ws: &Path, key: &str, rel: &str) -> PathBuf {
    let held = ws.join(HELD).join(key);
    fs::create_dir_all(&held).unwrap();
    fs::write(held.join("keep.txt"), "kept").unwrap();
    fs::write(ws.join(HELD).join(format!("{key}{SIDECAR}")), rel).unwrap();
    held
}

#[test]
fn a_held_checkout_records_where_it_belongs_and_goes_back_after_a_failed_move_back() {
    let (_dir, ws) = workspace();
    let work = ws.join("agents/a/T-1");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("keep.txt"), "kept").unwrap();
    let claims = Claims::default();
    let held = Held::take(&ws, &work, true, KEY, &claims).unwrap().unwrap();
    assert_eq!(held.path(), ws.join(HELD).join(KEY).as_path());
    assert!(!work.exists(), "the checkout is held");
    let record = ws.join(HELD).join(format!("{KEY}{SIDECAR}"));
    assert_eq!(fs::read_to_string(&record).unwrap(), "agents/a/T-1");
    // An agent's process puts its own folder back in the way, so moving back fails.
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("agent-file"), "mine").unwrap();
    drop(held);
    assert!(ws.join(HELD).join(KEY).is_dir(), "the checkout stays held");
    assert_eq!(fs::read_to_string(&record).unwrap(), "agents/a/T-1");
    assert!(claims.lock().unwrap().is_empty(), "the claim is released");
    // Once the way is clear the next restore puts it back.
    fs::remove_dir_all(&work).unwrap();
    assert_eq!(restore_stranded(&ws).unwrap(), 1);
    assert_eq!(fs::read_to_string(work.join("keep.txt")).unwrap(), "kept");
    assert!(!ws.join(HELD).join(KEY).exists());
    assert!(!record.exists(), "the record goes with it");
}

#[test]
fn a_checkout_left_held_by_a_crash_goes_back_without_a_repo_call() {
    let (_dir, ws) = workspace();
    let held = stranded(&ws, KEY, "agents/a/T-1");
    assert_eq!(restore_stranded(&ws).unwrap(), 1);
    assert_eq!(fs::read_to_string(ws.join("agents/a/T-1/keep.txt")).unwrap(), "kept");
    assert!(!held.exists());
    assert!(!ws.join(HELD).join(format!("{KEY}{SIDECAR}")).exists());
    assert_eq!(restore_stranded(&ws).unwrap(), 0, "nothing left to do");
}

#[test]
fn a_record_with_nothing_held_is_removed() {
    let (_dir, ws) = workspace();
    let record = ws.join(HELD).join(format!("{KEY}{SIDECAR}"));
    fs::create_dir_all(ws.join(HELD)).unwrap();
    fs::write(&record, "agents/a/T-1").unwrap();
    assert_eq!(restore_stranded(&ws).unwrap(), 0);
    assert!(!record.exists());
}

#[test]
fn restore_never_overwrites_an_occupied_folder() {
    let (_dir, ws) = workspace();
    let held = stranded(&ws, KEY, "agents/a/T-1");
    let work = ws.join("agents/a/T-1");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("mine.txt"), "mine").unwrap();
    assert_eq!(restore_stranded(&ws).unwrap(), 0);
    assert_eq!(fs::read_dir(&work).unwrap().count(), 1, "nothing else was put there");
    assert_eq!(fs::read_to_string(work.join("mine.txt")).unwrap(), "mine");
    assert!(held.join("keep.txt").is_file(), "the checkout stays held");
    assert!(ws.join(HELD).join(format!("{KEY}{SIDECAR}")).is_file());
    // A link in the folder's place counts as occupied too.
    fs::remove_dir_all(&work).unwrap();
    let elsewhere = ws.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &work).unwrap();
    assert_eq!(restore_stranded(&ws).unwrap(), 0);
    assert!(work.is_symlink() && fs::read_dir(&elsewhere).unwrap().next().is_none());
    // With the way clear, it goes back.
    fs::remove_file(&work).unwrap();
    assert_eq!(restore_stranded(&ws).unwrap(), 1);
    assert_eq!(fs::read_to_string(work.join("keep.txt")).unwrap(), "kept");
}

#[test]
fn restore_refuses_bad_records_and_follows_no_link() {
    let (_dir, ws) = workspace();
    let outside = ws.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(ws.join("agents")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("agents/evil")).unwrap();
    let child = |name: &str| format!("{name:0>32}");
    let cases = [
        (child("a"), "../outside/T"),
        (child("b"), "/agents/a/T"),
        (child("c"), "agents/a/../b"),
        (child("d"), "agents/a//T"),
        (child("e"), ".andaime-held/T"),
        (child("f"), "agents/evil/T"),
    ];
    let mut held = Vec::new();
    for (key, rel) in &cases {
        held.push(stranded(&ws, key, rel));
    }
    // A record that is a link, and one that is not a file, are no records.
    for key in ["1".repeat(32), "2".repeat(32)] {
        held.push(ws.join(HELD).join(&key));
        fs::create_dir_all(ws.join(HELD).join(&key)).unwrap();
        fs::write(ws.join(HELD).join(&key).join("keep.txt"), "kept").unwrap();
    }
    let real = ws.join("real-record");
    fs::write(&real, "agents/a/T").unwrap();
    std::os::unix::fs::symlink(&real, ws.join(HELD).join(format!("{}{SIDECAR}", "1".repeat(32)))).unwrap();
    fs::create_dir_all(ws.join(HELD).join(format!("{}{SIDECAR}", "2".repeat(32)))).unwrap();
    assert_eq!(restore_stranded(&ws).unwrap(), 0);
    for path in held {
        assert!(path.join("keep.txt").is_file(), "{} stays held", path.display());
    }
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "nothing went through a link");
    assert!(!ws.join("T").exists() && !ws.join("agents/a/../b").exists());
}

#[test]
fn a_checkout_another_call_holds_is_left_to_that_call() {
    let (_dir, ws) = workspace();
    let held = stranded(&ws, KEY, "agents/a/T-1");
    let claims = claims_for(&ws);
    claims.lock().unwrap().insert(OsString::from(KEY));
    assert_eq!(restore_stranded(&ws).unwrap(), 0, "another call holds it now");
    assert!(held.is_dir() && !ws.join("agents/a/T-1").exists());
    claims.lock().unwrap().remove(OsStr::new(KEY));
    assert_eq!(restore_stranded(&ws).unwrap(), 1);
    assert!(ws.join("agents/a/T-1/keep.txt").is_file());
}
