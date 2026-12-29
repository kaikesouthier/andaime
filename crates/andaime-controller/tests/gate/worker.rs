//! Pretend workers: they merge in the repository, and answer the gate's calls from their journal.

use crate::bare::Bare;
use crate::models::TestModels;
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use andaime_store::Store;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
pub(super) struct Fake {
    bare: Bare,
    pub(super) workers: Mutex<Vec<String>>,
    journal: Mutex<HashMap<String, ToolOutput>>,
    pub(super) ran: Mutex<Vec<ExecCall>>,
    pub(super) conflict: AtomicBool,
    pub(super) failing: Mutex<Vec<String>>,
    /// Failing commands end only after these models' audit gave its verdict.
    pub(super) after_audit: Mutex<Option<Arc<TestModels>>>,
    /// Moves main once, before the first check runs.
    pub(super) move_main: AtomicBool,
    /// Pauses the run when this shell command finishes (as the owner pausing does).
    pub(super) pause_on: Mutex<Option<(String, Store)>>,
    /// Starts draining the call's worker once this call ("merge" or a shell command) finishes,
    /// when it runs on that worker: (what, worker).
    pub(super) drain_on: Mutex<Option<(String, String)>>,
    /// The change shows on a page, on workers that run the gate's checkouts in sandboxes and can
    /// show pages.
    pub(super) pages: AtomicBool,
}

impl Fake {
    pub(super) fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(vec!["controller-box".into(), "w-01".into()]),
            journal: Mutex::default(),
            ran: Mutex::default(),
            conflict: AtomicBool::new(false),
            failing: Mutex::default(),
            after_audit: Mutex::default(),
            move_main: AtomicBool::new(false),
            pause_on: Mutex::default(),
            drain_on: Mutex::default(),
            pages: AtomicBool::new(false),
        })
    }

    fn is_shell(call: &ExecCall, command: &str) -> bool {
        call.tool == "shell" && call.input["command"].as_str() == Some(command)
    }

    pub(super) fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().iter().map(|c| c.id.clone()).collect()
    }

    /// The steps that ran, a check's without the fingerprint of its command.
    pub(super) fn steps(&self) -> Vec<String> {
        self.ran()
            .iter()
            .map(|id| {
                let step = id.splitn(5, '.').nth(4).unwrap_or_default();
                let check = step.strip_prefix("check").and_then(|rest| rest.split_once('-'));
                check.map_or_else(|| step.to_owned(), |(i, _)| format!("check{i}"))
            })
            .collect()
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                if self.conflict.load(Ordering::SeqCst) {
                    let base = self.bare.rev("refs/heads/main");
                    return ToolOutput::ok(json!({"merged": false, "base": base, "conflicts": ["app.py"]}).to_string());
                }
                let branch = call.input["branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, call.input["gate_branch"].as_str().unwrap());
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": [if self.pages.load(Ordering::SeqCst) { "site/home.css" } else { "app.py" }], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap();
                if command == "pwd" && self.pages.load(Ordering::SeqCst) {
                    ToolOutput::ok("/work\n")
                } else if command == "pwd" {
                    let cwd = call.cwd.as_deref().unwrap_or_default();
                    ToolOutput::ok(format!("/work/{cwd}\n"))
                } else {
                    if self.move_main.swap(false, Ordering::SeqCst) {
                        let main = self.bare.rev("refs/heads/main");
                        self.bare.commit_on(MAIN, &main, "someone else's merge");
                    }
                    if self.failing.lock().unwrap().iter().any(|f| f == command) {
                        let log = format!("{}error[E0308]: mismatched types\n[exit code: 101]", "noise\n".repeat(2000));
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 101}))
                    } else {
                        let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; \
                                   finished in 0.01s\n[exit code: 0]";
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                    }
                }
            }
            ("read", _) => ToolOutput::ok("print('b')"),
            ("look", _) => ToolOutput::ok("/ at 375 px: no problems").with_metadata(json!({"looked": true})),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        };
        // The worker starts draining right after this call, as a worker does: the call it has
        // finishes, and it takes no new one.
        let drains = self.drain_on.lock().unwrap().clone().is_some_and(|(what, worker)| {
            worker == call.worker
                && ((what == "merge" && call.tool == "repo" && action == "merge") || Self::is_shell(call, &what))
        });
        if drains {
            let worker = call.worker.clone();
            self.workers.lock().unwrap().retain(|w| w != &worker);
        }
        out
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        self.workers.lock().unwrap().clone()
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let look = self.pages.load(Ordering::SeqCst);
        look.then(|| GateWorker { id: worker.to_owned(), look, ..GateWorker::default() })
    }

    fn sandboxed(&self, _worker: &str, _dir: &str) -> bool {
        self.pages.load(Ordering::SeqCst)
    }

    async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        assert_ne!(call.worker, "controller-box", "excluded workers are never used");
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        assert!(
            self.workers.lock().unwrap().contains(&call.worker),
            "the gate sent {} to {}, which cannot host it",
            call.id,
            call.worker
        );
        self.ran.lock().unwrap().push(call.clone());
        let audited = self.after_audit.lock().unwrap().clone();
        if let Some(models) = audited.filter(|_| self.failing.lock().unwrap().iter().any(|f| Self::is_shell(&call, f)))
        {
            while models.used.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The verdict is a call in the answer that was just booked.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
        // The run is paused right after the chosen command, as the owner pausing does.
        let pause = self
            .pause_on
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(command, _)| Self::is_shell(&call, command))
            .map(|(_, store)| store.clone());
        if let Some(store) = pause {
            let run = store.current_run("demo").await.unwrap();
            store.set_run_paused(run.id, true).await.unwrap();
        }
        Ok(out)
    }
}
