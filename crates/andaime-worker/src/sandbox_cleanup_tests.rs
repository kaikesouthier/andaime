//! What a shell call leaves in the agent's container is killed by the worker, from outside the
//! agent's reach, and nothing else of the agent runs before that is confirmed. Without Docker
//! the cleanup cannot be confirmed, which these tests use to see that it is attempted and that
//! its failure holds everything up. (`tests/sandbox_leftovers.rs` runs it against Docker.)

use super::stop::{DockerStop, RAN_BYTES, what_ran};
use super::*;
use andaime_tools::RemoteStop;

/// Sandboxes whose `docker` does not exist: every cleanup fails.
fn without_docker(dir: &Path) -> Arc<Sandboxes> {
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let settings = SandboxSettings { docker: dir.join("no-docker-here"), ..SandboxSettings::new("w") };
    Arc::new(Sandboxes::new(settings, &std::fs::canonicalize(&ws).unwrap(), &dir.join("data")))
}

fn running() -> Running {
    Running { container: "andaime-w-a".into(), user: "1000:1000".into() }
}

/// The agent can make `docker exec` end on its own, cleanly, while a job it detached keeps
/// running (`(setsid job &); kill -9 $PPID`). How the client ended must not matter: the worker
/// runs its own cleanup after every call, and a call whose cleanup cannot be confirmed fails.
#[tokio::test]
async fn a_shell_call_that_ended_by_itself_still_has_its_leftovers_killed() {
    let dir = tempfile::tempdir().unwrap();
    let sb = without_docker(dir.path());
    sb.mark_dirty("a", &running());
    let mut stop = DockerStop::new(Arc::clone(&sb), "a", running());
    // What the shell runner does once `docker exec` returned and its pipes closed.
    let err = stop.finish().await.unwrap_err();
    assert!(err.contains("could not be confirmed stopped"), "{err}");
    assert!(sb.is_dirty("a"), "the agent stays marked until a cleanup succeeds");
}

#[tokio::test]
async fn nothing_of_the_agent_runs_until_its_last_shell_calls_leftovers_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let sb = without_docker(dir.path());
    let cancel = CancellationToken::new();
    // A call dropped part way (its time ran out): the agent stays marked.
    sb.mark_dirty("a", &running());
    drop(DockerStop::new(Arc::clone(&sb), "a", running()));
    for exclusive in [false, true] {
        let err = sb.hold("a", exclusive, &cancel).await.unwrap_err();
        assert!(matches!(err, SandboxError::Leftovers(_)), "{err}");
    }
    // Another agent is not held up, and removing the container clears the mark.
    assert!(sb.hold("b", false, &cancel).await.unwrap().is_some());
    lock(&sb.dirty).remove("a");
    assert!(sb.hold("a", false, &cancel).await.unwrap().is_some());
}

#[test]
fn the_check_lists_everything_the_containers_cgroup_holds() {
    assert_eq!(top_args("andaime-w-a"), ["top", "andaime-w-a", "-e", "-o", "pid,uid,nlwp,stat"]);
}

/// `docker top` as the CLI prints it, for a frozen container.
fn listing(rows: &[&str]) -> String {
    let mut out = "PID                 UID                 NLWP                STAT\n".to_owned();
    for row in rows {
        out.push_str(&row.split(' ').collect::<Vec<_>>().join("                "));
        out.push('\n');
    }
    out
}

#[test]
fn only_the_containers_own_processes_and_the_dead_may_be_left() {
    let own = ["98161 65534 1 Ss", "98182 65534 1 S"];
    assert_eq!(agents_processes(&listing(&own)).unwrap(), None);
    // A process of the agent's that died and waits to be reaped runs nothing.
    let reaped_soon = [own[0], own[1], "98202 1000 1 Z", "98203 1000 1 X"];
    assert_eq!(agents_processes(&listing(&reaped_soon)).unwrap(), None);
    // Anything else of the agent's is left: frozen (`S`, `D`), stopped, traced...
    for state in ["S", "Ss", "R", "D", "T", "t", "Sl"] {
        let row = format!("98210 1000 1 {state}");
        let left = agents_processes(&listing(&[own[0], &row])).unwrap();
        assert_eq!(left.as_deref(), Some(format!("pid 98210 uid 1000 {state}").as_str()));
    }
    // ...and a process whose main thread exited while another runs on: a zombie with threads.
    let left = agents_processes(&listing(&[own[0], "98300 1000 2 Zl", "98301 1000 1 S"])).unwrap();
    assert_eq!(left.as_deref(), Some("pid 98300 uid 1000 Zl, pid 98301 uid 1000 S"));
    // Root is not the container's own either.
    assert!(agents_processes(&listing(&[own[0], "98400 0 1 S"])).unwrap().is_some());
}

#[test]
fn a_list_that_is_not_as_asked_is_not_trusted() {
    let bad = [
        String::new(),
        "PID UID STAT\n1 65534 S\n".to_owned(),
        listing(&["98161 65534 1"]),
        listing(&["98161 65534 1 Ss extra"]),
        listing(&["98161 nobody 1 Ss"]),
        listing(&["98161 65534 - Ss"]),
        // Without the container's own processes, the list cannot be the container's.
        listing(&[]),
        listing(&["98202 1000 1 Z"]),
    ];
    for out in bad {
        let err = agents_processes(&out).unwrap_err();
        assert!(matches!(err, SandboxError::Docker { what: "top", .. }), "{out:?}: {err}");
    }
}

/// What a command that ran out of time was at is told, the oldest first, without what only carries others.
#[test]
fn what_still_ran_is_named_with_its_age() {
    let list = |rows: &[&str]| format!("PID   UID   ELAPSED   TIME   COMMAND\n{}\n", rows.join("\n"));
    let of = |rows: &[&str]| what_ran(&list(rows));
    assert_eq!(of(&["1 65534 9000 0 /sbin/docker-init -- sleep infinity", "2 65534 9000 0 sleep infinity"]), None);
    let said = of(&[
        "1 65534 9000 0 sleep infinity",
        "20 999 1500 0 /bin/sh -c s=/bin/sh andaime-shell sh ./ci.sh",
        "21 999 1500 2 python3 ci/run.py --lanes 8",
        "25 999 40 38 next-server (v14.2.5)",
        "24 999 1203 4 python3 -m unittest -q tests.test_a",
        "26 999 9 0 [git] <defunct>",
        "27 999 1500 0 bash ci/look.sh",
    ]);
    assert_eq!(
        said.as_deref(),
        Some(
            "python3 ci/run.py --lanes 8 (1500 s, computing for 2), bash ci/look.sh (1500 s, computing for 0), \
             python3 -m unittest -q tests.test_a (1203 s, computing for 4), next-server (v14.2.5) (40 s, computing \
             for 38)"
        )
    );
    let many: Vec<String> = (0..12).map(|n| format!("{n} 999 {n} 0 node {}", "é".repeat(300))).collect();
    let said = of(&many.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
    assert!(said.starts_with("node é") && said.ends_with(" more") && said.len() <= RAN_BYTES + 20, "{said}");
    let more: usize = said.rsplit(' ').nth(1).unwrap().parse().unwrap();
    assert_eq!(said.matches("computing").count() + more, 12, "{said}");
    assert_eq!(what_ran("no such container"), None);
}
