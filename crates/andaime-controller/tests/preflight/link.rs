//! A pretend worker over the controller's own repository: it answers a preflight's calls as it is told.

use crate::world::plain;
use andaime_controller::run::host::{LinkError, MayHaveRun, WorkerLink};
use andaime_core::ToolOutput;
use andaime_proto::Capabilities;
use andaime_store::NewExec;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) const PROBE: &str = "toolchain-probe";

pub(super) fn git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[derive(Clone)]
pub(super) struct Bare {
    pub(super) path: PathBuf,
    pub(super) home: PathBuf,
}

impl Bare {
    pub(super) fn git(&self, args: &[&str]) -> String {
        git(&self.path, &self.home, args)
    }

    pub(super) fn rev(&self, r: &str) -> String {
        self.git(&["rev-parse", r])
    }

    pub(super) fn git_with_input(&self, args: &[&str], input: &str) -> String {
        use std::io::Write as _;
        let mut child = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A new commit on top of `parent` with `file` set to `text`, put on `branch`.
    pub(super) fn commit_file(&self, branch: &str, parent: &str, file: &str, text: &str) -> String {
        let blob = self.git_with_input(&["hash-object", "-w", "--stdin"], text);
        let listing = self.git(&["ls-tree", parent]);
        let mut entries: Vec<String> =
            listing.lines().filter(|l| !l.ends_with(&format!("\t{file}"))).map(str::to_owned).collect();
        entries.push(format!("100644 blob {blob}\t{file}"));
        let tree = self.git_with_input(&["mktree"], &format!("{}\n", entries.join("\n")));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", &format!("{branch}: {file}")]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }
}

/// A worker link that records every exec and answers repo/shell calls from scripted outputs.
pub(super) struct FakeLink {
    bare: Bare,
    pub(super) caps: Mutex<Option<Capabilities>>,
    /// What the agent's commit is, and the files it changes.
    pub(super) commit: Mutex<(String, Vec<String>)>,
    pub(super) execs: Mutex<Vec<NewExec>>,
    probe: Mutex<ToolOutput>,
    commands: Mutex<HashMap<String, ToolOutput>>,
    /// What commands print in a checkout of main, new or old; anything else passes there.
    on_main: Mutex<HashMap<String, ToolOutput>>,
    /// The commit each checkout holds.
    checkouts: Mutex<HashMap<String, String>>,
    pub(super) checkout_clean: AtomicBool,
    pub(super) sleep_on: Mutex<Option<(String, u64)>>,
    pub(super) error_on_command: Mutex<Option<String>>,
    /// The files in conflict after main is merged into the agent's branch.
    pub(super) conflicts: Mutex<Vec<String>>,
    cancelled: Mutex<Vec<String>>,
}

fn caps() -> Capabilities {
    Capabilities {
        os: "linux".into(),
        arch: "x86_64".into(),
        hostname: "worker-01".into(),
        cpus: 4,
        memory_mb: 4096,
        tools: vec!["shell".into(), "repo".into()],
        boot_id: "boot-a".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        ..Capabilities::default()
    }
}

impl FakeLink {
    pub(super) fn new(bare: Bare, commit_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            bare,
            caps: Mutex::new(Some(caps())),
            commit: Mutex::new((commit_sha.to_owned(), vec!["app.py".to_owned()])),
            execs: Mutex::default(),
            probe: Mutex::new(shell_ok("toolchain A", 0)),
            commands: Mutex::default(),
            on_main: Mutex::default(),
            checkouts: Mutex::default(),
            checkout_clean: AtomicBool::new(true),
            sleep_on: Mutex::default(),
            error_on_command: Mutex::default(),
            conflicts: Mutex::default(),
            cancelled: Mutex::default(),
        })
    }

    pub(super) fn set_command(&self, command: &str, out: ToolOutput) {
        self.commands.lock().unwrap().insert(command.to_owned(), out);
    }

    pub(super) fn set_on_main(&self, command: &str, out: ToolOutput) {
        self.on_main.lock().unwrap().insert(command.to_owned(), out);
    }

    /// The commands that ran in a checkout of `commit`.
    pub(super) fn commands_at(&self, commit: &str) -> Vec<String> {
        let checkouts = self.checkouts.lock().unwrap();
        let at = |e: &&NewExec| e.cwd.as_ref().and_then(|d| checkouts.get(d)).is_some_and(|c| c == commit);
        let execs = self.execs.lock().unwrap();
        let shells = execs.iter().filter(|e| e.tool == "shell").filter(at);
        shells.filter_map(|e| e.input.get("command").and_then(Value::as_str).map(plain)).collect()
    }

    pub(super) fn set_probe(&self, out: ToolOutput) {
        *self.probe.lock().unwrap() = out;
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect()
    }

    pub(super) fn commands_run(&self) -> Vec<String> {
        self.execs
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.tool == "shell")
            .filter_map(|e| e.input.get("command").and_then(Value::as_str).map(plain))
            .collect()
    }

    pub(super) fn last_dir(&self, action: &str) -> Option<String> {
        self.execs
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| e.tool == "repo" && e.input.get("action").and_then(Value::as_str) == Some(action))
            .and_then(|e| e.input.get("dir").and_then(Value::as_str).map(str::to_owned))
    }
}

pub(super) fn shell_ok(content: &str, exit_code: i64) -> ToolOutput {
    ToolOutput::ok(content).with_metadata(json!({"exit_code": exit_code}))
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        vec!["w-01".into()]
    }

    fn worker_caps(&self, worker: &str) -> Option<Capabilities> {
        if worker == "w-01" { self.caps.lock().unwrap().clone() } else { None }
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        if let Some(sandbox) = &sandbox {
            assert!(
                exec.tool == "repo" && sandbox.dir.starts_with("agents/"),
                "only an agent's own call carries its sandbox, never a preflight call: {exec:?} in {sandbox:?}"
            );
        }
        assert!(andaime_store::valid_exec_id(exec.id.as_deref().unwrap_or_default()), "{:?}", exec.id);
        self.execs.lock().unwrap().push(exec.clone());
        if cancel.is_cancelled() {
            return Err(LinkError::Cancelled);
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (exec.tool.as_str(), action) {
            ("repo", "commit") => {
                let (commit, files) = self.commit.lock().unwrap().clone();
                ToolOutput::ok(json!({"commit": commit, "committed": true, "files": files}).to_string())
            }
            ("repo", "checkout_commit") => {
                let commit = exec.input["commit"].as_str().unwrap_or_default();
                let dir = exec.input["dir"].as_str().unwrap_or_default();
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                self.checkouts.lock().unwrap().insert(dir.to_owned(), commit.to_owned());
                ToolOutput::ok(
                    json!({"dir": dir, "head": commit, "tree": tree, "clean": self.checkout_clean.load(Ordering::SeqCst)})
                        .to_string(),
                )
            }
            ("repo", "verify_checkout") => {
                let dir = exec.input["dir"].as_str().unwrap_or_default();
                let commit = exec.input["commit"].as_str().unwrap_or_default();
                let tree = exec.input["tree"].as_str().unwrap_or_default();
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "sync") => {
                let conflicts = self.conflicts.lock().unwrap().clone();
                ToolOutput::ok(json!({"merged": conflicts.is_empty(), "conflicts": conflicts}).to_string())
            }
            ("repo", "diff") => {
                let patch = "diff --git a/docs/a.md b/docs/a.md\nnew file mode 100644\n--- /dev/null\n+++ b/docs/a.md\n\
                             @@ -0,0 +1 @@\n+# Found\n";
                ToolOutput::ok(json!({"patch": patch, "truncated": false}).to_string())
            }
            ("repo", "clean_gate") => ToolOutput::ok(json!({"cleaned": true, "existed": true}).to_string()),
            ("shell", _) => {
                let command = plain(exec.input["command"].as_str().unwrap_or_default());
                if command == PROBE {
                    self.probe.lock().unwrap().clone()
                } else {
                    if self.error_on_command.lock().unwrap().as_deref() == Some(command.as_str()) {
                        return Err(LinkError::NoResult { secs: 1, ran: MayHaveRun::No });
                    }
                    let sleep = self.sleep_on.lock().unwrap().clone();
                    if let Some((c, ms)) = sleep
                        && c == command
                    {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    let held = exec.cwd.as_ref().and_then(|d| self.checkouts.lock().unwrap().get(d).cloned());
                    let on_main = held.is_some_and(|commit| commit != self.commit.lock().unwrap().0);
                    let scripted = if on_main { &self.on_main } else { &self.commands };
                    scripted.lock().unwrap().get(&command).cloned().unwrap_or_else(|| shell_ok("ok", 0))
                }
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        };
        Ok(out)
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.cancelled.lock().unwrap().push(exec_id.to_owned());
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}
