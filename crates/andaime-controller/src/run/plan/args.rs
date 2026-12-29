//! The tasks a planner hands in, as it writes them, each checked on its own.

use super::TASK_PRIORITIES;
use crate::run::RunCtx;
use crate::run::control::MAX_TITLE_CHARS;
use andaime_agent::Role;
use andaime_store::{LeaseMode, NewTask, TaskData, valid_entry};
use serde::Deserialize;

/// Most tasks one `add_tasks` call may add.
pub(super) const MAX_BATCH: usize = 64;
/// The longest description or contract of a task, in characters.
pub(super) const MAX_TEXT_CHARS: usize = 8000;
/// The longest done-test command, in characters.
pub(super) const MAX_COMMAND_CHARS: usize = 2000;
/// Most globs in a task's lease, and most dependencies of one task.
pub(super) const MAX_LIST: usize = 64;
/// The longest key, dependency or glob, in characters.
pub(super) const MAX_NAME_CHARS: usize = 256;

/// One task as the model writes it, or as the owner sends it from the panel.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct TaskArg {
    #[serde(default)]
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) cluster: String,
    #[serde(default)]
    pub(crate) priority: Option<String>,
    #[serde(default)]
    pub(crate) deps: Vec<String>,
    #[serde(default)]
    pub(crate) contract: String,
    #[serde(default)]
    pub(crate) done_test: String,
    #[serde(default, alias = "writes")]
    pub(crate) files: Vec<String>,
    #[serde(default)]
    pub(crate) reads: Vec<String>,
    #[serde(default)]
    pub(crate) exclusive: Vec<String>,
    /// None: follow the run's lease model (optimistic under `lease_model = "optimistic"`, else serial).
    #[serde(default)]
    pub(crate) lease_mode: Option<LeaseMode>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum ReplaceArg {
    One(String),
    Many(Vec<String>),
}

impl ReplaceArg {
    fn targets(&self) -> Vec<String> {
        match self {
            Self::One(id) => vec![id.clone()],
            Self::Many(ids) => ids.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct AddTasksArgs {
    pub(super) tasks: Vec<TaskArg>,
    /// The tasks this batch replaces (a split/reissue), by id: one id or an array of ids.
    #[serde(default)]
    pub(super) replaces: Option<ReplaceArg>,
}

/// The task ids a call replaces, trimmed, non-empty and unique in first-seen order.
pub(super) fn parse_targets(replaces: Option<&ReplaceArg>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arg) = replaces {
        for id in arg.targets() {
            let id = id.trim();
            if !id.is_empty() && !out.iter().any(|existing| existing == id) {
                out.push(id.to_owned());
            }
        }
    }
    out
}

impl TaskArg {
    /// Checks the fields that depend only on the argument text: title, bounded texts, list
    /// limits and glob validation. Every problem is named after `name`.
    pub(crate) fn check_fields(&self, name: &str, problems: &mut Vec<String>) {
        let title = self.title.trim();
        if title.is_empty() {
            problems.push(format!("{name}: `title` is empty"));
        }
        if title.chars().any(char::is_control) {
            problems.push(format!("{name}: `title` must be one line, without line breaks or control characters"));
        }
        let n = title.chars().count();
        if n > MAX_TITLE_CHARS {
            problems.push(format!(
                "{name}: `title` has {n} characters; keep it to {MAX_TITLE_CHARS} and put the rest in `description`"
            ));
        }
        for (field, text, max) in [
            ("description", &self.description, MAX_TEXT_CHARS),
            ("contract", &self.contract, MAX_TEXT_CHARS),
            ("done_test", &self.done_test, MAX_COMMAND_CHARS),
        ] {
            let n = text.chars().count();
            if n > max {
                problems.push(format!("{name}: `{field}` has {n} characters; keep it to {max}"));
            }
        }
        for (field, list) in
            [("files", &self.files), ("deps", &self.deps), ("reads", &self.reads), ("exclusive", &self.exclusive)]
        {
            if list.len() > MAX_LIST {
                problems.push(format!("{name}: `{field}` has {} entries; give at most {MAX_LIST}", list.len()));
            }
            if list.iter().any(|x| x.chars().count() > MAX_NAME_CHARS) {
                problems.push(format!("{name}: an entry of `{field}` is longer than {MAX_NAME_CHARS} characters"));
            }
        }
        for entry in &self.files {
            if entry.trim().starts_with("resource:") {
                problems.push(format!("{name}: `files` names paths; put shared resources in `exclusive` ({entry:?})"));
            } else if let Err(e) = valid_entry("files", entry) {
                problems.push(format!("{name}: {e}"));
            }
        }
        for entry in &self.reads {
            if let Err(e) = valid_entry("reads", entry) {
                problems.push(format!("{name}: {e}"));
            }
        }
        for entry in &self.exclusive {
            if let Err(e) = valid_entry("exclusive", entry) {
                problems.push(format!("{name}: {e}"));
            }
        }
    }

    /// Checks one task against the run's clusters and the limits, and returns it as the store
    /// takes it. What is wrong goes to `problems`, each named after `name`.
    pub(crate) fn check(self, ctx: &RunCtx, name: &str, created_by: &str, problems: &mut Vec<String>) -> NewTask {
        self.check_with_priority(ctx, name, created_by, None, problems)
    }

    /// [`TaskArg::check`] with a request-level default priority (Fill requests default to
    /// `improve`; every other caller keeps `normal`).
    pub(crate) fn check_with_priority(
        self,
        ctx: &RunCtx,
        name: &str,
        created_by: &str,
        default_priority: Option<&str>,
        problems: &mut Vec<String>,
    ) -> NewTask {
        let mut t = self;
        let only_reads = ctx.settings.only_reads();
        if only_reads {
            // Only the owner's checks run there.
            t.done_test.clear();
        }
        t.check_fields(name, problems);
        let title = t.title.trim();
        let role = ctx.settings.clusters.iter().find(|c| c.id == t.cluster).map(|c| c.role);
        let want = match t.kind.as_str() {
            "build" => Some(Role::Builder),
            "research" => Some(Role::Researcher),
            _ => {
                problems.push(format!("{name}: `kind` must be `build` or `research`, not {:?}", t.kind));
                None
            }
        };
        match (role, want) {
            (None, _) => {
                let ids: Vec<&str> = ctx.settings.clusters.iter().map(|c| c.id.as_str()).collect();
                let cluster: String = t.cluster.chars().take(MAX_NAME_CHARS).collect();
                problems.push(format!("{name}: there is no cluster {cluster:?}; the clusters are {}", ids.join(", ")));
            }
            (Some(have), Some(want)) if have != want => problems.push(format!(
                "{name}: cluster `{}` is a {} cluster, so it cannot take a {} task",
                t.cluster,
                have.label(),
                t.kind
            )),
            _ => {}
        }
        if t.kind == "build" {
            if t.done_test.trim().is_empty() && !only_reads {
                problems
                    .push(format!("{name}: a build task needs a `done_test`, a command that passes when it is done"));
            }
            if t.files.is_empty() {
                problems.push(format!("{name}: a build task needs `files`, the globs of the files it may change"));
            }
        }
        let lease_mode = t.lease_mode.unwrap_or(ctx.settings.lease_policy.mode());
        let priority = t.priority.unwrap_or_else(|| default_priority.unwrap_or("normal").to_owned());
        if !TASK_PRIORITIES.contains(&priority.as_str()) {
            problems.push(format!("{name}: `priority` must be one of {}", TASK_PRIORITIES.join(", ")));
        }
        NewTask {
            key: t.key,
            cluster: t.cluster,
            title: title.to_owned(),
            kind: t.kind,
            priority,
            deps: t.deps,
            data: TaskData {
                description: t.description,
                contract: t.contract,
                done_test: t.done_test,
                files: t.files,
                reads: t.reads,
                exclusive: t.exclusive,
                lease_mode,
                created_by: created_by.to_owned(),
                ..TaskData::default()
            },
        }
    }
}
