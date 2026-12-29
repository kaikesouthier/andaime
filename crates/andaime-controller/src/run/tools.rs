//! The controller tools of builders and researchers: `report`, `note`, `finish` and
//! `release_lease`.
//!
//! Each call carries a stable exec id, so one asked again after a restart does not act twice:
//! `note` adds a note once, `finish` commits with an exec id derived from its own and does not
//! enter the gate a second time.

mod closing;
mod commit;
mod finish;
mod finish_checks;
mod helpers;
mod newer;
mod notes;
mod ready;
#[cfg(test)]
mod testkit;
mod todo;
mod too_big;

pub(in crate::run) use self::closing::in_quotes;
pub(crate) use commit::{Committed, commit_id, commit_work, lay_beside};
pub use finish::FinishTool;
pub use helpers::SpawnHelper;
pub(crate) use notes::NOTE;
pub use notes::{NoteSearchTool, NoteTool};
pub use todo::TodoTool;

use super::host::WorkerLink;
use super::lease_tools::ReleaseLease;
use super::prove::tool::ProveTool;
use super::prove::write::TryTestTool;
use super::skills::ReadSkill;
use super::{Caller, ControllerTool, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{StoreError, TestCounts};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

/// The status block's fields, shared by `report` and `finish`.
fn status_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "summary": {"type": "string", "description": "The goal in one line"},
            "done": {"type": "string"},
            "next": {"type": "string"},
            "blockers": {"type": "string"},
            "confidence": {"type": "string", "enum": ["high", "medium", "low"]},
            "tests": {"type": "string", "description": "The done-test: `12 passed, 0 failed`"}
        },
        "required": ["summary", "done", "confidence", "tests"]
    })
}

/// The status block of a call: its object, or an object holding what was given.
fn status_of(args: &Value) -> Value {
    if args.is_object() { args.clone() } else { json!({"summary": args.to_string()}) }
}

/// Keeps what the caller tells of its work, with the task it is about: the store drops it when the agent begins another.
///
/// Seen live: the overseer read a builder's old report beside its new task, and told it to drop work that was not its
/// own. The builder had none of it, and the same went to several others every half hour.
async fn keep_status(ctx: &RunCtx, caller: &Caller, status: &Value) -> Result<(), StoreError> {
    let mut status = status.clone();
    if let (Some(status), Some(task)) = (status.as_object_mut(), &caller.task) {
        status.insert("task".into(), json!(task));
    }
    ctx.store.set_agent_data(&caller.agent, "status", &status).await
}

fn text<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Test counts in a line such as `12 passed, 1 failed`.
#[must_use]
pub fn parse_counts(line: &str) -> Option<TestCounts> {
    let words: Vec<&str> =
        line.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|w| !w.is_empty()).collect();
    let count = |label: &str| -> Option<u32> {
        words.windows(2).find(|w| w.get(1).is_some_and(|l| l.starts_with(label))).and_then(|w| w.first()?.parse().ok())
    };
    let (passed, failed) = (count("passed"), count("failed"));
    if passed.is_none() && failed.is_none() {
        return None;
    }
    Some(TestCounts { passed: passed.unwrap_or(0), failed: failed.unwrap_or(0) })
}

/// The tools builders and researchers get on top of the worker tools.
#[must_use]
pub fn agent_tools(link: Arc<dyn WorkerLink>) -> Vec<Arc<dyn ControllerTool>> {
    vec![
        Arc::new(ReportTool),
        Arc::new(NoteTool),
        Arc::new(NoteSearchTool),
        Arc::new(ReadSkill),
        Arc::new(TodoTool),
        Arc::new(ProveTool::new(Arc::clone(&link))),
        Arc::new(TryTestTool::new(Arc::clone(&link))),
        Arc::new(FinishTool { link }),
        Arc::new(ReleaseLease),
        Arc::new(SpawnHelper),
    ]
}

/// `report`: the agent's status block, stored on the agent and shown in the panel.
pub struct ReportTool;

#[async_trait]
impl ControllerTool for ReportTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "report".into(),
            description: "Tell those who watch the run how it goes, without finishing: when you learned something \
                          important or changed your plan."
                .into(),
            parameters: status_schema(),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        match keep_status(ctx, caller, &status_of(args)).await {
            Ok(()) => {
                ctx.emit(RunEvent::Agent { id: caller.agent.clone() });
                HostResult::ok("Status saved. Go on with your task.")
            }
            Err(e) => {
                tracing::warn!(agent = %caller.agent, error = %e, "could not store a status block");
                HostResult::error("Error: the status could not be saved; go on with your task.")
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) mod testgit;
