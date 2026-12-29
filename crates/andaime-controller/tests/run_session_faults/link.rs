//! A pretend worker link that answers a repeated exec id with its first result, and work that is pushed beside it.

use andaime_controller::run::RunCtx;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_core::ToolOutput;
use andaime_proto::SandboxCaps;
use andaime_store::NewExec;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

// ---- a fake worker link -------------------------------------------------------------------------

/// A worker link that, like the real store and worker journal, answers a repeated exec id with
/// the first result instead of running it again.
#[derive(Default)]
pub(super) struct FakeLink {
    online: Vec<String>,
    pub(super) execs: Mutex<Vec<NewExec>>,
    /// Results by exec id: a repeat gets the stored result (the real `create_exec` and the
    /// worker's journal do the same).
    done: Mutex<HashMap<String, ToolOutput>>,
    /// The first exec of this tool waits for its cancellation.
    pub(super) hold_tool: Mutex<Option<String>>,
    /// Execs with these ids wait until their token fires (or they are cancelled).
    pub(super) hold_ids: Mutex<HashMap<String, CancellationToken>>,
    /// How many checkouts fail (a transient git failure on the worker).
    pub(super) fail_checkouts: Mutex<u32>,
    /// Checkouts find a branch the worker kept from before.
    pub(super) kept_branch: AtomicBool,
    /// ... with changes in it that no commit has.
    pub(super) left_open: AtomicBool,
    /// How often the dispatcher asked what the workers can run, which it does once a pass.
    pub(super) looks: AtomicUsize,
    pub(super) arrived: Notify,
    pub(super) arrivals: Mutex<Vec<String>>,
}

impl FakeLink {
    pub(super) fn new(online: &[&str]) -> Arc<Self> {
        Arc::new(Self { online: online.iter().map(|s| (*s).to_owned()).collect(), ..Self::default() })
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap()).collect()
    }
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        self.online.clone()
    }

    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.looks.fetch_add(1, Ordering::SeqCst);
        self.online.iter().map(|w| (w.clone(), SandboxCaps::default())).collect()
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec.clone());
        let id = exec.id.clone().unwrap();
        if let Some(out) = self.done.lock().unwrap().get(&id).cloned() {
            return Ok(out);
        }
        let held_tool = {
            let mut hold = self.hold_tool.lock().unwrap();
            if hold.as_deref() == Some(exec.tool.as_str()) { hold.take() } else { None }
        };
        if held_tool.is_some() {
            self.arrivals.lock().unwrap().push(id.clone());
            self.arrived.notify_one();
            cancel.cancelled().await;
            return Err(LinkError::Cancelled);
        }
        let held_id = self.hold_ids.lock().unwrap().get(&id).cloned();
        if let Some(release) = held_id {
            self.arrivals.lock().unwrap().push(id.clone());
            self.arrived.notify_one();
            tokio::select! {
                () = release.cancelled() => {}
                () = cancel.cancelled() => return Err(LinkError::Cancelled),
            }
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => {
                let mut fail = self.fail_checkouts.lock().unwrap();
                if *fail > 0 {
                    *fail -= 1;
                    ToolOutput::error("fatal: unable to access the controller's repository (connection reset)")
                } else {
                    let from = if self.kept_branch.load(Ordering::SeqCst) { "local" } else { "base" };
                    let clean = !self.left_open.load(Ordering::SeqCst);
                    let dir = &exec.input["dir"];
                    ToolOutput::ok(json!({"dir": dir, "head": "c0ffee", "from": from, "clean": clean}).to_string())
                }
            }
            ("repo", "commit") => {
                ToolOutput::ok(json!({"commit": "abc1234567890", "committed": true, "files": []}).to_string())
            }
            ("repo", "sync") => ToolOutput::ok(json!({"conflicts": []}).to_string()),
            ("shell", _) => ToolOutput::ok(format!("/work/{}\n[exit code 0]", exec.cwd.clone().unwrap_or_default())),
            (tool, _) => ToolOutput::ok(format!("{tool} done")),
        };
        self.done.lock().unwrap().insert(id, out.clone());
        Ok(out)
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

// ---- the tests ----------------------------------------------------------------------------------

/// Puts a commit on `branch`, on top of a new `main`, in the controller's repository, as an agent
/// on another worker does.
pub(super) async fn push_branch(ctx: &RunCtx, dir: &std::path::Path, branch: &str) {
    let bare = ctx.repos.init("linkshort").await.unwrap();
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    let push = format!("HEAD:refs/heads/{branch}");
    let git = |at: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git").current_dir(at).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let commit = |message: &str| {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        git(&work, &[&who[..], &["commit", "--quiet", "--allow-empty", "-m", message]].concat());
    };
    git(&work, &["init", "--quiet"]);
    commit("start");
    // Nobody pushes main: the repository takes it over itself.
    git(&bare, &["fetch", "--quiet", work.to_str().unwrap(), "HEAD:refs/heads/main"]);
    git(&work, &["add", "--all"]);
    commit("a");
    git(&work, &["push", "--quiet", bare.to_str().unwrap(), &push]);
}

pub(super) fn synced(link: &FakeLink, branch: &str) -> Vec<String> {
    let execs = link.execs.lock().unwrap();
    let of_branch = |e: &&NewExec| e.input["action"] == "sync" && e.input["base"] == branch;
    execs.iter().filter(of_branch).map(|e| e.id.clone().unwrap()).collect()
}
