//! A checkout's git directory, and a checkout that is sealed after its build.

use crate::network::web_server;
use crate::world::{World, enabled, sandbox};
use andaime_proto::{Network, Sandbox};
use std::time::Duration;

#[tokio::test]
async fn the_agent_reads_its_checkouts_git_directory_but_cannot_change_it() {
    if !enabled("the_agent_reads_its_checkouts_git_directory_but_cannot_change_it") {
        return;
    }
    let w = World::new();
    // A checkout as the repo tool makes it for a sandboxed agent: the git directory in the
    // worker's data directory, among the agent's, and a `.git` file in the work tree pointing
    // where the sandbox mounts them.
    let git_dir = w.path("data/git-dirs/agents/a/T-1.git");
    let work = w.path("ws/agents/a/T-1");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg(format!("--git-dir={}", git_dir.display()))
            .arg(format!("--work-tree={}", work.display()))
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    std::fs::create_dir_all(git_dir.parent().unwrap()).unwrap();
    let init =
        std::process::Command::new("git").args(["init", "--quiet", "--bare", "--template="]).arg(&git_dir).status();
    assert!(init.unwrap().success());
    git(&["config", "core.bare", "false"]);
    git(&["add", "notes.txt"]);
    git(&["commit", "--quiet", "-m", "first"]);
    std::fs::write(work.join(".git"), "gitdir: /run/andaime-git/T-1.git\n").unwrap();

    let out = w.sh("a", "cd /work/T-1 && git log --format=%s && echo more >> notes.txt && git status --short").await;
    assert_eq!(out, "first\n M notes.txt");
    let out =
        w.shell("a", "cd /work/T-1 && git commit -qam second 2>&1; touch \"$(git rev-parse --git-dir)/x\" 2>&1").await;
    assert!(out.content.matches("Read-only file system").count() >= 2, "{}", out.content);
    assert_eq!(w.sh("a", "cd /work/T-1 && git log --format=%s").await, "first");
    // The worker's data directory is not where the git directories are seen from.
    let out = w.sh("a", &format!("ls -d '{}' 2>&1 || true", w.path("data").display())).await;
    assert!(out.contains("No such file"), "{out}");
}

/// A sandbox with room for a browser: the size agents get by default, without a network.
/// A product is built in its checkout with a network, and then somebody tries things out there without one:
/// what was built is there and runs, what the build left running is gone, and no address answers, not even the
/// machine's own. Nor is there the way from a virtual machine to its host, which is no network to the kernel.
#[tokio::test]
async fn a_checkout_that_is_sealed_after_its_build_keeps_its_files_and_loses_the_network() {
    if !enabled("a_checkout_that_is_sealed_after_its_build_keeps_its_files_and_loses_the_network") {
        return;
    }
    let w = World::new();
    let dir = "preflight/demo/red-team/0123456789ab-01abc";
    std::fs::create_dir_all(w.dir.path().join("ws").join(dir)).unwrap();
    let address = web_server("hello").await;
    let sealed = Sandbox {
        name: andaime_proto::gate_sandbox_name(dir).unwrap(),
        dir: dir.to_owned(),
        network: Network::Sealed,
        ..sandbox("a")
    };
    let open = Sandbox { network: Network::Default, ..sealed.clone() };
    let stays = "setsid sh -c 'while :; do echo x >>/work/leak; sleep 0.1; done' >/dev/null 2>&1 </dev/null &";
    let build = format!("{stays} echo built > product.txt; echo left > /tmp/cache; sleep 1; ls /sys/class/net");
    let (out, _) = w.sh_in(open, &build).await;
    assert!(out.contains("eth0"), "the build has a network: {out}");
    let try_it = format!(
        "cat product.txt; ls /tmp/cache 2>&1; ls /sys/class/net; ls /var/run/docker.sock 2>&1; \
         for to in http://{address} http://172.17.0.1:{port} http://example.com http://169.254.169.254; do \
         curl -sS --max-time 5 $to && echo reached $to; done; \
         python3 -m http.server 8099 >/dev/null 2>&1 & sleep 1; curl -sS -o /dev/null http://127.0.0.1:8099 && echo itself",
        port = address.port()
    );
    let (out, _) = w.sh_in(sealed.clone(), &format!("{try_it}; kill %1; true")).await;
    assert!(out.contains("built") && out.contains("itself"), "{out}");
    assert!(!out.contains("reached") && !out.contains("eth0"), "{out}");
    assert!(
        out.contains("cannot access '/tmp/cache'") && out.contains("cannot access '/var/run/docker.sock'"),
        "{out}"
    );
    let leaked = || std::fs::metadata(w.dir.path().join("ws").join(dir).join("leak")).unwrap().len();
    let before = leaked();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(before > 0 && leaked() == before, "what the build left still runs: {before}, then {}", leaked());
    // AF_VSOCK, by its number: a build of Python may not know the name. Only the last line counts: above it Python
    // shows the line that failed, with all its words.
    let vsock =
        "python3 -c 'import socket; socket.socket(40, socket.SOCK_STREAM); print(\"vsock is open\")' 2>&1 | tail -n 1";
    let (out, _) = w.sh_in(sealed, vsock).await;
    assert!(out.contains("Error") && !out.contains("vsock is open"), "{out}");
}
