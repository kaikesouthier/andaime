//! Whether a batch of new tasks may be added: all that is wrong with it, said at once.

mod done_tests;
mod request;
mod twice;

use super::{AddTasks, PlanAdded};
use crate::run::RunCtx;
use crate::run::plan::args::{MAX_BATCH, MAX_NAME_CHARS, TaskArg};
use crate::run::plan::request::PlanRequest;
use crate::run::plan::titles::{bookkeeping_marker, only_rechecks};
use crate::run::plan::{TASK_PRIORITIES, as_written};
use andaime_store::{NewTask, TaskRow};
use std::collections::HashSet;

/// A task of the batch, and what it is called where something is wrong with it.
struct Named {
    name: String,
    task: NewTask,
}

impl AddTasks {
    /// Checks a batch: its size, its keys, each task as [`TaskArg::check`] does, its
    /// descriptions, duplicate canonical/token titles against open/merged tasks and within the
    /// batch, duplicate `done_test` targets + overlapping `files`, done-test validation and safe
    /// normalization (bare `python` -> `python3`, placeholder/no-test rejection,
    /// configured-check duplication and referenced-path lease coverage), and the active
    /// request's kind/quota rules. Every problem is listed at once; nothing is added if any
    /// fails. Returns the tasks and any normalization notes.
    pub(super) fn validate(
        ctx: &RunCtx,
        tasks: Vec<TaskArg>,
        replaces: &[String],
        existing: &[TaskRow],
        created_by: &str,
        request: Option<&PlanRequest>,
        added: &PlanAdded,
    ) -> Result<(Vec<NewTask>, Vec<String>), Vec<String>> {
        if let Some(why) = request.and_then(request::adds_nothing) {
            return Err(vec![why]);
        }
        let mut problems: Vec<String> = replaces_as_written(ctx, replaces, existing).into_iter().collect();
        if let Some(request) = request {
            problems.extend(request::wrong_replaces(request, replaces));
            problems.extend(request::too_many(request, tasks.len(), added));
        }
        problems.extend(wrong_size(tasks.len()));
        let priority = request.and_then(|r| r.default_priority.as_deref());
        let mut batch = read(ctx, tasks, (created_by, priority), &mut problems);
        let notes = done_tests::check(ctx, &mut batch, &mut problems);
        problems.extend(request.and_then(|request| request::too_urgent(request, &batch, added)));
        keep_urgency(&mut batch, replaces, existing);
        let open = twice::may_repeat(replaces, existing);
        problems.extend(twice::same_titles(&batch, &open));
        problems.extend(twice::same_tests(&batch, &open));
        if problems.is_empty() { Ok((batch.into_iter().map(|one| one.task).collect(), notes)) } else { Err(problems) }
    }
}

/// Makes each piece at least as urgent as the most urgent task the batch replaces: whoever waited for that one waits
/// for all of them.
///
/// Seen live: of an urgent piece about a goal only the first part stayed urgent. The other two waited hours behind
/// everything else, and the goal with them.
fn keep_urgency(batch: &mut [Named], replaces: &[String], existing: &[TaskRow]) {
    let place = |priority: &str| TASK_PRIORITIES.iter().position(|known| *known == priority);
    let replaced = existing.iter().filter(|t| replaces.contains(&t.id));
    let Some(least) = replaced.filter_map(|t| place(&t.priority)).min() else { return };
    let Some(urgent) = TASK_PRIORITIES.get(least) else { return };
    for one in batch.iter_mut().filter(|one| place(&one.task.priority) > Some(least)) {
        (*urgent).clone_into(&mut one.task.priority);
    }
}

/// The batch replaces tasks that only their owner changes.
fn replaces_as_written(ctx: &RunCtx, replaces: &[String], existing: &[TaskRow]) -> Option<String> {
    let stay = existing.iter().filter(|t| replaces.contains(&t.id) && as_written::stays(ctx, t));
    let stay: Vec<&str> = stay.map(|t| t.id.as_str()).collect();
    (!stay.is_empty()).then(|| as_written::told(&stay))
}

fn wrong_size(tasks: usize) -> Option<String> {
    match tasks {
        0 => Some("`tasks` is empty: add at least one task".to_owned()),
        n if n > MAX_BATCH => Some(format!("{n} tasks in one call; add at most {MAX_BATCH} per call")),
        _ => None,
    }
}

/// Reads each task by itself, as the store takes it.
fn read(
    ctx: &RunCtx,
    tasks: Vec<TaskArg>,
    (created_by, priority): (&str, Option<&str>),
    problems: &mut Vec<String>,
) -> Vec<Named> {
    let mut keys = HashSet::new();
    let mut batch = Vec::with_capacity(tasks.len());
    for (at, arg) in tasks.into_iter().enumerate() {
        let name = called(arg.key.trim(), at);
        problems.extend(wrong_key(&arg.key, &name, &mut keys));
        let undescribed = arg.description.trim().is_empty();
        let task = arg.check_with_priority(ctx, &name, created_by, priority, problems);
        if undescribed {
            problems.push(format!("{name}: `description` is empty; say concretely what to do and why"));
        }
        problems.extend(no_work(&task, &name));
        batch.push(Named { name, task });
    }
    batch
}

/// What the task at the place `at` with this `key` is called.
fn called(key: &str, at: usize) -> String {
    if key.is_empty() {
        format!("task {}", at + 1)
    } else {
        format!("task `{}`", key.chars().take(40).collect::<String>())
    }
}

/// `keys`: those of the tasks before it.
fn wrong_key(key: &str, name: &str, keys: &mut HashSet<String>) -> Option<String> {
    let bare = key.trim();
    if bare.is_empty() {
        Some(format!("{name}: `key` is empty; give every task a short unique key"))
    } else if bare.chars().count() > MAX_NAME_CHARS {
        Some(format!("{name}: `key` is longer than {MAX_NAME_CHARS} characters"))
    } else if !keys.insert(key.to_owned()) {
        Some(format!("{name}: the key is used twice in this call"))
    } else {
        None
    }
}

/// A task that brings the project nothing.
fn no_work(task: &NewTask, name: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(kind) = bookkeeping_marker(&task.title, &task.data.description) {
        problems.push(format!(
            "{name}: this is bookkeeping about other tasks ({kind}), not work on the project. Tasks must \
             deliver product behavior, real verification or a concrete goal requirement; replace, retire or \
             amend duplicate/superseded tasks directly instead of adding records, fragments or meta-audits"
        ));
    }
    if only_rechecks(&task.title, &task.data.files) {
        problems.push(format!(
            "{name}: it only looks whether the checks are clean, and the gate says that on every merge. Leave \
             it out, or plan the fix for what is not clean"
        ));
    }
    problems
}
