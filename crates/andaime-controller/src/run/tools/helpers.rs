//! `spawn_helper`: an agent gives a part of its task to another one.

mod spawn;

use crate::run::plan::store_failed;
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use spawn::Spawn;

/// `spawn_helper`: delegate one independent research slice to another agent as a child task.
pub struct SpawnHelper;

/// The arguments of `spawn_helper`. `deny_unknown_fields` makes deps, replaces, cluster and
/// priority parse errors, so those rules are visible to the model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnHelperArgs {
    title: String,
    description: String,
    kind: String,
    #[serde(default)]
    done_test: String,
    #[serde(default)]
    files: Vec<String>,
}

/// What `spawn_helper` answers when it adds (or already added) a helper.
fn spawned_text(id: &str, title: &str) -> String {
    format!(
        "Helper {id} started: \"{title}\". It runs as an ordinary research task in your cluster. Keep working; the \
         machine messages you when it finishes, and `finish` waits until every helper has merged."
    )
}

/// The answer to a `spawn_helper` call repeated after a restart, from its marker (the JSON id
/// list it wrote) and the call's title. A marker in another shape holds the answer itself.
fn helper_replayed(marker: &str, args: Option<&SpawnHelperArgs>) -> HostResult {
    match serde_json::from_str::<Vec<String>>(marker) {
        Ok(ids) => match ids.into_iter().next().filter(|id| !id.is_empty()) {
            Some(id) => {
                let title = args.map(|a| a.title.trim()).unwrap_or_default();
                HostResult::ok(spawned_text(&id, title))
            }
            None => HostResult::error("Error: the helper marker is empty; nothing was added."),
        },
        Err(_) if !marker.trim().is_empty() => HostResult::ok(marker.to_owned()),
        Err(_) => HostResult::error("Error: the helper marker is empty; nothing was added."),
    }
}

#[async_trait]
impl ControllerTool for SpawnHelper {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn_helper".into(),
            description: "Give another agent a question to research while you go on; its answer comes as a message. \
                          You cannot finish before it does, so ask only what you need and cannot find out within \
                          your task."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "At most 120 characters"},
                    "description": {"type": "string", "description": "Exactly what to find out and report"},
                    "kind": {"type": "string", "enum": ["research"]},
                    "files": {"type": "array", "items": {"type": "string"}, "description": "Globs it may write, none of yours"}
                },
                "required": ["title", "description", "kind"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        if !ctx.settings.helpers.enabled {
            return HostResult::error("Error: helper tasks are off for this run (project.helper_tasks = false).");
        }
        let Some(task_id) = caller.task.as_deref() else {
            return HostResult::error("Error: you have no task to delegate from.");
        };
        if !matches!(caller.role, andaime_agent::Role::Builder | andaime_agent::Role::Researcher) {
            return HostResult::error("Error: only builder and researcher agents can spawn helpers.");
        }
        let marker = format!("exec:{exec_id}");
        let parsed: Result<SpawnHelperArgs, _> = serde_json::from_value(args.clone());
        match ctx.store.meta(&marker).await {
            Ok(Some(done)) => return helper_replayed(&done, parsed.as_ref().ok()),
            Ok(None) => {}
            Err(e) => return store_failed(&e),
        }
        let parsed = match parsed {
            Ok(a) => a,
            Err(e) => return HostResult::error(format!("Error: the arguments do not fit spawn_helper: {e}")),
        };
        let spawn = Spawn { ctx, caller, task_id, marker: &marker };
        match spawn.add(parsed).await {
            Ok(answer) | Err(answer) => answer,
        }
    }
}

#[cfg(test)]
#[path = "helpers_tests.rs"]
mod tests;
