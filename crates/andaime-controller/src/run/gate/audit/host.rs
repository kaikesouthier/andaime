//! Runs the calls of an audit, and counts what its model used.

use super::{AUDIT_TOOLS, LOOK, TOOL_TIMEOUT, WEB};
use crate::run::gate::{ExecCall, GateError, GateExec};
use crate::run::verdict::VerdictTool;
use crate::run::watch::FINISH;
use crate::run::{Caller, ControllerTool, Models, RunCtx, RunEvent};
use andaime_agent::{Activity, Bad, HostCall, HostResult, Journal, JournalError, Resolution, ToolHost};
use andaime_core::{ChatMessage, ToolOutput, Usage, UsageRole};
use andaime_store::AgentState;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A `look` gets this long, its build and its pictures included.
const LOOK_TIMEOUT: Duration = Duration::from_secs(420);

/// Runs the audit's tool calls: the read-only worker tools in the gate checkout, and
/// `verdict` here.
pub(super) struct AuditHost {
    pub(super) ctx: RunCtx,
    pub(super) exec: Arc<dyn GateExec>,
    pub(super) verdict: Arc<VerdictTool>,
    pub(super) worker: String,
    pub(super) cwd: String,
    pub(super) prefix: String,
    pub(super) can_look: bool,
    pub(super) web: bool,
    /// Cancelled when the worker can host the gate no longer: no call of this audit gets an answer
    /// from then on, and an auditor that is only told so goes on asking.
    pub(super) gone: CancellationToken,
    pub(super) caller: Caller,
}

#[async_trait]
impl ToolHost for AuditHost {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if call.name == "verdict" {
            return self.verdict.call(&self.ctx, &self.caller, &call.exec_id, call.args).await;
        }
        let look = self.can_look && call.name == LOOK;
        if !look && !(self.web && call.name == WEB) && !AUDIT_TOOLS.contains(&call.name) {
            return HostResult::error(format!("Error: `{}` is not a tool of the audit.", call.name));
        }
        if call.name == WEB {
            let read = tokio::select! {
                biased;
                () = call.cancel.cancelled() => Some(HostResult::error("Error: the call was cancelled.")),
                read = crate::reading::web_fetch(&self.ctx, &self.caller.agent, call.args) => read,
            };
            if let Some(read) = read {
                return read;
            }
        }
        let ask = ExecCall {
            worker: self.worker.clone(),
            id: format!("{}.{}", self.prefix, call.exec_id),
            tool: call.name.to_owned(),
            input: call.args.clone(),
            cwd: Some(self.cwd.clone()),
            timeout: if look { LOOK_TIMEOUT } else { TOOL_TIMEOUT },
        };
        let out = self.exec.exec(ask, call.cancel).await;
        if look && let Ok(out) = &out {
            self.verdict.looked(saw_a_page(out));
        }
        match out {
            Ok(out) => out.into(),
            Err(e @ GateError::WorkerGone(_)) => {
                self.gone.cancel();
                HostResult::error(format!("Error: the worker could not run it: {e}"))
            }
            Err(e) => HostResult::error(format!("Error: the worker could not run it: {e}")),
        }
    }
}

/// Whether a `look` showed at least one page.
pub(crate) fn saw_a_page(out: &ToolOutput) -> bool {
    !out.is_error && out.metadata.get("looked").and_then(serde_json::Value::as_bool) == Some(true)
}

/// Keeps nothing: an audit cut short by a restart is done again from the start. Usage still
/// counts against the budget.
pub(crate) struct AuditJournal {
    pub models: Arc<dyn Models>,
    /// The agent whose call waits for the answer.
    pub asker: Option<(RunCtx, String)>,
}

#[async_trait]
impl Journal for AuditJournal {
    async fn message(&self, _seq: u64, _message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        Ok(())
    }

    async fn checkpoint(&self, _first_kept: u64, _text: &str) -> Result<(), JournalError> {
        Ok(())
    }

    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution) {
        tracing::info!(bad = bad.len(), ?resolution, "bad audit turns");
    }

    async fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.models.usage(role, provider, model, key, usage);
    }

    async fn activity(&self, activity: Activity<'_>) {
        let Some((ctx, asker)) = &self.asker else { return };
        let doing = match activity {
            Activity::Queued => format!("{FINISH}: waits for the auditor"),
            Activity::Thinking { .. } | Activity::Tool { .. } => format!("{FINISH}: the auditor reads it"),
        };
        match ctx.store.set_agent_activity(asker, AgentState::Tool, &doing).await {
            Ok(()) => ctx.emit(RunEvent::Agent { id: asker.clone() }),
            Err(e) => tracing::warn!(agent = %asker, error = %e, "could not say what an agent waits for"),
        }
    }
}
