//! Whether the done-test of each task of a batch says something about that task.

use super::Named;
use crate::run::RunCtx;
use crate::run::plan::commands::{configured_command_match, out_of_reach};
use andaime_store::{TaskData, check_done_test};

/// Done-test validation and safe normalization for every task that carries a command. Returns what was
/// normalized.
pub(super) fn check(ctx: &RunCtx, batch: &mut [Named], problems: &mut Vec<String>) -> Vec<String> {
    let mut notes = Vec::new();
    for Named { name, task } in batch {
        if task.data.done_test.trim().is_empty() {
            continue;
        }
        let check = check_done_test(&task.kind, &task.data.done_test);
        if let Some(from) = &check.normalized_from {
            notes.push(format!("{name}: normalized `done_test` from `{from}` to `{}`", check.command));
            task.data.done_test.clone_from(&check.command);
        }
        let mut wrong = check.problems;
        if wrong.is_empty() && task.kind == "build" {
            wrong = not_its_own(ctx, &task.data);
        }
        problems.extend(wrong.iter().map(|p| format!("{name}: {p}")));
    }
    notes
}

/// The command is not this task's test, or looks at files that the task does not name.
fn not_its_own(ctx: &RunCtx, data: &TaskData) -> Vec<String> {
    let repeated = configured_command_match(ctx, &data.done_test).map(|what| {
        format!("its `done_test` repeats {what}; the gate already runs it, so give a task-scoped test command")
    });
    repeated.into_iter().chain(out_of_reach(&data.done_test, [&data.files, &data.reads, &data.exclusive])).collect()
}
