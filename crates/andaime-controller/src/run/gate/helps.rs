//! The calls of a place that only helps: none of them waits for a worker that takes no new work.
//!
//! A call for a worker that is about to be updated is held until it is back. Whoever works in one place has to wait
//! for that. Where others go on with the same work it is only lost time: seen live, one try of an exam was held for
//! 25 minutes, and three other checkouts had long been through with all the rest.

use super::exec::{ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Hands calls on while their worker takes any, and refuses them once it does not.
pub struct Helps<'a>(pub &'a dyn GateExec);

#[async_trait]
impl GateExec for Helps<'_> {
    fn workers(&self) -> Vec<String> {
        self.0.workers()
    }

    fn away(&self, worker: &str) -> bool {
        self.0.away(worker)
    }

    async fn asked_before(&self, call: &ExecCall) -> Option<Value> {
        self.0.asked_before(call).await
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        self.0.worker_info(worker)
    }

    fn keep(&self, worker: &str) -> Option<Arc<()>> {
        self.0.keep(worker)
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, reason: &str) -> Result<usize, GateError> {
        self.0.abandon_prefix(worker, prefix, reason).await
    }

    fn sandboxed(&self, worker: &str, dir: &str) -> bool {
        self.0.sandboxed(worker, dir)
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if !self.0.workers().contains(&call.worker) {
            return Err(GateError::WorkerGone(format!("{} takes no new work", call.worker)));
        }
        self.0.exec(call, cancel).await
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.0.cancel_exec(exec_id).await;
    }
}
