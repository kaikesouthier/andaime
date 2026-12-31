//! Calls on a worker through the agents' link, each with an end.

use crate::run::gate::{ExecCall, GateError, GateExec};
use crate::run::host::WorkerLink;
use crate::run::repo::REPO_TIMEOUT;
use crate::run::{Caller, RunCtx};
use crate::sandbox::{cannot_sandbox, sandboxes};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_store::NewExec;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The extra controller-side time over the budget before a preflight call is given up.
pub(super) const CALL_SLACK: Duration = Duration::from_secs(15);

/// Runs calls in a checkout of the machine's own through the agents' link, until a deadline.
pub(crate) struct LinkExec {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    agent: String,
    deadline: Instant,
}

impl LinkExec {
    pub(crate) fn new(
        ctx: &RunCtx,
        link: &Arc<dyn WorkerLink>,
        caller: &Caller,
        _worker: &str,
        deadline: Instant,
    ) -> Self {
        Self { ctx: ctx.clone(), link: Arc::clone(link), agent: caller.agent.clone(), deadline }
    }

    /// Whether the worker `worker` runs a gate checkout's commands in the checkout's own sandbox
    /// now. Read from the link on every call: a worker may reconnect with other capabilities, and
    /// a call may go to another worker than the one this exec was made for.
    fn runs_sandboxed(&self, worker: &str) -> bool {
        sandboxes(self.link.worker_caps(worker).as_ref())
    }
}

#[async_trait]
impl GateExec for LinkExec {
    fn workers(&self) -> Vec<String> {
        self.link.online()
    }

    fn sandboxed(&self, worker: &str, dir: &str) -> bool {
        let plan = self.ctx.settings.sandbox.as_ref().filter(|_| self.runs_sandboxed(worker));
        plan.is_some_and(|plan| matches!(plan.gate_sandbox(dir), Ok(Some(_))))
    }

    async fn asked_before(&self, call: &ExecCall) -> Option<serde_json::Value> {
        let row = self.ctx.store.exec(&call.id).await.ok()??;
        row.is_of((&call.worker, &call.tool, call.cwd.as_deref())).then_some(row.input)
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        let left = self.deadline.saturating_duration_since(Instant::now()).min(call.timeout);
        if left < Duration::from_secs(1) {
            return Err(GateError::Worker("the preflight ran out of time".to_owned()));
        }
        let sandbox = match (self.ctx.settings.sandbox.as_ref(), call.cwd.as_deref()) {
            (Some(plan), Some(dir)) if call.tool != "repo" => {
                let chosen = plan.gate_sandbox(dir).map_err(|e| GateError::Worker(e.to_string()))?;
                if chosen.is_some()
                    && let Some(caps) = self.link.worker_caps(&call.worker)
                    && !sandboxes(Some(&caps))
                {
                    return Err(GateError::Worker(cannot_sandbox(&call.worker, &caps.sandbox)));
                }
                chosen
            }
            _ => None,
        };
        let exec = NewExec {
            id: Some(call.id),
            worker_id: call.worker,
            tool: call.tool,
            input: call.input,
            cwd: call.cwd,
            timeout_secs: u32::try_from(left.as_secs()).unwrap_or(u32::MAX),
            requested_by: self.agent.clone(),
        };
        call_bounded(self.link.as_ref(), exec, sandbox, left.saturating_add(CALL_SLACK), cancel)
            .await
            .map_err(GateError::Worker)
    }
}

/// A bounded worker call: a link error or timeout returns the reason instead of failing the
/// finish, and a timed-out exec is abandoned on its worker.
pub(super) async fn call_bounded(
    link: &dyn WorkerLink,
    exec: NewExec,
    sandbox: Option<Sandbox>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ToolOutput, String> {
    let id = exec.id.clone().unwrap_or_default();
    match tokio::time::timeout(timeout, link.run(exec, sandbox, cancel)).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => {
            link.cancel_exec(&id).await;
            Err(format!("the worker call failed: {e}"))
        }
        Err(_) => {
            link.cancel_exec(&id).await;
            Err("the preflight ran out of time".to_owned())
        }
    }
}

pub(super) fn bounded_repo_secs(remaining: Duration) -> u32 {
    let max = u32::try_from(REPO_TIMEOUT.as_secs()).unwrap_or(u32::MAX);
    u32::try_from(remaining.as_secs()).unwrap_or(u32::MAX).clamp(1, max)
}
