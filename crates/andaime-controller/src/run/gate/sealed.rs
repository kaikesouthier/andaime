//! The one way out for whoever runs scripts of an agent's own that must reach nothing.

use super::exec::{ExecCall, GateError, GateExec, GateWorker};
use andaime_core::ToolOutput;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How the id of every sealed call ends, and no other. An id names one call for ever: one that runs with a
/// network, or ran, never answers for one that is sealed.
pub(super) const SEALED_ID: &str = ".sealed";

/// Hands calls on to sealed sandboxes and nowhere else: who holds only this has no way to a network, to the
/// machine's services or to the worker itself, whatever it asks for.
pub struct Sealed(Arc<dyn GateExec>);

impl Sealed {
    #[must_use]
    pub fn new(exec: &Arc<dyn GateExec>) -> Self {
        Self(Arc::clone(exec))
    }
}

#[async_trait]
impl GateExec for Sealed {
    fn workers(&self) -> Vec<String> {
        self.0.workers()
    }

    fn away(&self, worker: &str) -> bool {
        self.0.away(worker)
    }

    async fn asked_before(&self, call: &ExecCall) -> Option<Value> {
        self.0.asked_before(&closed(call.clone())).await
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
        self.0.seals(worker, dir)
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        self.0.exec_sealed(call, cancel).await
    }

    async fn exec_sealed(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        self.0.exec_sealed(call, cancel).await
    }

    fn seals(&self, worker: &str, dir: &str) -> bool {
        self.0.seals(worker, dir)
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.0.cancel_exec(&format!("{exec_id}{SEALED_ID}")).await;
    }
}

/// `call` under the id it has when it is sealed.
pub(super) fn closed(call: ExecCall) -> ExecCall {
    ExecCall { id: format!("{}{SEALED_ID}", call.id), ..call }
}
