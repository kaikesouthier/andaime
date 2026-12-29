//! Pretend workers, with ways to misbehave.

use crate::bare::Bare;
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
pub(super) struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    /// Merges of these branches fail the way `git merge` fails without conflicts (unrelated
    /// histories, an invalid path on this OS, a stale lock, ...).
    pub(super) merge_fails: Mutex<Vec<String>>,
    /// The merge answers this ref's commit as its `commit` instead of the merge it pushed.
    pub(super) answer_commit_of: Mutex<Option<String>>,
    /// The merge answers the task's head as its `base` (its second parent, not its first).
    pub(super) base_is_task_head: AtomicBool,
    /// Someone else moves main during every round's checks.
    pub(super) main_keeps_moving: AtomicBool,
    /// The merge count when main was last moved by someone else.
    moved_at: AtomicU32,
    /// Shell answers by command: (output, exit code). Others pass with 5 tests.
    pub(super) shell: Mutex<HashMap<String, (String, i64)>>,
    /// `read` answers by path.
    pub(super) files: Mutex<HashMap<String, String>>,
    /// Cancelled when a `read` runs: the controller stops right after the call.
    pub(super) stop_on_read: Mutex<Option<CancellationToken>>,
    /// Cancelled when this shell command runs: the controller stops right after it.
    pub(super) stop_on_command: Mutex<Option<(String, CancellationToken)>>,
    /// The worker is gone when the next `read` comes, and back after it.
    pub(super) gone_on_read: AtomicBool,
    pub(super) merges: AtomicU32,
}

impl Fake {
    pub(super) fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            merge_fails: Mutex::default(),
            answer_commit_of: Mutex::default(),
            base_is_task_head: AtomicBool::new(false),
            main_keeps_moving: AtomicBool::new(false),
            moved_at: AtomicU32::new(0),
            shell: Mutex::default(),
            files: Mutex::default(),
            stop_on_read: Mutex::default(),
            stop_on_command: Mutex::default(),
            gone_on_read: AtomicBool::new(false),
            merges: AtomicU32::new(0),
        })
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                self.merges.fetch_add(1, Ordering::SeqCst);
                let branch = call.input["branch"].as_str().unwrap();
                if self.merge_fails.lock().unwrap().iter().any(|b| b == branch) {
                    return ToolOutput::error("Error: git merge failed: fatal: refusing to merge unrelated histories");
                }
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                if self.bare.exists(&format!("refs/heads/{gate_branch}")) {
                    // As a push to it would be: the repository refuses to rewrite a branch.
                    return ToolOutput::error("Error: git push failed: ! [rejected] (non-fast-forward)");
                }
                let (mut base, mut commit) = self.bare.merge(branch, gate_branch);
                if let Some(r) = self.answer_commit_of.lock().unwrap().as_deref() {
                    commit = self.bare.rev(r);
                }
                if self.base_is_task_head.load(Ordering::SeqCst) {
                    base = self.bare.rev(&format!("refs/heads/{branch}"));
                }
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let merges = self.merges.load(Ordering::SeqCst);
                if self.main_keeps_moving.load(Ordering::SeqCst)
                    && self.moved_at.swap(merges, Ordering::SeqCst) != merges
                {
                    let main = self.bare.rev("refs/heads/main");
                    self.bare.commit_on(MAIN, &main, "someone else's merge");
                }
                let command = call.input["command"].as_str().unwrap();
                let mut stop = self.stop_on_command.lock().unwrap();
                if stop.as_ref().is_some_and(|(c, _)| c == command) {
                    stop.take().unwrap().1.cancel();
                }
                drop(stop);
                if let Some((log, code)) = self.shell.lock().unwrap().get(command) {
                    return ToolOutput::ok(log.clone()).with_metadata(json!({"exit_code": code}));
                }
                if command == "pwd" {
                    let cwd = call.cwd.as_deref().unwrap_or_default();
                    return ToolOutput::ok(format!("/work/{cwd}\n"));
                }
                let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in \
                           0.01s\n[exit code: 0]";
                ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
            }
            ("read", _) => {
                let path = call.input["path"].as_str().unwrap_or_default();
                let text = self.files.lock().unwrap().get(path).cloned().unwrap_or_else(|| "print('b')".into());
                if let Some(t) = self.stop_on_read.lock().unwrap().take() {
                    t.cancel();
                }
                ToolOutput::ok(text)
            }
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
        // Like `HubExec`: a stopping controller asks for nothing more.
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        if call.tool == "read" && self.gone_on_read.swap(false, Ordering::SeqCst) {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id, out.clone());
        Ok(out)
    }
}
