//! `add_tasks`: a batch of new tasks is checked as a whole and added, or refused with every reason.

mod batch;
mod call;

use super::TASK_PRIORITIES;
use super::args::{AddTasksArgs, parse_targets};
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::TaskData;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;

/// Store meta prefix holding the tasks/ non-improve tasks already added in one session.
const PLAN_ADDED_KEY_PREFIX: &str = "plan_added.";

fn added_key(agent: &str, session: u32) -> String {
    format!("{PLAN_ADDED_KEY_PREFIX}{agent}.{session}")
}

/// Tasks and non-improve tasks already added in one plan session (for Fill quotas).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct PlanAdded {
    tasks: usize,
    non_improve: usize,
}

// ---- add_tasks ----------------------------------------------------------------------------------

/// `add_tasks`: the plan master adds a batch of tasks to the graph, or the pieces of a task it
/// splits. The store refuses unknown dependencies and cycles; the refusal goes back to the model
/// as an error it can fix.
pub struct AddTasks;

pub(super) fn lease_entries(data: &TaskData) -> Vec<String> {
    data.files.iter().chain(data.exclusive.iter()).cloned().collect()
}

/// What `add_tasks` answers: the ids by key, and the tasks they replace.
fn added(keys: &[String], ids: &[String], replaces: &[String], notes: &[String]) -> String {
    let pairs: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| match keys.get(i).filter(|k| !k.is_empty()) {
            Some(k) => format!("{k} = {id}"),
            None => id.clone(),
        })
        .collect();
    let mut content = format!("Added {} tasks: {}.", ids.len(), pairs.join(", "));
    if !replaces.is_empty() {
        let _ = write!(
            content,
            " They replace {}: it is retired, and the tasks that waited on it wait on them.",
            replaces.join(", ")
        );
    }
    for note in notes {
        let _ = write!(content, " Note: {note}.");
    }
    content
}

/// The answer to a call repeated after a restart: the first call's, from its marker (the ids
/// it added) and the call's own keys.
fn replayed(args: Option<&AddTasksArgs>, marker: &str) -> String {
    match serde_json::from_str::<Vec<String>>(marker) {
        Ok(ids) => {
            let keys: Vec<String> = args.map(|a| a.tasks.iter().map(|t| t.key.clone()).collect()).unwrap_or_default();
            let targets = parse_targets(args.and_then(|a| a.replaces.as_ref()));
            added(&keys, &ids, &targets, &[])
        }
        // A marker written before the ids were kept holds the answer itself.
        Err(_) => marker.to_owned(),
    }
}

#[async_trait]
impl ControllerTool for AddTasks {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "add_tasks".into(),
            description: "Add tasks to the task graph, all or none. Tasks in one call can depend on each other by \
                          `key`; tasks can also depend on existing tasks by id (such as T-004). Dependencies must \
                          not form a cycle. To split or reissue a task, add all of its pieces in one call with \
                          `replaces` (one id or a list), and give each piece every requirement of its part: whoever \
                          works on it also gets the replaced task's first description. `amend_task` repairs a task's \
                          packet in place. A build \
                          task's done_test must be a real test command that fails until the task is done (not bare \
                          `python`, `true`, `echo` or another placeholder) and its test files should \
                          be in `files` or `reads`."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key": {"type": "string", "description": "A short name, unique in this call, that other tasks in it depend on"},
                                "title": {"type": "string", "description": "One line, at most 120 characters"},
                                "description": {"type": "string", "description": "What to do and why, for the agent that takes it"},
                                "kind": {"type": "string", "enum": ["build", "research"]},
                                "cluster": {"type": "string", "description": "The cluster that does it"},
                                "priority": {"type": "string", "enum": TASK_PRIORITIES, "description": "path: others wait on it; improve: when nothing else waits. Default normal"},
                                "deps": {"type": "array", "items": {"type": "string"}, "description": "Keys in this call or existing task ids"},
                                "contract": {"type": "string", "description": "The functions, endpoints or files other tasks rely on"},
                                "done_test": {"type": "string", "description": "A real shell test command that fails now and passes when the task is done, scoped to the task (for example `python3 -m unittest tests.test_x`, `cargo test -p pkg test_name`, or a project test script). No bare `python`, `true`, `echo`, or placeholder commands"},
                                "files": {"type": "array", "items": {"type": "string"}, "description": "Write intent (alias `writes`): the globs of the files the task may change"},
                                "reads": {"type": "array", "items": {"type": "string"}, "description": "Files the task expects to read; advisory, never blocks other tasks"},
                                "exclusive": {"type": "array", "items": {"type": "string"}, "description": "Path globs or `resource:<name>` that must not run with any overlapping write, even in optimistic mode: migrations, lockfiles, generated files; exact resource names serialize"},
                                "lease_mode": {"type": "string", "enum": ["serial", "optimistic"], "description": "Leave unset to follow the run's lease model; `serial` keeps legacy exclusive file claims"}
                            },
                            "required": ["key", "title", "description", "kind", "cluster", "done_test", "files"]
                        }
                    },
                    "replaces": {
                        "oneOf": [
                            {"type": "string"},
                            {"type": "array", "items": {"type": "string"}}
                        ],
                        "description": "Only for a Split or Reissue request: the task id(s) this batch replaces (for example \"T-012\" or [\"T-012\", \"T-013\"]). Each is retired only when the batch is accepted; tasks that waited on them wait on all new tasks"
                    }
                },
                "required": ["tasks"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        call::add(ctx, caller, exec_id, args).await.unwrap_or_else(|refusal| refusal)
    }
}

#[cfg(test)]
#[path = "add_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "budget_tests.rs"]
mod budget_tests;
