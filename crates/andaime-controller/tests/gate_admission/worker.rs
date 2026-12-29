//! Pretend workers of a set size, whose checks can be held.

use crate::bare::Bare;
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{CleanOutcome, ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct WorkerCfg {
    pub(super) id: String,
    pub(super) capacity: u32,
    pub(super) busy: u32,
}

pub(super) fn worker_cfg(id: &str, capacity: u32) -> WorkerCfg {
    WorkerCfg { id: id.into(), capacity, busy: 0 }
}

#[derive(Clone)]
pub(super) struct Hold {
    worker: Option<String>,
    command: String,
    permits: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Hold {
    /// How many calls wait here now.
    pub(super) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Lets every call through, now and later.
    pub(super) fn release(&self) {
        self.permits.add_permits(1);
    }

    async fn wait(&self) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        let _guard = WaitGuard(&self.waiting);
        if let Ok(permit) = self.permits.acquire().await {
            drop(permit);
        }
    }
}

struct WaitGuard<'a>(&'a AtomicUsize);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct Fake {
    bare: Bare,
    pub(super) workers: Mutex<Vec<WorkerCfg>>,
    journal: Mutex<HashMap<(String, String), ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    /// What a shell call waits for, in this order.
    holds: Mutex<Vec<Hold>>,
    pub(super) abandoned: Mutex<Vec<(String, String)>>,
}

impl Fake {
    pub(super) fn new(bare: Bare, workers: Vec<WorkerCfg>) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(workers),
            journal: Mutex::default(),
            ran: Mutex::default(),
            holds: Mutex::default(),
            abandoned: Mutex::default(),
        })
    }

    pub(super) fn set_hold(&self, worker: Option<&str>, command: &str, permits: usize) -> Hold {
        let hold = Hold {
            worker: worker.map(str::to_owned),
            command: command.into(),
            permits: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        };
        self.holds.lock().unwrap().push(hold.clone());
        hold
    }

    fn cfg(&self, worker: &str) -> Option<WorkerCfg> {
        self.workers.lock().unwrap().iter().find(|w| w.id == worker).cloned()
    }

    async fn shell(&self, call: &ExecCall) -> ToolOutput {
        let command = call.input["command"].as_str().unwrap_or_default();
        if command == "pwd" {
            let cwd = call.cwd.as_deref().unwrap_or_default();
            return ToolOutput::ok(format!("/work/{cwd}\n"));
        }
        let mut holds = self.holds.lock().unwrap().clone();
        holds.retain(|h| h.command == command && h.worker.as_deref().is_none_or(|worker| worker == call.worker));
        for hold in holds {
            hold.wait().await;
        }
        if command == "pytest -q" {
            ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
        } else {
            ToolOutput::ok("test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]")
                .with_metadata(json!({"exit_code": 0}))
        }
    }

    async fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(|v| v.as_str()).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap_or_default().to_owned();
                let into = call.input["into"].as_str().unwrap_or(MAIN).to_owned();
                let gate_branch = call.input["gate_branch"].as_str().unwrap().to_owned();
                let (base, commit) = self.bare.merge_into(&branch, &into, &gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["a.txt"], "stat": "", "patch": "+work", "truncated": false}).to_string(),
            ),
            ("shell", _) => self.shell(call).await,
            ("read", _) => ToolOutput::ok("print('a')"),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.workers.lock().unwrap().iter().map(|w| w.id.clone()).collect();
        ids.sort();
        ids
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let cfg = self.cfg(worker)?;
        Some(GateWorker {
            id: cfg.id.clone(),
            boot_id: format!("boot-{}", cfg.id),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            cpus: 4,
            memory_mb: 4096,
            slots: cfg.capacity,
            running: cfg.busy,
            labels: Vec::new(),
            checkout_commit: false,
            verify_checkout: false,
            gate_cleanup: true,
            look: false,
            strained: false,
            leaves: false,
            ..GateWorker::default()
        })
    }

    async fn clean_dir(
        &self,
        _worker: &str,
        _dir: &str,
        _min_age_secs: u32,
        _cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        Ok(CleanOutcome::Cleaned)
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, _reason: &str) -> Result<usize, GateError> {
        self.abandoned.lock().unwrap().push((worker.to_owned(), prefix.to_owned()));
        let mut journal = self.journal.lock().unwrap();
        let before = journal.len();
        journal.retain(|(w, id), _| !(w == worker && id.starts_with(prefix)));
        Ok(before - journal.len())
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if self.cfg(&call.worker).is_none() {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        let key = (call.worker.clone(), call.id.clone());
        if let Some(out) = self.journal.lock().unwrap().get(&key) {
            return Ok(out.clone());
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run_call(&call).await;
        self.journal.lock().unwrap().insert(key, out.clone());
        Ok(out)
    }
}
