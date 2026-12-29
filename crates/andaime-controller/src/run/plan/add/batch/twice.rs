//! Whether a batch asks for the same work twice, or for what the plan has already.

use super::Named;
use crate::run::plan::add::lease_entries;
use crate::run::plan::commands::{command_key, test_targets};
use crate::run::plan::titles::title_duplicate;
use andaime_store::{NewTask, TaskData, TaskRow, TaskState, leases_overlap};

/// The tasks that the batch may not repeat.
///
/// The tasks a split/reissue replaces are retired in the same write, so they do not block
/// their replacement; replaced tasks are gone for good. If any named task cannot be
/// replaced, leave that refusal to the store instead of masking it with duplicate
/// problems about the pieces a previous split already added.
pub(super) fn may_repeat<'a>(replaces: &[String], existing: &'a [TaskRow]) -> Vec<&'a TaskRow> {
    let stands =
        |t: &TaskRow| matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::Merged | TaskState::Replaced);
    let unresolved = |id: &String| existing.iter().find(|t| t.id == *id).is_none_or(stands);
    if replaces.iter().any(unresolved) {
        return Vec::new();
    }
    existing.iter().filter(|t| t.state != TaskState::Replaced && !replaces.contains(&t.id)).collect()
}

pub(super) fn same_titles(batch: &[Named], open: &[&TaskRow]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen: Vec<&Named> = Vec::new();
    for one in batch {
        let Named { name, task } = one;
        let same = |cluster: &str, title: &str| cluster == task.cluster && title_duplicate(title, &task.title);
        if let Some(first) = seen.iter().find(|s| same(&s.task.cluster, &s.task.title)) {
            problems.push(format!(
                "{name}: its title duplicates {} in this call for cluster `{}`; skip it or give it a \
                 distinct title",
                first.name, task.cluster
            ));
        } else {
            seen.push(one);
        }
        let dups: Vec<&str> = open.iter().filter(|t| same(&t.cluster, &t.title)).map(|t| t.id.as_str()).collect();
        if !dups.is_empty() {
            problems.push(format!(
                "{name}: title duplicates existing {} in cluster `{}`; skip it or use a distinct title",
                dups.join(", "),
                task.cluster
            ));
        }
    }
    problems
}

/// Same `done_test` (or overlapping test targets) and overlapping files in the same
/// cluster catch re-worded lint/test cleanup duplicates; a dependency between the two
/// makes sequential work legitimate.
pub(super) fn same_tests(batch: &[Named], open: &[&TaskRow]) -> Vec<String> {
    let mut problems = Vec::new();
    for (at, Named { name, task }) in batch.iter().enumerate() {
        let Some(work) = Work::of(task) else { continue };
        if let Some(t) = open.iter().find(|t| work.repeats_existing(t)) {
            problems.push(format!(
                "{name}: its `done_test` and `files` duplicate existing {} (state {}, cluster `{}`, files {:?}); \
                 skip it, change the files or done_test, or add a dependency on {} so it waits",
                t.id, t.state, t.cluster, t.data.files, t.id
            ));
        }
        if let Some(prev) = batch.iter().take(at).find(|prev| work.repeats_new(&prev.task)) {
            problems.push(format!(
                "{name}: its `done_test` and `files` duplicate {} in this call; skip it, change the \
                 files or done_test, or add a dependency",
                prev.name
            ));
        }
    }
    problems
}

/// A build task with a done-test: what it tests, and which files it takes.
struct Work<'a> {
    task: &'a NewTask,
    command: String,
    targets: Vec<String>,
    entries: Vec<String>,
}

impl<'a> Work<'a> {
    fn of(task: &'a NewTask) -> Option<Self> {
        let command = command_key(&task.data.done_test);
        if task.kind != "build" || command.is_empty() {
            return None;
        }
        Some(Self { task, command, targets: test_targets(&task.data.done_test), entries: lease_entries(&task.data) })
    }

    fn repeats_existing(&self, other: &TaskRow) -> bool {
        other.state.is_open()
            && other.cluster == self.task.cluster
            && self.repeats(&other.data)
            && !waits_on(self.task, &other.id)
    }

    fn repeats_new(&self, other: &NewTask) -> bool {
        let (key, own) = (other.key.trim(), self.task.key.trim());
        other.kind == "build"
            && other.cluster == self.task.cluster
            && self.repeats(&other.data)
            && !(key.is_empty() || key == own || waits_on(self.task, key) || waits_on(other, own))
    }

    fn repeats(&self, other: &TaskData) -> bool {
        self.same_test(other) && leases_overlap(&self.entries, &lease_entries(other))
    }

    fn same_test(&self, other: &TaskData) -> bool {
        if command_key(&other.done_test) == self.command {
            return true;
        }
        let targets = test_targets(&other.done_test);
        self.targets.iter().any(|t| targets.contains(t))
    }
}

fn waits_on(task: &NewTask, on: &str) -> bool {
    task.deps.iter().any(|d| d.trim() == on)
}
