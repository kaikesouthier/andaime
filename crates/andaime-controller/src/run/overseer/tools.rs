//! The overseer's tools: schemas and dispatch through the controller and the store.

mod acts;
mod agents;
mod ask;
mod finish;
mod flag;
mod plan;
mod repair;
mod spec;
#[cfg(test)]
mod testkit;

pub(super) use acts::acts_lines;
pub use ask::answer_line;
pub(in crate::run) use ask::ask_owner;

use super::Overseer;
use crate::run::lease_tools::{NarrowLease, ReleaseLease};
use crate::run::plan::RetireTask;
use crate::run::{Caller, ControllerTool, RunCtx, RunSettings};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{StoreError, TaskRow};
use ask::withdraw_question;
use async_trait::async_trait;
use finish::finish_run;
use flag::flag_owner;
use plan::set_priority;
use serde_json::Value;
use std::sync::Arc;

/// The newest of its flags that tell whether a question on the desk came from the overseer.
const FLAGS_READ: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Pause,
    Resume,
    Message,
    Replan,
    Split,
    Reissue,
    Priority,
    Phase,
    /// A question on the owner's desk, on an owner's matter only.
    Ask,
    /// A question that the run has answered since goes off the desk.
    Withdraw,
    Flag,
    Finish,
    /// Only for a project without a done-test.
    FinishRun,
}

const ACTS: [Act; 13] = [
    Act::Pause,
    Act::Resume,
    Act::Message,
    Act::Replan,
    Act::Split,
    Act::Reissue,
    Act::Priority,
    Act::Phase,
    Act::Ask,
    Act::Withdraw,
    Act::Flag,
    Act::Finish,
    Act::FinishRun,
];

/// Whether the overseer ends the run itself: only when the project has no done-test, since a
/// done-test that passes on main ends it otherwise.
pub(super) fn offers_finish_run(settings: &RunSettings) -> bool {
    settings.done_test.as_deref().is_none_or(|t| t.trim().is_empty())
}

/// The overseer's tools, always in the same order (the request's tools are part of the cached
/// prefix): `finish_run` last, for a project without a done-test.
pub(super) fn tools(overseer: &Overseer, settings: &RunSettings) -> Vec<Arc<dyn ControllerTool>> {
    let shared = Arc::new(overseer.clone());
    let mut tools: Vec<Arc<dyn ControllerTool>> = ACTS
        .iter()
        .filter(|&&act| act != Act::FinishRun)
        .map(|&act| Arc::new(OverseerTool { act, shared: Arc::clone(&shared) }) as Arc<dyn ControllerTool>)
        .collect();
    tools.push(Arc::new(NarrowLease));
    tools.push(Arc::new(ReleaseLease));
    tools.push(Arc::new(RetireTask::new(overseer.live.clone())));
    if offers_finish_run(settings) {
        let act = Act::FinishRun;
        tools.push(Arc::new(OverseerTool { act, shared }));
    }
    tools
}

struct OverseerTool {
    act: Act,
    shared: Arc<Overseer>,
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, HostResult> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostResult::error(format!("Error: `{key}` is missing; it must be a non-empty string.")))
}

fn failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "an overseer tool's store call failed");
    HostResult::error("Error: the controller could not do this now; try again.")
}

impl OverseerTool {
    async fn task(ctx: &RunCtx, args: &Value) -> Result<TaskRow, HostResult> {
        let id = arg(args, "task")?;
        match ctx.store.task(id).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => Ok(t),
            Ok(_) => Err(HostResult::error(format!("Error: there is no task `{id}` in this run."))),
            Err(e) => Err(failed(&e)),
        }
    }

    async fn run(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        match self.act {
            Act::Pause => self.pause(ctx, args).await,
            Act::Resume => self.resume(ctx, args).await,
            Act::Message => self.message(ctx, args).await,
            Act::Replan => self.replan(ctx, args).await,
            Act::Split => self.repair(ctx, args, true).await,
            Act::Reissue => self.repair(ctx, args, false).await,
            Act::Priority => set_priority(ctx, args).await,
            Act::Phase => self.set_phase(ctx, args).await,
            Act::Ask => ask_owner(ctx, args).await,
            Act::Withdraw => withdraw_question(ctx, args).await,
            Act::Flag => flag_owner(ctx, args).await,
            Act::Finish => finish_review(ctx, args).await,
            Act::FinishRun => finish_run(ctx, args).await,
        }
    }
}

/// `finish_review`.
async fn finish_review(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let summary = arg(args, "summary")?;
    ctx.store.add_review(ctx.run_id, summary).await.map_err(|e| failed(&e))?;
    Ok(HostResult::ending("Review recorded."))
}

#[async_trait]
impl ControllerTool for OverseerTool {
    fn spec(&self) -> ToolSpec {
        self.act.spec()
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        tracing::info!(agent = %caller.agent, act = ?self.act, "overseer tool");
        self.run(ctx, args).await.unwrap_or_else(|e| e)
    }
}

#[cfg(test)]
mod tests;
