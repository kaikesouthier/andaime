//! `note` and `note_search`: what agents tell one another.

use super::text;
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::NewNote;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

/// The longest note title and body kept, in characters.
const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 4000;

/// The name of the tool that leaves a note.
pub(crate) const NOTE: &str = "note";

/// `note`: a short fact in the shared memory, found again for later tasks.
pub struct NoteTool;

#[async_trait]
impl ControllerTool for NoteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NOTE.into(),
            description: "Leave a short fact for the agents of later tasks, who find it by its words: an API you \
                          defined, a decision, a pitfall. Give names, paths and what to do about it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "body": {"type": "string"}
                },
                "required": ["title", "body"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let (title, body) = (text(args, "title").trim(), text(args, "body").trim());
        if title.is_empty() || body.is_empty() {
            return HostResult::error("Error: a note needs a `title` and a `body`.");
        }
        // Whoever builds the outcome reads these notes, and never hears what its test asks.
        if let Some(id) = &caller.task
            && ctx.store.task(id).await.ok().flatten().is_some_and(|task| task.aside())
        {
            return HostResult::error(
                "Error: who writes a test leaves no notes, for the builders would read them. Say it in the summary of \
                 `finish`: the machine keeps it with the test.",
            );
        }
        let note = NewNote {
            run_id: ctx.run_id,
            agent_id: caller.agent.clone(),
            task_id: caller.task.clone(),
            title: title.chars().take(MAX_TITLE_CHARS).collect(),
            body: body.chars().take(MAX_BODY_CHARS).collect(),
        };
        match ctx.store.add_note(note).await {
            Ok(true) => HostResult::ok("Noted."),
            Ok(false) => HostResult::ok("Already noted."),
            Err(e) => {
                tracing::warn!(agent = %caller.agent, error = %e, "could not store a note");
                HostResult::error("Error: the note could not be stored; try again later.")
            }
        }
    }
}

/// `note_search`: find the shared notes other agents left for this run.
pub struct NoteSearchTool;

/// The longest query kept, the most results one search returns, and the body length shown per note.
const MAX_NOTE_QUERY_CHARS: usize = 200;
const MAX_NOTE_RESULTS: u32 = 10;
const MAX_NOTE_BODY_CHARS: usize = 1200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteSearchArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

pub(super) fn take_chars(text: &str, max: usize) -> (String, bool) {
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if i >= max {
            return (out, true);
        }
        out.push(c);
    }
    (out, false)
}

#[async_trait]
impl ControllerTool for NoteSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "note_search".into(),
            description: "Search the notes other agents left, before you work out what one of them may have \
                          written down. Without `query` you get the newest."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Words that must all appear"},
                    "limit": {"type": "integer", "description": format!("Default 5, at most {MAX_NOTE_RESULTS}")}
                }
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &RunCtx, _caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let args: NoteSearchArgs = match serde_json::from_value(args.clone()) {
            Ok(args) => args,
            Err(e) => return HostResult::error(format!("Error: invalid input: {e}")),
        };
        let limit = args.limit.unwrap_or(5);
        if !(1..=MAX_NOTE_RESULTS).contains(&limit) {
            return HostResult::error(format!("Error: limit must be between 1 and {MAX_NOTE_RESULTS}."));
        }
        let query: String = args.query.unwrap_or_default().trim().chars().take(MAX_NOTE_QUERY_CHARS).collect();
        match ctx.store.notes_matching(ctx.run_id, &query, limit).await {
            Ok(notes) if notes.is_empty() => HostResult::ok(if query.is_empty() {
                "No notes have been left for this run yet.".to_owned()
            } else {
                format!("No notes match `{query}`.")
            }),
            Ok(notes) => {
                let mut out = if query.is_empty() {
                    format!(
                        "Latest {}:",
                        if notes.len() == 1 { "note".to_owned() } else { format!("{} notes", notes.len()) }
                    )
                } else {
                    format!(
                        "Found {} for `{query}`:",
                        if notes.len() == 1 { "1 note".to_owned() } else { format!("{} notes", notes.len()) }
                    )
                };
                for note in notes {
                    out.push_str(&format!("\n\n## [{}] {}", note.id, note.title));
                    out.push_str(&format!("\nfrom {}", note.agent_id));
                    if let Some(task) = &note.task_id {
                        out.push_str(&format!(", task {task}"));
                    }
                    out.push('\n');
                    let (body, cut) = take_chars(note.body.trim(), MAX_NOTE_BODY_CHARS);
                    out.push_str(body.trim_end());
                    if cut {
                        out.push_str("\n[note cut; the rest is not shown]");
                    }
                }
                HostResult::ok(out)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not search the notes");
                HostResult::error("Error: the notes could not be searched; try again later.")
            }
        }
    }
}

#[cfg(test)]
#[path = "notes_tests.rs"]
mod tests;
