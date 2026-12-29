//! Who has the lock, and what a machine without Docker says.

use super::run_spec::SLICE;
use super::testkit::{sandboxes, spec, value};
use super::*;

#[test]
fn sandboxes_share_a_limit_where_the_machine_has_one() {
    let dir = tempfile::tempdir().unwrap();
    let unit = dir.path().join("andaime.slice");
    let args = spec().args().unwrap();
    assert_eq!(in_slice(args.clone(), &unit), args, "the machine has none");
    std::fs::write(&unit, "[Slice]").unwrap();
    let shared = in_slice(args.clone(), &unit);
    assert_eq!((shared[0].as_str(), value(&shared, "--cgroup-parent")), ("run", Some(SLICE)));
    assert_eq!(shared[3..], args[1..]);
}

#[tokio::test(start_paused = true)]
async fn file_tools_share_the_agent_lock_and_a_shell_call_has_it_alone() {
    let dir = tempfile::tempdir().unwrap();
    let sb = sandboxes(dir.path());
    let cancel = CancellationToken::new();
    let read_a = sb.hold("a", false, &cancel).await.unwrap().unwrap();
    let read_b = sb.hold("a", false, &cancel).await.unwrap().unwrap();
    // A shell call waits for the file tools...
    let waiting = tokio::time::timeout(Duration::from_millis(20), sb.hold("a", true, &cancel)).await;
    assert!(waiting.is_err());
    // ...while another agent is not held up.
    let _other = sb.hold("b", true, &cancel).await.unwrap().unwrap();
    drop(read_a);
    drop(read_b);
    let shell = sb.hold("a", true, &cancel).await.unwrap().unwrap();
    let waiting = tokio::time::timeout(Duration::from_millis(20), sb.hold("a", false, &cancel)).await;
    assert!(waiting.is_err(), "file tools wait for the shell call");
    // A cancelled wait gives up.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(sb.hold("a", false, &cancelled).await.unwrap().is_none());
    drop(shell);
    assert!(sb.hold("a", false, &cancel).await.unwrap().is_some());
}

#[test]
fn unused_locks_are_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let sb = sandboxes(dir.path());
    let kept = sb.lock_of("kept");
    for i in 0..PRUNE_LOCKS_AT * 2 {
        drop(sb.lock_of(&format!("a-{i}")));
    }
    assert!(lock(&sb.locks).len() <= PRUNE_LOCKS_AT + 1);
    assert!(Arc::ptr_eq(&kept, &sb.lock_of("kept")), "a lock in use is never replaced");
}

#[tokio::test]
async fn without_docker_the_probe_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = SandboxSettings::new("w");
    settings.docker = dir.path().join("no-docker-here");
    let ws = std::fs::canonicalize(dir.path()).unwrap();
    let sb = Sandboxes::new(settings, &ws, &ws.join("data"));
    let caps = sb.probe().await;
    assert!(!caps.ready);
    assert_eq!(caps.image, DEFAULT_IMAGE);
    assert!(caps.problem.is_some_and(|p| !p.is_empty()));
}
