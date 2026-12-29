//! Pretend workers that merge in the repository, or answer a merge as they are told.

use crate::bare::Bare;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub(super) struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    /// Answer like the old worker on a no-op: `merged: true`, `commit == base`, no `head`/`no_op`.
    pub(super) legacy_no_op: AtomicBool,
    /// Move the task branch right after the merge, before the controller verifies it.
    pub(super) branch_race: AtomicBool,
    pub(super) raced_head: Mutex<Option<String>>,
    /// Merge onto this commit instead of main.
    pub(super) base_override: Mutex<Option<String>>,
    /// Answer `no_op: true` for a branch that is not contained in main.
    pub(super) lie_no_op: AtomicBool,
    /// Fail every merge with an error of git's.
    pub(super) merge_breaks: AtomicBool,
}

impl Fake {
    pub(super) fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            legacy_no_op: AtomicBool::new(false),
            branch_race: AtomicBool::new(false),
            raced_head: Mutex::default(),
            base_override: Mutex::default(),
            lie_no_op: AtomicBool::new(false),
            merge_breaks: AtomicBool::new(false),
        })
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") if self.merge_breaks.load(Ordering::SeqCst) => {
                ToolOutput::error("Error: git merge failed: fatal: refusing to merge unrelated histories")
            }
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let main = self.bare.rev("refs/heads/main");
                let task_head = self.bare.rev(&format!("refs/heads/{branch}"));
                if self.legacy_no_op.load(Ordering::SeqCst) {
                    // The old worker pushed main to the gate branch and answered commit == base.
                    self.bare.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &main]);
                    return ToolOutput::ok(
                        json!({"merged": true, "base": main, "commit": main, "conflicts": []}).to_string(),
                    );
                }
                if self.lie_no_op.load(Ordering::SeqCst) {
                    return ToolOutput::ok(
                        json!({
                            "merged": true, "no_op": true, "base": main, "head": task_head, "commit": main,
                            "tree": self.bare.rev("refs/heads/main^{tree}"), "clean": true, "conflicts": [],
                        })
                        .to_string(),
                    );
                }
                let base = self.base_override.lock().unwrap().clone().unwrap_or_else(|| main.clone());
                if task_head == base || self.bare.contains(&task_head, &base) {
                    return ToolOutput::ok(
                        json!({
                            "merged": true, "no_op": true, "base": base, "head": task_head, "commit": base,
                            "tree": self.bare.rev(&format!("{base}^{{tree}}")), "clean": true, "conflicts": [],
                        })
                        .to_string(),
                    );
                }
                let commit = self.bare.merge_commit(&base, &task_head, gate_branch);
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                if self.branch_race.swap(false, Ordering::SeqCst) {
                    let moved = self.bare.commit_on(branch, &task_head, "moved during the merge");
                    *self.raced_head.lock().unwrap() = Some(moved);
                }
                ToolOutput::ok(
                    json!({
                        "merged": true, "no_op": false, "base": base, "head": task_head, "commit": commit,
                        "tree": tree, "clean": true, "conflicts": [],
                    })
                    .to_string(),
                )
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap();
                if command == "pwd" {
                    return ToolOutput::ok(format!(
                        "/work/{}\n",
                        call.input.get("cwd").and_then(Value::as_str).unwrap_or_default()
                    ));
                }
                let log = "test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]";
                ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
            }
            ("read", _) => ToolOutput::ok("print('b')"),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        vec!["controller-box".into(), "w-01".into()]
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id, out.clone());
        Ok(out)
    }
}
