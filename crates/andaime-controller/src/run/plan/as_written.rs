//! What the owner handed in stays as it was written, where the project says so (`[project] as_written`): its
//! title, its text, its contract and its test, and no other task takes its place. Whoever steers may still mend
//! where it works, what it waits for and when it goes on. Seen live: pieces that a program of the owner's wrote
//! by the hundred were given tests in place of theirs that could never pass.

use super::request::PlanRequest;
use crate::run::RunCtx;
use crate::run::overseer::OWNER;
use andaime_store::{StoreError, TaskRow};
use std::fmt::Write as _;

/// Whether nobody but the owner changes the words and the test of `task`, or replaces it.
pub(crate) fn stays(ctx: &RunCtx, task: &TaskRow) -> bool {
    ctx.settings.gate.as_written && task.data.created_by == OWNER
}

/// What whoever steers hears about the tasks `ids`, for which it does.
pub(crate) fn told(ids: &[&str]) -> String {
    format!(
        "the owner handed in {} and keeps what is handed in as it was written: its title, description, contract and \
         `done_test` stay, and no other task replaces it. `amend_task` may still change `files`, `reads`, `exclusive`, \
         `deps` and `priority`, and requeue it. If its words or its test are wrong, change nothing: the owner has to \
         hear what is wrong and what shows it",
        ids.join(", ")
    )
}

/// Tells the planner of `request` which of the tasks it is to repair stay as they are.
pub(super) async fn remind(ctx: &RunCtx, request: &mut PlanRequest) -> Result<(), StoreError> {
    let mut stay = Vec::new();
    for id in request.replace_targets() {
        if ctx.store.task(&id).await?.is_some_and(|task| stays(ctx, &task)) {
            stay.push(id);
        }
    }
    if !stay.is_empty() {
        let ids: Vec<&str> = stay.iter().map(String::as_str).collect();
        let _ = write!(request.reason, "\n\nWhatever is said above: {}.", told(&ids));
    }
    Ok(())
}

#[cfg(test)]
#[path = "as_written_tests.rs"]
mod tests;
