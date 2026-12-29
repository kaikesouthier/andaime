//! Tools whose writes wait for the test.

use crate::rig::PATIENCE;
use andaime_agent::{HostCall, HostResult, ToolHost};
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::overseer::{AgentControl, Told};
use andaime_core::ToolOutput;
use andaime_store::NewExec;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

/// Calls that wait until the test lets one through (or their session is cancelled).
pub(super) struct Valve {
    arrived: tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>,
    tx: mpsc::UnboundedSender<String>,
    open: Semaphore,
}

impl Default for Valve {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { arrived: tokio::sync::Mutex::new(rx), tx, open: Semaphore::new(0) }
    }
}

impl Valve {
    /// Holds a call until it is let through: true, or cancelled: false.
    async fn hold(&self, id: &str, cancel: &CancellationToken) -> bool {
        let _ = self.tx.send(id.to_owned());
        tokio::select! {
            permit = self.open.acquire() => {
                permit.unwrap().forget();
                true
            }
            () = cancel.cancelled() => false,
        }
    }

    /// Waits for the next held call; returns its exec id.
    pub(super) async fn arrived(&self) -> String {
        let next = async { self.arrived.lock().await.recv().await.unwrap() };
        tokio::time::timeout(PATIENCE, next).await.expect("no call arrived")
    }

    pub(super) fn let_one_through(&self) {
        self.open.add_permits(1);
    }
}

/// One online worker; its writes wait at the valve.
#[derive(Default)]
pub(super) struct FakeLink {
    pub(super) execs: Mutex<Vec<NewExec>>,
    pub(super) writes: Valve,
    /// Paths the fake's write/edit calls changed, reported by `repo commit` like a real diff.
    changed: Mutex<Vec<String>>,
    /// When set, the agent's checkout is gone until a repo checkout makes it again.
    pub(super) missing: AtomicBool,
}

impl FakeLink {
    pub(super) fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap()).collect()
    }
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec.clone());
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let content = match (exec.tool.as_str(), action) {
            ("write", _) => {
                if !self.writes.hold(exec.id.as_deref().unwrap_or_default(), cancel).await {
                    return Err(LinkError::Cancelled);
                }
                let path = exec.input.get("path").and_then(Value::as_str).unwrap_or_default().to_owned();
                if !path.is_empty() {
                    let mut changed = self.changed.lock().unwrap();
                    if !changed.contains(&path) {
                        changed.push(path);
                    }
                }
                "write done".to_owned()
            }
            ("repo", "checkout") => {
                self.missing.store(false, Ordering::SeqCst);
                json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string()
            }
            ("repo", "commit") => {
                let files = self.changed.lock().unwrap().clone();
                json!({"commit": "abc1234567890", "committed": true, "files": files}).to_string()
            }
            ("shell", _) if self.missing.load(Ordering::SeqCst) => {
                return Ok(ToolOutput::error("Error: No such file or directory (os error 2)"));
            }
            ("shell", _) => format!("/work/{}\n[exit code 0]", exec.cwd.clone().unwrap_or_default()),
            (tool, _) => format!("{tool} done"),
        };
        Ok(ToolOutput::ok(content))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

/// The plan master's read tool; reads wait at the valve.
#[derive(Default)]
pub(super) struct Reader {
    pub(super) reads: Valve,
}

#[async_trait]
impl ToolHost for Reader {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if !self.reads.hold(&call.exec_id, call.cancel).await {
            return HostResult::error("cancelled");
        }
        HostResult::ok("# Linkshort\nA link shortener.")
    }
}

/// The overseer's hands; these tests do not use them.
pub(super) struct NoControl;

#[async_trait]
impl AgentControl for NoControl {
    async fn pause(&self, _agent: &str, _reason: &str) {}
    async fn resume(&self, _agent: &str) -> Result<(), String> {
        Ok(())
    }
    async fn message(&self, _agent: &str, _text: &str) -> Told {
        Told::Now
    }
    async fn release(&self, _agent: &str, _task: &str) {}
}
