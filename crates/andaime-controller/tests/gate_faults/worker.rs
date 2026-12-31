//! Pretend workers, with ways to misbehave.

use crate::bare::Bare;
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// One shell answer chosen by the call's folder and the command it contains.
#[derive(Clone)]
pub(super) struct ShellRule {
    pub(super) cwd_prefix: Option<String>,
    pub(super) cwd_suffix: Option<String>,
    pub(super) command_contains: String,
    pub(super) out: ToolOutput,
}

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
pub(super) struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    /// Extra eligible workers besides controller-box and w-01.
    pub(super) extra_workers: Mutex<Vec<String>>,
    /// Reports workers that can verify checkouts, and answers checkout/verify repo actions.
    pub(super) own_checkouts: AtomicBool,
    /// Shell answers chosen by a folder and a command substring, checked before `shell`.
    pub(super) shell_rules: Mutex<Vec<ShellRule>>,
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
    /// How many exec calls the worker still answers with `WorkerGone` while staying listed.
    pub(super) gone_calls: AtomicU32,
    pub(super) merges: AtomicU32,
}

impl Fake {
    pub(super) fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            extra_workers: Mutex::default(),
            own_checkouts: AtomicBool::new(false),
            shell_rules: Mutex::default(),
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
            gone_calls: AtomicU32::new(0),
            merges: AtomicU32::new(0),
        })
    }

    /// Takes one of the worker-gone calls left to answer, while the worker stays listed.
    #[allow(deprecated, reason = "its new name, `try_update`, needs a newer Rust than this project's")]
    fn take_gone(&self) -> bool {
        self.gone_calls.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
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
                let into = call.input["into"].as_str().unwrap_or(MAIN);
                let (mut base, mut commit) = self.bare.merge_into(branch, into, gate_branch);
                if let Some(r) = self.answer_commit_of.lock().unwrap().as_deref() {
                    commit = self.bare.rev(r);
                }
                if self.base_is_task_head.load(Ordering::SeqCst) {
                    base = self.bare.rev(&format!("refs/heads/{branch}"));
                }
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "checkout_commit" | "verify_checkout") => {
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                ToolOutput::ok(json!({"head": commit, "tree": tree, "clean": true}).to_string())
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
                let cwd = call.cwd.as_deref().unwrap_or_default();
                let rule = self
                    .shell_rules
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|rule| {
                        rule.cwd_prefix.as_deref().is_none_or(|p| cwd.starts_with(p))
                            && rule.cwd_suffix.as_deref().is_none_or(|s| cwd.ends_with(s))
                            && command.contains(&rule.command_contains)
                    })
                    .cloned();
                if let Some(rule) = rule {
                    return rule.out;
                }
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
        let mut ids = vec!["controller-box".into(), "w-01".into()];
        for worker in self.extra_workers.lock().unwrap().iter() {
            if !ids.contains(worker) {
                ids.push(worker.clone());
            }
        }
        ids
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        if !self.own_checkouts.load(Ordering::SeqCst) || !self.workers().iter().any(|w| w == worker) {
            return None;
        }
        Some(GateWorker {
            id: worker.into(),
            boot_id: format!("boot-{worker}"),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            cpus: 4,
            slots: 4,
            checkout_commit: true,
            verify_checkout: true,
            ..GateWorker::default()
        })
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        // Like `HubExec`: a stopping controller asks for nothing more.
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if self.take_gone() {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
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
