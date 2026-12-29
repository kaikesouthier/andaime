//! What the owner and the overseer told whoever was at a task.
//!
//! Seen live: the overseer gave four of a task's five points to another task and told the builder to leave them. The
//! auditor knew nothing of that, and sent the work back three times for the four. In 60 hours it had shared out work
//! that way 77 times.

use crate::run::RunCtx;
use crate::run::overseer::{OVERSEER_WROTE, OWNER_WROTE};
use andaime_store::{EventRow, StoreError, TaskRow, now_ms};

/// How old a message may be, and how many are read to find those about the task.
const READ_MS: i64 = 3 * 24 * 3_600_000;
const READ: u32 = 1_000;
/// How many of each are handed on, the newest, and how much of one, in characters.
const NAMED: usize = 3;
const CHARS: usize = 900;

/// The messages about `task`, the oldest first; empty where there are none.
pub(super) async fn told(ctx: &RunCtx, task: &TaskRow) -> Result<String, StoreError> {
    let since = now_ms() - READ_MS;
    let owner = ctx.store.events_titled("agent", since, OWNER_WROTE, READ).await?;
    let overseer = ctx.store.events_titled("overseer", since, OVERSEER_WROTE, READ).await?;
    let about = |e: &EventRow| names(&e.detail, &task.id);
    let lines = |who: &str, events: Vec<EventRow>| {
        let mut said: Vec<String> = events.iter().filter(|e| about(e)).take(NAMED).map(|e| line(who, e)).collect();
        said.reverse();
        said
    };
    Ok([lines("The overseer", overseer), lines("The owner", owner)].concat().join("\n"))
}

/// Whether `text` names the task `id`: T-114 is not in "T-1142".
fn names(text: &str, id: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').any(|word| word.trim_matches('-') == id)
}

fn line(who: &str, event: &EventRow) -> String {
    let words = event.detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = if words.chars().count() > CHARS { " …" } else { "" };
    format!("- {who}: {}{cut}", words.chars().take(CHARS).collect::<String>())
}

#[cfg(test)]
#[path = "told_tests.rs"]
mod tests;
