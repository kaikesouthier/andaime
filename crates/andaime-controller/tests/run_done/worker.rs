//! Pretend workers that run the done-test as they are told.

use crate::bare::Bare;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// The project's done-test in the gate tests.
pub(super) const DONE_TEST: &str = "pytest -q";

// ---- fake workers ---------------------------------------------------------------------------------

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
pub(super) struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<String>>,
    /// Commands that fail.
    pub(super) failing: Mutex<Vec<String>>,
    /// While set, the project's done-test is taken but never answered: the controller stops
    /// while the worker runs it.
    pub(super) hold: AtomicBool,
    pub(super) held: Notify,
}

impl Fake {
    pub(super) fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            failing: Mutex::default(),
            hold: AtomicBool::new(false),
            held: Notify::new(),
        })
    }

    pub(super) fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, call.input["gate_branch"].as_str().unwrap());
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap();
                if self.failing.lock().unwrap().iter().any(|f| f == command) {
                    let log = "collected 5 items\nerror[E0308]: mismatched types\n[exit code: 1]";
                    ToolOutput::ok(log).with_metadata(json!({"exit_code": 1}))
                } else {
                    let log = "5 passed in 0.01s\n[exit code: 0]";
                    ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                }
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        vec!["w-02".into(), "controller-box".into(), "w-01".into()]
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        assert_ne!(call.worker, "controller-box", "excluded workers are never used");
        if call.id.starts_with("settle.") {
            assert_eq!(call.worker, "w-01", "the check of main takes the first worker in order");
        }
        let known = self.journal.lock().unwrap().get(&call.id).cloned();
        let out = if let Some(out) = known {
            out
        } else {
            self.ran.lock().unwrap().push(call.id.clone());
            let out = self.run(&call);
            self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
            out
        };
        let project_test = call.tool == "shell" && call.input["command"] == DONE_TEST;
        if project_test && self.hold.load(Ordering::SeqCst) {
            self.held.notify_one();
            cancel.cancelled().await;
            return Err(GateError::Stopped);
        }
        Ok(out)
    }
}
