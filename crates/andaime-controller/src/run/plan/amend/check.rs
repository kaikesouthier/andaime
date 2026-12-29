//! Whether an amendment may be made: all that is wrong with it, said at once.

use super::AmendArgs;
use crate::run::RunCtx;
use crate::run::control::MAX_TITLE_CHARS;
use crate::run::plan::args::{MAX_COMMAND_CHARS, MAX_LIST, MAX_NAME_CHARS, MAX_TEXT_CHARS};
use crate::run::plan::commands::{TestNeed, configured_command_match, missing_tests, out_of_reach, written};
use crate::run::plan::{TASK_PRIORITIES, store_failed};
use andaime_agent::HostResult;
use andaime_store::{TaskRow, check_done_test, valid_entry};

/// The done-test that an amendment sets.
#[derive(Default)]
pub(super) struct DoneTest {
    /// `None`: it stays as it is.
    pub(super) command: Option<String>,
    /// What was changed in it for it to run.
    pub(super) normalized: Option<String>,
}

/// Checks each field by itself, and then, if nothing is wrong with one, whether the done-test fits the task as it
/// will be. `Err`: what the planner is told.
pub(super) async fn check(ctx: &RunCtx, args: &AmendArgs, task: &TaskRow) -> Result<DoneTest, HostResult> {
    let mut problems = wrong_words(args, task);
    problems.extend(wrong_lists(args));
    problems.extend(wrong_priority(args.priority.as_deref()));
    let given = args.done_test.as_deref().filter(|_| !ctx.settings.only_reads());
    let done_test = given.map(|given| normalized(given, &task.kind, &mut problems)).unwrap_or_default();
    if problems.is_empty() && task.kind == "build" {
        let packet = Packet::of(args, task, done_test.command.as_deref());
        problems = packet.not_its_own(ctx);
        if problems.is_empty() {
            problems = packet.lacks_tests(ctx).await?;
        }
    }
    if problems.is_empty() {
        return Ok(done_test);
    }
    Err(HostResult::error(format!(
        "Error: the task was not amended. Fix these and call `amend_task` again:\n- {}",
        problems.join("\n- ")
    )))
}

fn wrong_words(args: &AmendArgs, task: &TaskRow) -> Vec<String> {
    let mut problems = args.title.as_deref().map(wrong_title).unwrap_or_default();
    let texts = [
        ("description", &args.description, MAX_TEXT_CHARS),
        ("contract", &args.contract, MAX_TEXT_CHARS),
        ("done_test", &args.done_test, MAX_COMMAND_CHARS),
    ];
    for (field, text, most) in texts {
        let chars = text.as_deref().unwrap_or_default().chars().count();
        if chars > most {
            problems.push(format!("`{field}` has {chars} characters; keep it to {most}"));
        }
    }
    if task.kind == "build" && args.done_test.as_deref().is_some_and(|test| test.trim().is_empty()) {
        problems.push("a build task needs a non-empty `done_test`".to_owned());
    }
    problems
}

fn wrong_title(title: &str) -> Vec<String> {
    let title = title.trim();
    let mut problems = Vec::new();
    if title.is_empty() {
        problems.push("`title` is empty".to_owned());
    }
    if title.chars().any(char::is_control) {
        problems.push("`title` must be one line, without line breaks or control characters".to_owned());
    }
    let chars = title.chars().count();
    if chars > MAX_TITLE_CHARS {
        problems.push(format!("`title` has {chars} characters; keep it to {MAX_TITLE_CHARS}"));
    }
    problems
}

fn wrong_lists(args: &AmendArgs) -> Vec<String> {
    let lists = [("files", &args.files), ("reads", &args.reads), ("exclusive", &args.exclusive), ("deps", &args.deps)];
    lists.into_iter().flat_map(|(field, list)| wrong_list(field, list.as_deref().unwrap_or_default())).collect()
}

fn wrong_list(field: &str, list: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    if list.len() > MAX_LIST {
        problems.push(format!("`{field}` has {} entries; give at most {MAX_LIST}", list.len()));
    }
    if list.iter().any(|x| x.chars().count() > MAX_NAME_CHARS) {
        problems.push(format!("an entry of `{field}` is longer than {MAX_NAME_CHARS} characters"));
    }
    if field != "deps" {
        problems.extend(list.iter().filter_map(|entry| wrong_entry(field, entry)));
    }
    problems
}

fn wrong_entry(field: &str, entry: &str) -> Option<String> {
    if field == "files" && entry.trim().starts_with("resource:") {
        return Some(format!("`files` names paths; put shared resources in `exclusive` ({entry:?})"));
    }
    valid_entry(field, entry).err()
}

fn wrong_priority(priority: Option<&str>) -> Option<String> {
    let wrong = priority.is_some_and(|priority| !TASK_PRIORITIES.contains(&priority));
    wrong.then(|| format!("`priority` must be one of {}", TASK_PRIORITIES.join(", ")))
}

/// The done-test `given` for a task of this `kind`, in a form that the workers can run.
fn normalized(given: &str, kind: &str, problems: &mut Vec<String>) -> DoneTest {
    if given.trim().is_empty() {
        return DoneTest { command: Some(given.to_owned()), normalized: None };
    }
    let check = check_done_test(kind, given);
    problems.extend(check.problems);
    let normalized =
        check.normalized_from.map(|from| format!("normalized `done_test` from `{from}` to `{}`", check.command));
    DoneTest { command: Some(check.command), normalized }
}

/// A build task as it will be: what the amendment sets, and the rest as it is.
struct Packet<'a> {
    done_test: &'a str,
    files: &'a [String],
    reads: &'a [String],
    exclusive: &'a [String],
    deps: &'a [String],
}

impl<'a> Packet<'a> {
    fn of(args: &'a AmendArgs, task: &'a TaskRow, done_test: Option<&'a str>) -> Self {
        let data = &task.data;
        Self {
            done_test: done_test.unwrap_or(&data.done_test),
            files: args.files.as_ref().unwrap_or(&data.files),
            reads: args.reads.as_ref().unwrap_or(&data.reads),
            exclusive: args.exclusive.as_ref().unwrap_or(&data.exclusive),
            deps: args.deps.as_ref().unwrap_or(&task.deps),
        }
    }

    /// The command is not this task's test, or looks at files that the task does not name.
    fn not_its_own(&self, ctx: &RunCtx) -> Vec<String> {
        if self.done_test.trim().is_empty() {
            return Vec::new();
        }
        let repeated = configured_command_match(ctx, self.done_test).map(|what| {
            format!("`done_test` repeats {what}; the gate already runs it, so give a task-scoped test command")
        });
        let outside = out_of_reach(self.done_test, [self.files, self.reads, self.exclusive]);
        repeated.into_iter().chain(outside).collect()
    }

    /// The test's files are neither on main, nor this task's to write, nor made by a task it depends on.
    async fn lacks_tests(&self, ctx: &RunCtx) -> Result<Vec<String>, HostResult> {
        let mut deps_files = Vec::new();
        for dep in self.deps {
            let found = ctx.store.task(dep).await.map_err(|e| store_failed(&e))?;
            deps_files.extend(found.iter().flat_map(|t| written(&t.data.files, &t.data.exclusive)));
        }
        let files = written(self.files, self.exclusive);
        let need = TestNeed { label: String::new(), done_test: self.done_test, files, deps_files };
        Ok(missing_tests(ctx, &[need]).await)
    }
}
