//! A worker's executor over a real Docker, with a folder for each agent.

use andaime_core::ToolOutput;
use andaime_proto::{EgressProfile, Network, Sandbox};
use andaime_tools::OutputSink;
use andaime_worker::executor::{Call, Executor, Start};
use andaime_worker::sandbox::{DEFAULT_IMAGE, SandboxSettings};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub(super) const SECRET: &str = "worker-private-key-material";

fn image() -> String {
    std::env::var("ANDAIME_SANDBOX_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_owned())
}

/// Whether the Docker tests run; says why not when they do not.
pub(super) fn enabled(test: &str) -> bool {
    if std::env::var("ANDAIME_DOCKER_TESTS").as_deref() == Ok("1") {
        return true;
    }
    eprintln!(
        "skipped {test}: set ANDAIME_DOCKER_TESTS=1 to run the Docker sandbox tests (they need Docker and the image {})",
        image()
    );
    false
}

pub(super) fn sandbox(agent: &str) -> Sandbox {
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

/// `agent`'s sandbox on the `proxy` network with a profile allowing `allow`.
pub(super) fn proxied(agent: &str, profile: &str, allow: &[&str]) -> Sandbox {
    let egress = EgressProfile { name: profile.to_owned(), allow: allow.iter().map(|&r| r.to_owned()).collect() };
    Sandbox { network: Network::Proxy, egress: Some(egress), ..sandbox(agent) }
}

/// A worker with its data directory (holding a key), a workspace with agents `a` and `b`, and
/// its own name, so its containers are its own.
pub(super) struct World {
    pub(super) dir: tempfile::TempDir,
    pub(super) ex: Executor,
    pub(super) worker: String,
    next: AtomicUsize,
}

static WORLDS: AtomicUsize = AtomicUsize::new(0);

impl World {
    pub(super) fn new() -> Self {
        Self::with(|_| {})
    }

    /// A world whose sandbox settings `change` adjusts.
    pub(super) fn with(change: impl FnOnce(&mut SandboxSettings)) -> Self {
        Self::built(change, |ex| ex)
    }

    /// As [`World::with`], with an executor that `more` completes.
    pub(super) fn built(change: impl FnOnce(&mut SandboxSettings), more: impl FnOnce(Executor) -> Executor) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = format!("t{}-{}", std::process::id(), WORLDS.fetch_add(1, Ordering::Relaxed));
        let mut settings = SandboxSettings { image: image(), ..SandboxSettings::new(&worker) };
        change(&mut settings);
        let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_sandboxes(settings);
        let ex = more(ex);
        std::fs::write(dir.path().join("data/worker.key"), SECRET).unwrap();
        for agent in ["a", "b"] {
            let task = dir.path().join(format!("ws/agents/{agent}/T-1"));
            std::fs::create_dir_all(&task).unwrap();
            std::fs::write(task.join("notes.txt"), format!("notes of {agent}\n")).unwrap();
        }
        Self { dir, ex, worker, next: AtomicUsize::new(0) }
    }

    pub(super) fn path(&self, rel: &str) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap().join(rel)
    }

    pub(super) fn call(&self, sandbox: Sandbox, tool: &str, input: Value) -> Call {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        Call {
            exec_id: format!("{}.{n}", sandbox.name),
            tool: tool.to_owned(),
            input,
            cwd: None,
            timeout: Duration::from_secs(120),
            sandbox: Some(sandbox),
            web_proxy: None,
            services: None,
        }
    }

    pub(super) async fn run(&self, call: Call, output: Option<OutputSink>) -> ToolOutput {
        let Ok(Start::New(cancel)) = self.ex.begin(&call.exec_id) else { panic!("{} is not new", call.exec_id) };
        self.ex.run(call, cancel, output).await.0
    }

    pub(super) async fn tool(&self, agent: &str, tool: &str, input: Value) -> ToolOutput {
        self.run(self.call(sandbox(agent), tool, input), None).await
    }

    /// A shell call in `sandbox`, which must have exited 0: its output and its result.
    pub(super) async fn sh_in(&self, sandbox: Sandbox, command: &str) -> (String, ToolOutput) {
        let out = self.run(self.call(sandbox, "shell", json!({"command": command})), None).await;
        assert!(!out.is_error && out.content.ends_with("[exit code: 0]"), "{command}: {}", out.content);
        (out.content.trim_end_matches("[exit code: 0]").trim_end().to_owned(), out)
    }

    pub(super) async fn shell(&self, agent: &str, command: &str) -> ToolOutput {
        self.tool(agent, "shell", json!({"command": command})).await
    }

    /// The command's output, which must have exited 0.
    pub(super) async fn sh(&self, agent: &str, command: &str) -> String {
        let out = self.shell(agent, command).await;
        assert!(!out.is_error && out.content.ends_with("[exit code: 0]"), "{command}: {}", out.content);
        out.content.trim_end_matches("[exit code: 0]").trim_end().to_owned()
    }

    pub(super) fn container(&self, agent: &str) -> String {
        self.ex.sandboxes().container_name(agent)
    }

    /// This world's containers, from Docker.
    pub(super) fn containers(&self) -> Vec<String> {
        let filter = format!("label=andaime.worker={}", self.worker);
        let out = docker(&["ps", "--all", "--filter", &filter, "--format", "{{.Names}}"]);
        out.lines().map(str::to_owned).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let names = self.containers();
        if !names.is_empty() {
            let mut args = vec!["rm", "--force"];
            args.extend(names.iter().map(String::as_str));
            docker(&args);
        }
    }
}

pub(super) fn docker(args: &[&str]) -> String {
    let out = std::process::Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Processes in the container whose command line starts with `prefix`, other than the check.
pub(super) async fn processes(w: &World, agent: &str, prefix: &str) -> usize {
    let script = format!(
        "for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null; echo; done | grep -c '^{prefix}' || true"
    );
    w.sh(agent, &script).await.trim().parse().unwrap()
}
