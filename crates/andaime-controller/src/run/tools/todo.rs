//! `todo`: an agent's own list, kept on its row.

use super::notes::take_chars;
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

/// `todo`: a bounded, task-scoped checklist stored on the agent row and shown in the panel.
pub struct TodoTool;

const MAX_TODO_ITEMS: usize = 40;
const MAX_TODO_TEXT_CHARS: usize = 200;
const MAX_TODO_TOTAL_CHARS: usize = 6000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoArgs {
    items: Vec<TodoItemArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoItemArg {
    text: String,
    #[serde(default)]
    done: bool,
}

#[async_trait]
impl ControllerTool for TodoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo".into(),
            description: "Write your checklist for a task of several steps, and keep it up to date. Each call \
                          replaces it, so send all of it, in one reply with your next step."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": {"type": "string", "description": "At most 200 characters"},
                                "done": {"type": "boolean"}
                            },
                            "required": ["text"]
                        }
                    }
                },
                "required": ["items"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let args: TodoArgs = match serde_json::from_value(args.clone()) {
            Ok(args) => args,
            Err(e) => return HostResult::error(format!("Error: invalid input: {e}")),
        };
        if args.items.len() > MAX_TODO_ITEMS {
            return HostResult::error(format!("Error: the checklist has more than {MAX_TODO_ITEMS} items."));
        }
        let mut clean = Vec::with_capacity(args.items.len());
        let mut total = 0usize;
        for (i, item) in args.items.iter().enumerate() {
            let text = item.text.trim();
            let n = i + 1;
            if text.is_empty() {
                return HostResult::error(format!("Error: item {n} is empty."));
            }
            let (text, cut) = take_chars(text, MAX_TODO_TEXT_CHARS);
            if cut {
                return HostResult::error(format!("Error: item {n} is longer than {MAX_TODO_TEXT_CHARS} characters."));
            }
            total = total.saturating_add(text.chars().count());
            if total > MAX_TODO_TOTAL_CHARS {
                return HostResult::error(format!(
                    "Error: the checklist is longer than {MAX_TODO_TOTAL_CHARS} characters in all; shorten it."
                ));
            }
            clean.push(json!({"text": text, "done": item.done}));
        }
        let done = args.items.iter().filter(|item| item.done).count();
        let total_items = args.items.len();
        let stored = json!({"items": clean});
        if let Err(e) = ctx.store.set_agent_data(&caller.agent, "todo", &stored).await {
            tracing::warn!(agent = %caller.agent, error = %e, "could not store a todo list");
            return HostResult::error("Error: the checklist could not be saved; try again later.");
        }
        if total_items == 0 {
            return HostResult::ok("Checklist cleared.");
        }
        let mut out = format!("Checklist saved ({done} of {total_items} done):");
        for (i, item) in args.items.iter().enumerate() {
            out.push_str(&format!("\n{} {}. {}", if item.done { "[x]" } else { "[ ]" }, i + 1, item.text.trim()));
        }
        HostResult::ok(out)
    }
}

#[cfg(test)]
#[path = "todo_tests.rs"]
mod tests;
