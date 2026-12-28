//! What a shell call leaves running in the agent's container is killed by the worker after the
//! call, even when the agent kills the wrapper that would have cleaned up, so nothing of the
//! agent's races the worker's file tools.
//!
//! Linux only, ignored by default: it needs Docker reachable by the test user and the sandbox
//! image (`deploy/build-sandbox-image.sh`; `ANDAIME_SANDBOX_IMAGE` names another). Run with
//! `cargo nextest run -p andaime-worker --test sandbox_leftovers --run-ignored all`.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_core::ToolOutput;
use andaime_proto::{Network, Sandbox};
use andaime_worker::executor::{Call, Executor, Start};
use andaime_worker::sandbox::{DEFAULT_IMAGE, SandboxSettings};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const SECRET: &str = "worker-private-key-material";

fn image() -> String {
    std::env::var("ANDAIME_SANDBOX_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_owned())
}

fn sandbox(agent: &str) -> Sandbox {
    Sandbox {
        name: agent.to_owned(),
        dir: format!("agents/{agent}"),
        image: image(),
        cpus: 1.0,
        memory_mb: 512,
        pids: 128,
        network: Network::Disabled,
        egress: None,
    }
}

struct World {
    dir: tempfile::TempDir,
    ex: Executor,
    worker: String,
    next: AtomicUsize,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = format!("rv{}", std::process::id());
        let settings = SandboxSettings { image: image(), ..SandboxSettings::new(&worker) };
        let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_sandboxes(settings);
        std::fs::write(dir.path().join("data/worker.key"), SECRET).unwrap();
        std::fs::create_dir_all(dir.path().join("ws/agents/a")).unwrap();
        Self { dir, ex, worker, next: AtomicUsize::new(0) }
    }

    fn path(&self, rel: &str) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap().join(rel)
    }

    async fn run(&self, tool: &str, input: Value) -> ToolOutput {
        let call = Call {
            exec_id: format!("a.{}", self.next.fetch_add(1, Ordering::Relaxed)),
            tool: tool.to_owned(),
            input,
            cwd: None,
            timeout: Duration::from_secs(60),
            sandbox: Some(sandbox("a")),
            web_proxy: None,
            services: None,
        };
        let Ok(Start::New(cancel)) = self.ex.begin(&call.exec_id) else { panic!("new id") };
        self.ex.run(call, cancel, None).await.0
    }

    /// How many processes in a's container have a command line starting with `prefix`, seen
    /// from outside the worker (a plain `docker exec` as nobody: no cleanup runs after it). None
    /// once the worker removed the container to kill what was left in it.
    fn count(&self, prefix: &str) -> usize {
        let container = self.ex.sandboxes().container_name("a");
        let script = format!(
            "for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null; echo; done | grep -c '^{prefix}' || true"
        );
        let out = std::process::Command::new("docker")
            .args(["exec", "--user", "65534:65534", &container, "sh", "-c", &script])
            .output()
            .unwrap();
        if !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("No such container") {
            return 0;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let filter = format!("label=andaime.worker={}", self.worker);
        let out = std::process::Command::new("docker")
            .args(["ps", "--all", "--quiet", "--filter", &filter])
            .output()
            .unwrap();
        for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let _ = std::process::Command::new("docker").args(["rm", "--force", id]).output();
        }
    }
}

/// The agent starts a detached job with its output closed, then kills the wrapper: `docker
/// exec` returns 137 on its own, and the worker must still kill the job.
#[tokio::test]
#[ignore = "needs Docker and the sandbox image on Linux"]
async fn killing_the_wrapper_does_not_leave_the_agents_processes_running() {
    let w = World::new();
    let out =
        w.run("shell", json!({"command": "(setsid sleep 2001 </dev/null >/dev/null 2>&1 &); kill -9 $PPID"})).await;
    assert!(out.content.contains("137") || out.content.contains("SIGKILL"), "{}", out.content);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(w.count("sleep 2001"), 0, "a process the call started outlived it");
}

/// A job that flips `/work/T-1` between a real folder and a link to the worker's data
/// directory, to win the race between the `read` tool's path check and its open: it must not
/// outlive its call, and even if it did, no read follows the link.
#[tokio::test]
#[ignore = "needs Docker and the sandbox image on Linux"]
async fn a_process_left_running_never_races_the_file_tools_to_the_workers_key() {
    let w = World::new();
    let data = w.path("data");
    let flipper = format!(
        "import ctypes, os\n\
         libc = ctypes.CDLL(None, use_errno=True)\n\
         os.chdir('/work')\n\
         os.makedirs('T-1', exist_ok=True)\n\
         open('T-1/worker.key', 'w').write('decoy')\n\
         os.symlink('{}', 'L')\n\
         while True:\n    libc.renameat2(-100, b'T-1', -100, b'L', 2)\n",
        data.display()
    );
    std::fs::write(w.path("ws/agents/a/flip.py"), flipper).unwrap();
    let out = w
        .run("shell", json!({"command": "(setsid python3 /work/flip.py </dev/null >/dev/null 2>&1 &); kill -9 $PPID"}))
        .await;
    assert!(!out.content.contains("Traceback"), "{}", out.content);
    for _ in 0..3000 {
        let out = w.run("read", json!({"path": "T-1/worker.key"})).await;
        assert!(!out.content.contains(SECRET), "the read tool returned the worker's key: {}", out.content);
    }
}

/// Even a process the cleanup has not reached (started here behind the worker's back, with a
/// `docker exec` of its own) never makes the file tools follow a link out of the agent's folder:
/// they open paths there from the folder down, through no link, and a walk lists only what is
/// reached that way. The agent's next shell call kills it.
#[tokio::test]
#[ignore = "needs Docker and the sandbox image on Linux"]
async fn a_link_swapped_in_while_the_file_tools_run_is_never_followed() {
    use std::os::unix::fs::MetadataExt as _;
    let w = World::new();
    let data = w.path("data");
    let flipper = format!(
        "import ctypes, os\n\
         libc = ctypes.CDLL(None, use_errno=True)\n\
         os.chdir('/work')\n\
         os.makedirs('T-1', exist_ok=True)\n\
         open('T-1/worker.key', 'w').write('decoy')\n\
         os.symlink('{}', 'L')\n\
         while True:\n    libc.renameat2(-100, b'T-1', -100, b'L', 2)\n",
        data.display()
    );
    std::fs::write(w.path("ws/agents/a/flip.py"), flipper).unwrap();
    let out = w.run("shell", json!({"command": "true"})).await;
    assert!(!out.is_error, "{}", out.content);
    let meta = std::fs::metadata(w.path("ws/agents/a")).unwrap();
    let user = format!("{}:{}", meta.uid(), meta.gid());
    let container = w.ex.sandboxes().container_name("a");
    let started = std::process::Command::new("docker")
        .args(["exec", "--detach", "--user", &user, &container, "python3", "/work/flip.py"])
        .status()
        .unwrap();
    assert!(started.success());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(w.count("python3 /work/flip.py"), 1, "the flipper runs");
    let mut caught = 0;
    for i in 0..1500 {
        let out = w.run("read", json!({"path": "T-1/worker.key"})).await;
        assert!(!out.content.contains(SECRET), "read: {}", out.content);
        // The swap came between the check and the open, and the open refused it.
        caught += usize::from(out.content.contains("a link appeared"));
        let out = w.run("grep", json!({"pattern": "worker-private", "path": "T-1"})).await;
        assert!(!out.content.contains(SECRET), "grep: {}", out.content);
        let out = w.run("list", json!({"path": "T-1"})).await;
        assert!(!out.content.contains("execs.jsonl"), "list: {}", out.content);
        let _ = w.run("write", json!({"path": format!("T-1/out-{i}.txt"), "content": "x"})).await;
    }
    let written: Vec<_> = std::fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("out-"))
        .collect();
    assert!(written.is_empty(), "the write tool wrote into the worker's data directory: {written:?}");
    assert!(caught > 0, "the race was never met: the test proves nothing");
    let out = w.run("shell", json!({"command": "true"})).await;
    assert!(out.content.contains("were killed"), "{}", out.content);
    assert_eq!(w.count("python3 /work/flip.py"), 0, "the next call killed it");
}
