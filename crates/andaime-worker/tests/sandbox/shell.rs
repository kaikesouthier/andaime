//! What a shell sees and leaves in its sandbox.

use crate::world::{SECRET, World, docker, enabled, processes, sandbox};
use andaime_proto::Sandbox;
use andaime_tools::OutputSink;
use andaime_worker::executor::Start;
use serde_json::json;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;

#[tokio::test]
async fn the_worker_reports_sandboxes_ready() {
    if !enabled("the_worker_reports_sandboxes_ready") {
        return;
    }
    let w = World::new();
    let caps = w.ex.sandboxes().probe().await;
    assert!(caps.ready, "{caps:?}");
    assert!(!caps.docker.is_empty() && caps.problem.is_none(), "{caps:?}");
}

#[tokio::test]
async fn a_shell_cannot_read_the_worker_key_or_anything_outside_the_agents_folder() {
    if !enabled("a_shell_cannot_read_the_worker_key_or_anything_outside_the_agents_folder") {
        return;
    }
    let w = World::new();
    let key = w.path("data/worker.key");
    let workspace = w.path("ws");
    // The agent's folder is /work, and it is all the container has of the worker.
    assert_eq!(w.sh("a", "pwd; ls /work; cat /work/T-1/notes.txt").await, "/work\nT-1\nnotes of a");
    let out = w.shell("a", &format!("cat {}", key.display())).await;
    assert!(out.content.contains("No such file") && !out.content.contains(SECRET), "{}", out.content);
    let out = w.shell("a", &format!("ls {}", workspace.display())).await;
    assert!(out.content.contains("No such file"), "{}", out.content);
    // Nothing on the container's file system holds the key, wherever it might be mounted.
    assert_eq!(w.sh("a", &search_all(SECRET)).await, "", "the key is visible in the sandbox");
    assert_eq!(w.sh("a", "grep -c ' /work ' /proc/self/mounts").await, "1");
    // It runs as the folder's owner, never root, with no capabilities and a read-only root.
    let uid = w.sh("a", "id -u").await;
    assert_ne!(uid, "0");
    assert_eq!(uid, std::fs::metadata(w.path("ws/agents/a")).map(|m| uid_of(&m)).unwrap());
    assert_eq!(w.sh("a", "grep CapEff /proc/self/status").await, "CapEff:\t0000000000000000");
    let out = w.shell("a", "touch /etc/x").await;
    assert!(out.content.contains("Read-only file system"), "{}", out.content);
    w.sh("a", "touch /tmp/x /work/made-inside").await;
    assert!(w.path("ws/agents/a/made-inside").exists());
    // No network but loopback.
    assert_eq!(w.sh("a", "ls /sys/class/net").await, "lo");
}

/// A command that lists every file in the container holding `text`, skipping the kernel's
/// file systems and devices.
fn search_all(text: &str) -> String {
    format!(
        "grep -rlF -D skip --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev -e '{text}' / 2>/dev/null || true"
    )
}

#[cfg(unix)]
fn uid_of(meta: &std::fs::Metadata) -> String {
    std::os::unix::fs::MetadataExt::uid(meta).to_string()
}

#[cfg(not(unix))]
fn uid_of(_meta: &std::fs::Metadata) -> String {
    String::new()
}

#[tokio::test]
async fn a_shell_cannot_see_another_agents_folder() {
    if !enabled("a_shell_cannot_see_another_agents_folder") {
        return;
    }
    let w = World::new();
    let theirs = w.path("ws/agents/b/T-1/notes.txt");
    let out = w.shell("a", &format!("cat {} /work/../b/T-1/notes.txt", theirs.display())).await;
    assert!(!out.content.contains("notes of b"), "{}", out.content);
    assert_eq!(w.sh("a", "ls /work/..").await.lines().filter(|l| *l == "b" || *l == "agents").count(), 0);
    assert_eq!(w.sh("a", &search_all("notes of b")).await, "");
    // And b sees its own folder, not a's.
    assert_eq!(w.sh("b", "cat /work/T-1/notes.txt").await, "notes of b");
    assert_ne!(w.container("a"), w.container("b"));
    assert_eq!(w.containers().len(), 2);
}

#[tokio::test]
async fn the_timeout_kills_the_command_and_everything_it_started() {
    if !enabled("the_timeout_kills_the_command_and_everything_it_started") {
        return;
    }
    let w = World::new();
    let started = std::time::Instant::now();
    let out = w
        .tool(
            "a",
            "shell",
            json!({"command": "sleep 1001 & setsid sleep 1002 & echo started; sleep 1003", "timeout_secs": 2}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.starts_with("started\n[still running when the time was over: ")
            && ["sleep 1001 (", "sleep 1002 (", "sleep 1003 ("].iter().all(|one| out.content.contains(one))
            && !out.content.contains("sh -c")
            && out.content.ends_with("[timed out after 2 s; the command and the processes it started were killed]"),
        "{}",
        out.content
    );
    assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
    // Nothing survived, not even the process that left the group.
    assert_eq!(processes(&w, "a", "sleep 100").await, 0);

    // The worker's own deadline stops it too, and so does a cancel.
    let mut call = w.call(sandbox("a"), "shell", json!({"command": "sleep 1004"}));
    call.timeout = Duration::from_secs(2);
    let out = w.run(call, None).await;
    assert!(out.is_error && out.content.contains("did not finish within 2 s"), "{}", out.content);
    let call = w.call(sandbox("a"), "shell", json!({"command": "echo go; sleep 1005"}));
    let id = call.exec_id.clone();
    let Ok(Start::New(cancel)) = w.ex.begin(&id) else { panic!("new") };
    let (tx, mut rx) = mpsc::channel(8);
    let running = w.ex.run(call, cancel, Some(OutputSink::new(tx)));
    let cancelling = async {
        assert_eq!(rx.recv().await.as_deref(), Some("go\n"), "output streams while it runs");
        w.ex.cancel(&id);
    };
    let ((out, _), ()) = tokio::join!(running, cancelling);
    assert!(out.is_error && out.content.contains("[cancelled;"), "{}", out.content);
    assert_eq!(processes(&w, "a", "sleep 100").await, 0);
}

#[tokio::test]
async fn shell_results_keep_their_shape() {
    if !enabled("shell_results_keep_their_shape") {
        return;
    }
    let w = World::new();
    let out = w.shell("a", "echo out; echo err >&2; exit 3").await;
    assert!(!out.is_error);
    assert!(out.content.contains("out\n") && out.content.contains("err\n"), "{}", out.content);
    assert!(out.content.ends_with("[exit code: 3]"), "{}", out.content);
    assert_eq!(out.metadata["exit_code"], 3);
    // The output cap holds: the beginning and the end are kept.
    let out = w.shell("a", "seq 1 200000").await;
    assert!(out.truncated && out.content.len() <= 64 * 1024, "{}", out.content.len());
    assert!(out.content.starts_with("1\n2\n") && out.content.ends_with("200000\n[exit code: 0]"));
    // What a command leaves running is killed when it ends.
    let started = std::time::Instant::now();
    let out = w.shell("a", "sleep 1006 & echo left").await;
    assert!(
        out.content
            .ends_with("left\n[processes the command left running in the background were killed]\n[exit code: 0]"),
        "{}",
        out.content
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(processes(&w, "a", "sleep 1006").await, 0);
    // One that took much is named. `tail` keeps what has no line break, and waits for the end of it.
    let out = w.shell("a", "(head -c 314572800 /dev/zero; sleep 1006) | tail >/dev/null & sleep 3; exit 4").await;
    let said = out.content.split_once("were killed; the greediest of them: tail (").map(|(_, said)| said);
    let said = said.unwrap_or_else(|| panic!("{}", out.content));
    let megabytes = said.split_once("processor time, ").and_then(|(_, mb)| mb.split_once(" MB)]\n[exit code: 4]"));
    let megabytes: u32 = megabytes.unwrap_or_else(|| panic!("{said}")).0.parse().unwrap();
    assert!((300..400).contains(&megabytes), "{}", out.content);
    // The working directory maps into the container; one outside the folder is refused.
    let mut call = w.call(sandbox("a"), "shell", json!({"command": "pwd"}));
    call.cwd = Some("agents/a/T-1".into());
    assert!(w.run(call, None).await.content.starts_with("/work/T-1\n"));
    let mut call = w.call(sandbox("a"), "shell", json!({"command": "pwd"}));
    call.cwd = Some("agents/b".into());
    let out = w.run(call, None).await;
    assert!(out.is_error && out.content.contains("not allowed"), "{}", out.content);
}

#[tokio::test]
async fn the_container_is_reused_and_made_again_after_docker_rm() {
    if !enabled("the_container_is_reused_and_made_again_after_docker_rm") {
        return;
    }
    let w = World::new();
    assert!(!w.sh("a", "whoami").await.is_empty(), "whoever runs the commands has a name");
    let first = w.sh("a", "hostname; echo kept > /tmp/state").await;
    assert_eq!(w.sh("a", "hostname; cat /tmp/state").await, format!("{first}\nkept"), "the same container");
    assert_eq!(w.containers(), [w.container("a")]);

    docker(&["rm", "--force", &w.container("a")]);
    let again = w.sh("a", "hostname; cat /tmp/state 2>/dev/null || echo fresh").await;
    assert_ne!(again.lines().next(), Some(first.as_str()), "a new container");
    assert!(again.ends_with("fresh"), "{again}");

    // A stopped container is made again too.
    docker(&["kill", &w.container("a")]);
    assert!(w.sh("a", "cat /tmp/state 2>/dev/null || echo fresh").await.ends_with("fresh"));

    // So is one whose settings changed.
    let before = w.sh("a", "hostname").await;
    let call = w.call(Sandbox { memory_mb: 768, ..sandbox("a") }, "shell", json!({"command": "hostname"}));
    let out = w.run(call, None).await;
    assert!(!out.is_error && !out.content.starts_with(&before), "{}", out.content);

    // Removing it leaves the agent's folder.
    w.ex.sandboxes().remove("a").await.unwrap();
    assert!(w.containers().is_empty());
    assert!(w.path("ws/agents/a/T-1/notes.txt").exists());
    w.sh("a", "true").await;
    w.sh("b", "true").await;
    assert_eq!(w.ex.sandboxes().remove_all().await.unwrap(), 2);
    assert!(w.containers().is_empty());
}

#[tokio::test]
async fn a_link_to_the_key_made_in_the_sandbox_is_refused_by_the_file_tools() {
    if !enabled("a_link_to_the_key_made_in_the_sandbox_is_refused_by_the_file_tools") {
        return;
    }
    let w = World::new();
    let key = w.path("data/worker.key");
    let b = w.path("ws/agents/b");
    // The links point at worker paths that do not exist in the container, so making them works.
    w.sh("a", &format!("ln -s {} /work/key && ln -s / /work/root && ln -s {} /work/b", key.display(), b.display()))
        .await;
    let root_key = format!("root{}", key.display());
    for path in ["key", "/work/key", root_key.as_str(), "b/T-1/notes.txt"] {
        let out = w.tool("a", "read", json!({"path": path})).await;
        assert!(out.is_error, "{path}: {}", out.content);
        assert!(!out.content.contains(SECRET) && !out.content.contains("notes of b"), "{}", out.content);
    }
    let out = w.tool("a", "write", json!({"path": "key", "content": "overwritten"})).await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(std::fs::read_to_string(&key).unwrap(), SECRET);
    let out = w.tool("a", "grep", json!({"pattern": format!("{SECRET}|notes of b")})).await;
    assert!(out.content.starts_with("No matches"), "{}", out.content);
    // The agent's own files are fine.
    let out = w.tool("a", "read", json!({"path": "/work/T-1/notes.txt"})).await;
    assert!(!out.is_error && out.content.contains("notes of a"), "{}", out.content);
    assert!(Path::new(&w.path("ws/agents/a/key")).is_symlink());
}
