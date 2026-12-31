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

/// A `docker` whose containers are files: `run --detach` makes one, `rm` removes it, `ps` lists
/// them by agent, and `container inspect` finds them.
const SWEEP_DOCKER: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >>"$d/calls"
case "$1" in
  version) echo 27.0 ;;
  image)
    echo '[{"Id":"sha256:1","Config":{"Labels":{"andaime.sandbox.read-only-root":"true","andaime.sandbox.egress-relay":"socat"}}}]' ;;
  container)
    if [ -e "$d/containers/$3" ]; then
      echo '[{"State":{"Running":true},"Config":{"Labels":{"andaime.worker":"w-01","andaime.spec":"spec"}}}]'
    else
      echo "Error: No such container: $3" >&2
      exit 1
    fi ;;
  ps)
    for f in "$d/containers/"*; do
      [ -e "$f" ] || continue
      n=${f##*/}
      echo "${n#andaime-w-01-}"
    done ;;
  run)
    prev=
    detach=0
    name=
    for a in "$@"; do
      if [ "$a" = "--detach" ]; then detach=1; fi
      if [ "$prev" = "--name" ]; then name=$a; fi
      prev=$a
    done
    if [ "$detach" = 1 ]; then
      mkdir -p "$d/containers"
      : >"$d/containers/$name"
    fi ;;
  rm)
    rm -f "$d/containers/$4" ;;
esac
"#;

/// Whether the fake `docker` can run here: a shell script, in a folder whose owner is not root.
fn fake_docker_runs(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(dir).unwrap().uid() != 0
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Idle agents' containers go, while recent, held, dirty and gate ones stay; the agent's folder
/// stays and the next call makes a container again.
#[tokio::test]
async fn containers_of_idle_agents_go_when_nothing_holds_them() {
    use super::container::CallImage;
    use super::testkit::sandbox;
    use andaime_proto::{Sandbox, gate_sandbox_name};

    let dir = tempfile::tempdir().unwrap();
    if !fake_docker_runs(dir.path()) {
        // No sandbox runs in a folder of root's, nor without Unix.
        return;
    }
    let docker = dir.path().join("docker");
    std::fs::write(&docker, SWEEP_DOCKER).unwrap();
    make_executable(&docker);
    let (ws, data) = (dir.path().join("ws"), dir.path().join("data"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let settings = SandboxSettings { docker, ..SandboxSettings::new("w-01") };
    let sb = Sandboxes::new(settings, &std::fs::canonicalize(&ws).unwrap(), &data);

    let agent = sandbox();
    let root = sb.agent_root(&agent.dir).unwrap();
    std::fs::write(root.join("notes.txt"), "the agent's\n").unwrap();
    let running = sb.ensure(&agent, &root, &CallImage::Current).await.unwrap();
    let name = agent.name.clone();
    let container = sb.container_name(&name);
    // One used just now stays.
    assert_eq!(sb.sweep_idle_agents(AGENT_IDLE).await, 0);
    assert_eq!(sb.list().await.unwrap(), vec![name.clone()]);
    // One quiet for longer than AGENT_IDLE but whose lock is held stays.
    let old = Instant::now() - AGENT_IDLE * 2;
    lock(&sb.used).insert(name.clone(), old);
    let cancel = CancellationToken::new();
    for exclusive in [false, true] {
        let held = sb.hold(&name, exclusive, &cancel).await.unwrap().unwrap();
        assert_eq!(sb.sweep_idle_agents(AGENT_IDLE).await, 0, "exclusive={exclusive}");
        drop(held);
    }
    // One quiet and unlocked but whose last call left it unconfirmed stays.
    sb.mark_dirty(&name, &running);
    assert_eq!(sb.sweep_idle_agents(AGENT_IDLE).await, 0);
    assert_eq!(sb.list().await.unwrap(), vec![name.clone()]);
    lock(&sb.dirty).remove(&name);

    // A gate checkout's container is not an idle agent's, however quiet.
    let gate_dir = "gate-attempts/demo/1.0.abc";
    std::fs::create_dir_all(sb.workspace.join(gate_dir)).unwrap();
    let gate = Sandbox { name: gate_sandbox_name(gate_dir).unwrap(), dir: gate_dir.to_owned(), ..sandbox() };
    let gate_root = sb.folder_of(&gate).unwrap();
    sb.ensure(&gate, &gate_root, &CallImage::Current).await.unwrap();
    lock(&sb.used).insert(gate.name.clone(), old);

    // One Docker has but this run never used goes too.
    std::fs::write(dir.path().join("containers").join(sb.container_name("ghost")), "").unwrap();

    assert_eq!(sb.sweep_idle_agents(AGENT_IDLE).await, 2);
    assert_eq!(sb.list().await.unwrap(), vec![gate.name.clone()]);
    assert!(lock(&sb.used).get(&name).is_none() && !sb.is_dirty(&name));
    // The agent's folder is as it was...
    assert_eq!(std::fs::read_to_string(root.join("notes.txt")).unwrap(), "the agent's\n");
    // ...and the next call makes a container again.
    let again = sb.ensure(&agent, &root, &CallImage::Current).await.unwrap();
    assert_eq!(again, running);
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    let made = |line: &&str| line.contains("run --detach") && line.contains(&format!("--name {container}"));
    assert_eq!(calls.lines().filter(made).count(), 2, "{calls}");
    let mut left = sb.list().await.unwrap();
    left.sort();
    let mut expected = vec![gate.name, name];
    expected.sort();
    assert_eq!(left, expected);
}

/// A long call ends just before a sweep: its container's idle time counts from the call's end,
/// not from when the call began.
#[tokio::test]
async fn a_long_call_that_ends_just_before_a_sweep_keeps_its_container() {
    use super::container::CallImage;
    use super::testkit::sandbox;

    let dir = tempfile::tempdir().unwrap();
    if !fake_docker_runs(dir.path()) {
        return;
    }
    let docker = dir.path().join("docker");
    std::fs::write(&docker, SWEEP_DOCKER).unwrap();
    make_executable(&docker);
    let (ws, data) = (dir.path().join("ws"), dir.path().join("data"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let settings = SandboxSettings { docker, ..SandboxSettings::new("w-01") };
    let sb = Sandboxes::new(settings, &std::fs::canonicalize(&ws).unwrap(), &data);
    let agent = sandbox();
    let root = sb.agent_root(&agent.dir).unwrap();
    let name = agent.name.clone();
    sb.ensure(&agent, &root, &CallImage::Current).await.unwrap();
    // The call began over an hour ago: that was the last time the container was marked used.
    lock(&sb.used).insert(name.clone(), Instant::now() - AGENT_IDLE * 2);
    let cancel = CancellationToken::new();
    let held = sb.hold(&name, true, &cancel).await.unwrap().unwrap();
    // The call ends: its cleanup marks it used before the lock is let go.
    sb.mark_used(&name);
    drop(held);
    assert_eq!(sb.sweep_idle_agents(AGENT_IDLE).await, 0, "the hour counts from the call's end");
    assert_eq!(sb.list().await.unwrap(), vec![name.clone()]);
    // An hour after it ended, the container goes.
    lock(&sb.used).insert(name.clone(), Instant::now() - AGENT_IDLE * 2);
    assert_eq!(sb.sweep_idle_agents(AGENT_IDLE).await, 1);
    assert!(sb.list().await.unwrap().is_empty());
}
