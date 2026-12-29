//! A pretend worker that says what it can do and which boot it is.

use crate::bare::Bare;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

// ---- fake worker ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PwdMode {
    Echo,
    Error,
    Empty,
    Relative,
    Wrong,
}

/// A worker that answers from a journal by exec id, like a real one, and reports capabilities
/// when the test sets them (default: no `worker_info`, the legacy path).
pub(super) struct Fake {
    bare: Bare,
    workers: Mutex<Vec<String>>,
    pub(super) journal: Mutex<HashMap<String, ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    pub(super) worker: Mutex<Option<GateWorker>>,
    /// `verify_checkout` answers main's tree instead of the requested one.
    pub(super) wrong_verify_tree: AtomicBool,
    /// `checkout_commit` answers main's tree instead of the commit's tree.
    pub(super) wrong_checkout_tree: AtomicBool,
    pub(super) pwd: Mutex<PwdMode>,
    /// Cancels the token once this shell command runs.
    pub(super) stop_on_command: Mutex<Option<(String, CancellationToken)>>,
    failing: Mutex<Vec<String>>,
    /// Files written by shell commands, by (cwd, path): the project done-test writes a marker
    /// in its checkout that the audit's checkout never sees.
    files: Mutex<HashMap<(String, String), String>>,
}

impl Fake {
    pub(super) fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(vec!["controller-box".into(), "w-01".into()]),
            journal: Mutex::default(),
            ran: Mutex::default(),
            worker: Mutex::default(),
            wrong_verify_tree: AtomicBool::new(false),
            wrong_checkout_tree: AtomicBool::new(false),
            pwd: Mutex::new(PwdMode::Echo),
            stop_on_command: Mutex::default(),
            failing: Mutex::default(),
            files: Mutex::default(),
        })
    }

    fn shell(&self, call: &ExecCall) -> ToolOutput {
        let command = call.input["command"].as_str().unwrap_or_default();
        if command == "pwd" {
            let cwd = call.cwd.as_deref().unwrap_or_default();
            return match *self.pwd.lock().unwrap() {
                PwdMode::Echo => ToolOutput::ok(format!("/work/{cwd}\n")),
                PwdMode::Error => ToolOutput::error("Error: pwd failed"),
                PwdMode::Empty => ToolOutput::ok(""),
                PwdMode::Relative => ToolOutput::ok(format!("{cwd}\n")),
                PwdMode::Wrong => ToolOutput::ok("/\n"),
            };
        }
        let mut stop = self.stop_on_command.lock().unwrap();
        if stop.as_ref().is_some_and(|(c, _)| c == command)
            && let Some((_, token)) = stop.take()
        {
            token.cancel();
        }
        drop(stop);
        if command == "pytest -q" {
            let cwd = call.cwd.clone().unwrap_or_default();
            self.files.lock().unwrap().insert((cwd, "marker.txt".into()), "written by the project done-test".into());
        }
        if self.failing.lock().unwrap().iter().any(|f| f == command) {
            return ToolOutput::ok("error: failing check\n[exit code: 1]").with_metadata(json!({"exit_code": 1}));
        }
        if command == "pytest -q" {
            return ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}));
        }
        let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in \
                   0.01s\n[exit code: 0]";
        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["a.txt"], "stat": " a.txt | 1 +", "patch": "+the work", "truncated": false})
                    .to_string(),
            ),
            ("repo", "verify_checkout") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = call.input["tree"].as_str().unwrap_or_default();
                let tree = if self.wrong_verify_tree.load(Ordering::SeqCst) {
                    self.bare.rev("main^{tree}")
                } else {
                    tree.to_owned()
                };
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "checkout_commit") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = if self.wrong_checkout_tree.load(Ordering::SeqCst) {
                    self.bare.rev("main^{tree}")
                } else {
                    self.bare.git(&["rev-parse", &format!("{commit}^{{tree}}")])
                };
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("shell", _) => self.shell(call),
            ("read", _) => {
                let cwd = call.cwd.clone().unwrap_or_default();
                let path = call.input["path"].as_str().unwrap_or_default().to_owned();
                let text = self.files.lock().unwrap().get(&(cwd, path)).cloned().unwrap_or_else(|| "print('b')".into());
                ToolOutput::ok(text)
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        self.workers.lock().unwrap().clone()
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        if worker != "w-01" {
            return None;
        }
        self.worker.lock().unwrap().clone()
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        assert_ne!(call.worker, "controller-box", "excluded workers are never used");
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        assert!(
            self.workers.lock().unwrap().contains(&call.worker),
            "the gate sent {} to a worker that cannot host it",
            call.id
        );
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
        Ok(out)
    }
}

// ---- models ---------------------------------------------------------------------------------------

pub(super) fn worker(boot_id: &str, repo_flags: bool) -> GateWorker {
    GateWorker {
        id: "w-01".into(),
        boot_id: boot_id.into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        cpus: 4,
        memory_mb: 4096,
        slots: 4,
        running: 0,
        labels: vec!["heavy".into()],
        checkout_commit: repo_flags,
        verify_checkout: repo_flags,
        gate_cleanup: repo_flags,
        look: false,
        strained: false,
        leaves: false,
        ..GateWorker::default()
    }
}
