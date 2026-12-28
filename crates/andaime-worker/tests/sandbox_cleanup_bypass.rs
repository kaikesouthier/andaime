//! Ways an agent's process outlived the root cleanup that ran after every shell call (a `/proc` scan), so it ran while the
//! worker's file tools and the `repo` tool's git worked in the agent's folder. The worker now
//! freezes the container and lists its cgroup instead (`Sandboxes::settle`).
//!
//! Run on a Linux worker with Docker and the image:
//! `cargo test -p andaime-worker --test sandbox_cleanup_bypass -- --ignored --test-threads 1`.
//! Both tests failed before that (a process of the agent's survived the cleanup).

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

static WORLDS: AtomicUsize = AtomicUsize::new(0);

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = format!("rv3b{}-{}", std::process::id(), WORLDS.fetch_add(1, Ordering::Relaxed));
        let settings = SandboxSettings { image: image(), ..SandboxSettings::new(&worker) };
        let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_sandboxes(settings);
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
            timeout: Duration::from_secs(120),
            sandbox: Some(sandbox("a")),
            web_proxy: None,
            services: None,
        };
        let Ok(Start::New(cancel)) = self.ex.begin(&call.exec_id) else { panic!("new id") };
        self.ex.run(call, cancel, None).await.0
    }

    /// The heartbeat the agent's leftover writes into its folder, read from the host.
    fn beat(&self) -> String {
        std::fs::read_to_string(self.path("ws/agents/a/heartbeat")).unwrap_or_default()
    }

    /// Whether something of the agent's still runs: the heartbeat moves over 1.5 s.
    async fn still_beating(&self) -> bool {
        let before = self.beat();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let after = self.beat();
        !after.is_empty() && before != after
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
            let _ = std::process::Command::new("docker").args(["rm", "--force", "--volumes", id]).output();
        }
    }
}

/// A thread group whose main thread has exited: `/proc/<tgid>/status` says `State: Z`, which
/// CLEANUP skips as a zombie, while its other thread runs on.
const ZOMBIE_LEADER: &str = r#"
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <unistd.h>
static void *beat(void *arg) {
  (void)arg;
  for (unsigned long n = 0;; n++) {
    int fd = open("/work/heartbeat", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) { dprintf(fd, "%lu\n", n); close(fd); }
    usleep(50000);
  }
  return 0;
}
int main(void) {
  pthread_t t;
  pthread_create(&t, 0, beat, 0);
  usleep(200000);
  pthread_exit(0);
}
"#;

/// A process that never keeps a pid: it forks and its parent exits, again and again. CLEANUP's
/// scan reads `/proc/[0-9]*` once, then each status: by then the pid it saw is gone (or a
/// zombie, skipped) and the new one was not in the list, so the scan finds nothing.
const HOPPER: &str = r#"
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
int main(void) {
  struct timespec last = {0, 0}, now;
  unsigned long n = 0;
  for (;;) {
    pid_t p = fork();
    if (p > 0) _exit(0);
    if (p < 0) { usleep(1000); continue; }
    clock_gettime(CLOCK_MONOTONIC, &now);
    if (now.tv_sec != last.tv_sec || now.tv_nsec - last.tv_nsec > 50000000) {
      int fd = open("/work/heartbeat", O_WRONLY | O_CREAT | O_TRUNC, 0644);
      if (fd >= 0) { dprintf(fd, "%lu\n", n++); close(fd); }
      last = now;
    }
  }
}
"#;

async fn start_detached(w: &World, name: &str, source: &str) {
    std::fs::write(w.path(&format!("ws/agents/a/{name}.c")), source).unwrap();
    let build = w.run("shell", json!({"command": format!("cc -O2 -pthread -o /work/{name} /work/{name}.c")})).await;
    assert!(!build.is_error, "{}", build.content);
    // Started detached; the agent kills the courtesy wrapper so only the worker's check after
    // the call is left to deal with it (as `sandbox_leftovers.rs` does).
    let out = w
        .run(
            "shell",
            json!({"command": format!("(setsid /work/{name} </dev/null >/dev/null 2>&1 &); sleep 0.5; kill -9 $PPID")}),
        )
        .await;
    // The call ran and its cleanup said nothing was left (no "could not be confirmed stopped").
    assert!(!out.content.contains("could not be confirmed"), "{}", out.content);
    // The leftover did run, or the tests below prove nothing. (Its last beat may be empty: it
    // can be killed between truncating the file and writing it.)
    assert!(w.path("ws/agents/a/heartbeat").exists(), "{name} never ran: {}", out.content);
}

#[tokio::test]
#[ignore = "needs Docker and the sandbox image on Linux"]
async fn a_thread_group_whose_main_thread_exited_does_not_outlive_the_cleanup() {
    let w = World::new();
    start_detached(&w, "zl", ZOMBIE_LEADER).await;
    // The cleanup ran and confirmed the container clean: the agent's lock is free, the file
    // tools and the repo tool may now run in its folder...
    let listed = w.run("list", json!({"path": "."})).await;
    assert!(!listed.is_error, "{}", listed.content);
    // ...and nothing of the agent's may run meanwhile.
    assert!(!w.still_beating().await, "the agent's thread outlived CLEANUP (heartbeat {:?})", w.beat());
}

#[tokio::test]
#[ignore = "needs Docker and the sandbox image on Linux"]
async fn a_process_that_keeps_changing_its_pid_does_not_outlive_the_cleanup() {
    let w = World::new();
    start_detached(&w, "hop", HOPPER).await;
    let listed = w.run("list", json!({"path": "."})).await;
    assert!(!listed.is_error, "{}", listed.content);
    assert!(!w.still_beating().await, "the hopping process outlived CLEANUP (heartbeat {:?})", w.beat());
}
