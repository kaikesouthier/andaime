//! A pretend worker: it answers from its journal, runs what it is told, and counts what it ran.

use crate::bare::Bare;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec, GateWorker};
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_core::ToolOutput;
use andaime_proto::Capabilities;
use andaime_store::NewExec;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) const PROBE: &str = "toolchain-probe";

/// A fake worker that answers from a journal by exec id and serves both the gate and preflight.
pub(super) struct Fake {
    bare: Bare,
    workers: Mutex<Vec<String>>,
    journal: Mutex<HashMap<String, ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    pub(super) worker: Mutex<Option<GateWorker>>,
    probe_output: Mutex<ToolOutput>,
    commands: Mutex<HashMap<String, ToolOutput>>,
    attempt_commands: Mutex<HashMap<String, ToolOutput>>,
    /// The second run of a check answers as the first one did.
    pub(super) fails_twice: AtomicBool,
    /// What the second run of a check answers instead, whichever check it is.
    pub(super) second_answer: Mutex<Option<ToolOutput>>,
    /// And a third run, if it is not the same.
    pub(super) third_answer: Mutex<Option<ToolOutput>>,
    commit_sha: Mutex<String>,
    pub(super) stop_on_command: Mutex<Option<(String, CancellationToken)>>,
    cancel_calls: Mutex<Vec<String>>,
}

pub(super) fn gate_worker(boot_id: &str) -> GateWorker {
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
        labels: vec![],
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        look: false,
        strained: false,
        leaves: false,
        ..GateWorker::default()
    }
}

pub(super) fn shell_ok(content: &str, exit_code: i64) -> ToolOutput {
    ToolOutput::ok(content).with_metadata(json!({"exit_code": exit_code}))
}

impl Fake {
    pub(super) fn new(bare: Bare, commit_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(vec!["controller-box".into(), "w-01".into()]),
            journal: Mutex::default(),
            ran: Mutex::default(),
            worker: Mutex::default(),
            probe_output: Mutex::new(shell_ok("toolchain A", 0)),
            commands: Mutex::default(),
            attempt_commands: Mutex::default(),
            fails_twice: AtomicBool::new(false),
            second_answer: Mutex::new(None),
            third_answer: Mutex::new(None),
            commit_sha: Mutex::new(commit_sha.to_owned()),
            stop_on_command: Mutex::default(),
            cancel_calls: Mutex::default(),
        })
    }

    pub(super) fn set_command(&self, command: &str, out: ToolOutput) {
        self.commands.lock().unwrap().insert(command.to_owned(), out);
    }

    /// Makes `command` fail only in the merged attempt checkout, so a baseline check on main
    /// passes and the failure stays task-attributed.
    pub(super) fn set_attempt_command(&self, command: &str, out: ToolOutput) {
        self.attempt_commands.lock().unwrap().insert(command.to_owned(), out);
    }

    pub(super) fn set_probe(&self, out: ToolOutput) {
        *self.probe_output.lock().unwrap() = out;
    }

    pub(super) fn procs(&self) -> Vec<ExecCall> {
        self.ran.lock().unwrap().clone()
    }

    pub(super) fn shell_ids(&self, command: &str) -> Vec<String> {
        self.ran
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.tool == "shell" && c.input.get("command").and_then(Value::as_str) == Some(command))
            .map(|c| c.id.clone())
            .collect()
    }

    fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " src/a.py | 1 +", "patch": "+the work", "truncated": false})
                    .to_string(),
            ),
            ("repo", "verify_checkout") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = call.input["tree"].as_str().unwrap_or_default();
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "checkout_commit") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "commit") => ToolOutput::ok(
                json!({"commit": *self.commit_sha.lock().unwrap(), "committed": true, "files": ["app.py"]}).to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap_or_default().to_owned();
                if command == "pwd" {
                    return ToolOutput::ok(format!("/work/{}\n", call.cwd.as_deref().unwrap_or_default()));
                }
                if command == PROBE {
                    return self.probe_output.lock().unwrap().clone();
                }
                if call.cwd.as_deref().is_some_and(|c| c.ends_with(".againb"))
                    && let Some(out) = self.third_answer.lock().unwrap().clone()
                {
                    return out;
                }
                let is_again = |c: &str| c.ends_with(".again") || c.ends_with(".againb");
                if call.cwd.as_deref().is_some_and(is_again)
                    && let Some(out) = self.second_answer.lock().unwrap().clone()
                {
                    return out;
                }
                let again = self.fails_twice.load(Ordering::SeqCst);
                let has_the_change = |c: &str| c.starts_with("gate-attempts/") || (again && is_again(c));
                if call.cwd.as_deref().is_some_and(has_the_change)
                    && let Some(out) = self.attempt_commands.lock().unwrap().get(&command)
                {
                    return out.clone();
                }
                if let Some(out) = self.commands.lock().unwrap().get(&command) {
                    return out.clone();
                }
                if command == "pytest -q" || command == "cargo test" {
                    return ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}));
                }
                ToolOutput::ok(
                    "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
                     [exit code: 0]",
                )
                .with_metadata(json!({"exit_code": 0}))
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }

    fn journaled(&self, call: &ExecCall) -> ToolOutput {
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return out.clone();
        }
        let call = &plain(call);
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run_call(call);
        self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
        // The worker stops the controller right after this command, as a shutdown does.
        let stop = {
            let mut stop = self.stop_on_command.lock().unwrap();
            if stop.as_ref().is_some_and(|(c, _)| c.as_str() == probe_command(call)) { stop.take() } else { None }
        };
        if let Some((_, token)) = stop {
            token.cancel();
        }
        out
    }
}

/// `call` without what is put around a check at `finish`.
fn plain(call: &ExecCall) -> ExecCall {
    let mut call = call.clone();
    let told = probe_command(&call).split_once('\n').filter(|(first, _)| first.starts_with("export CHECK_BASE="));
    let check = |around: &str| Some(around.split_once("\n(\n")?.1.rsplit_once("\n)\nCODE=")?.0.to_owned());
    if let Some(command) = told.and_then(|(_, around)| check(around)) {
        call.input["command"] = command.into();
    }
    call
}

pub(super) fn probe_command(call: &ExecCall) -> &str {
    call.input.get("command").and_then(Value::as_str).unwrap_or_default()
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
        assert!(
            self.workers.lock().unwrap().contains(&call.worker),
            "the gate sent {} to a worker that cannot host it",
            call.id
        );
        Ok(self.journaled(&call))
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.cancel_calls.lock().unwrap().push(exec_id.to_owned());
    }
}

#[async_trait]
impl WorkerLink for Fake {
    fn online(&self) -> Vec<String> {
        self.workers.lock().unwrap().clone()
    }

    fn worker_caps(&self, worker: &str) -> Option<Capabilities> {
        let info = self.worker_info(worker)?;
        Some(Capabilities {
            os: info.os,
            arch: info.arch,
            tools: vec!["shell".into(), "repo".into()],
            boot_id: info.boot_id,
            shell_env_digest: info.shell_env_digest,
            checkout_commit: info.checkout_commit,
            verify_checkout: info.verify_checkout,
            ..Capabilities::default()
        })
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        assert!(sandbox.is_none(), "preflight and gate calls run as the worker");
        let call = ExecCall {
            worker: exec.worker_id,
            id: exec.id.unwrap_or_default(),
            tool: exec.tool,
            input: exec.input,
            cwd: exec.cwd,
            timeout: Duration::from_secs(u64::from(exec.timeout_secs)),
        };
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        if cancel.is_cancelled() {
            return Err(LinkError::Cancelled);
        }
        Ok(self.journaled(&call))
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.cancel_calls.lock().unwrap().push(exec_id.to_owned());
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}
