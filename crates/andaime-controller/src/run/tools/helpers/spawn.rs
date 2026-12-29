//! A helper is added under the task its parent works on, or refused with all that is wrong with it.

use super::{SpawnHelperArgs, spawned_text};
use crate::run::plan::{TaskArg, normalize_title, store_failed};
use crate::run::{Caller, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_store::{LeaseMode, Level, NewEvent, NewTask, TaskData, TaskProblem, TaskRow, TaskState};

/// The parent's priority, never higher for a helper: `path` -> `path`, `improve` -> `improve`,
/// anything else -> `normal`.
fn helper_priority(parent: &str) -> &'static str {
    match parent {
        "path" => "path",
        "improve" => "improve",
        _ => "normal",
    }
}

/// A first call of the tool, by an agent that has a task. Its steps end it with the answer as their error.
pub(super) struct Spawn<'a> {
    pub(super) ctx: &'a RunCtx,
    pub(super) caller: &'a Caller,
    pub(super) task_id: &'a str,
    /// Under which key the store keeps that the helper was added.
    pub(super) marker: &'a str,
}

impl Spawn<'_> {
    pub(super) async fn add(&self, args: SpawnHelperArgs) -> Result<HostResult, HostResult> {
        let Self { ctx, caller, task_id, marker } = self;
        let parent = self.parent().await?;
        let problems = self.problems(&parent, &args).await?;
        if !problems.is_empty() {
            return Err(HostResult::error(format!(
                "Error: nothing was added. Fix these and call `spawn_helper` again:\n- {}",
                problems.join("\n- ")
            )));
        }
        let title = args.title.trim().to_owned();
        let task = self.helper(&parent, &title, args);
        match ctx.store.add_helper_task(ctx.run_id, task_id, &caller.agent, task, ctx.settings.helpers, marker).await {
            Ok(Ok(id)) => Ok(self.added(&parent, id, title).await),
            Ok(Err(problem)) => Ok(self.refused(&problem).await),
            Err(e) => Err(store_failed(&e)),
        }
    }

    /// The caller's task, which has to be running under it.
    async fn parent(&self) -> Result<TaskRow, HostResult> {
        let Self { ctx, caller, task_id, .. } = self;
        let not_running = || {
            HostResult::error(format!(
                "Error: task {task_id} is not running under you; helpers can only be added while you work on it."
            ))
        };
        let parent = match ctx.store.task(task_id).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => t,
            Ok(_) => return Err(not_running()),
            Err(e) => return Err(store_failed(&e)),
        };
        if parent.state != TaskState::Running || parent.owner.as_deref() != Some(caller.agent.as_str()) {
            return Err(not_running());
        }
        Ok(parent)
    }

    /// All that is wrong with the helper that `args` ask for.
    async fn problems(&self, parent: &TaskRow, args: &SpawnHelperArgs) -> Result<Vec<String>, HostResult> {
        let mut problems = wrong_arguments(parent, args);
        let existing = match self.ctx.store.tasks(self.ctx.run_id).await {
            Ok(t) => t,
            Err(e) => return Err(store_failed(&e)),
        };
        let norm = normalize_title(args.title.trim());
        if !norm.is_empty()
            && let Some(dup) = existing.iter().find(|t| {
                t.state != TaskState::Replaced && t.cluster == parent.cluster && normalize_title(&t.title) == norm
            })
        {
            problems.push(format!(
                "helper: title duplicates existing {} in cluster `{}`; skip it or use a distinct title",
                dup.id, parent.cluster
            ));
        }
        Ok(problems)
    }

    /// The task the helper gets.
    fn helper(&self, parent: &TaskRow, title: &str, args: SpawnHelperArgs) -> NewTask {
        NewTask {
            key: String::new(),
            cluster: parent.cluster.clone(),
            title: title.to_owned(),
            kind: "research".into(),
            priority: helper_priority(&parent.priority).into(),
            deps: Vec::new(),
            data: TaskData {
                description: args.description,
                done_test: String::new(),
                files: args.files,
                lease_mode: LeaseMode::Serial,
                created_by: self.caller.agent.clone(),
                parent: Some(self.task_id.to_owned()),
                spawn_depth: parent.data.spawn_depth.saturating_add(1),
                ..TaskData::default()
            },
        }
    }

    async fn added(&self, parent: &TaskRow, id: String, title: String) -> HostResult {
        let Self { ctx, caller, task_id, .. } = self;
        tracing::info!(
            agent = %caller.agent,
            parent = %task_id,
            helper = %id,
            cluster = %parent.cluster,
            "helper task added"
        );
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: (*task_id).to_owned(),
            title: format!("{task_id} delegated helper {id}"),
            detail: title.clone(),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a helper spawn failed");
        }
        ctx.emit(RunEvent::Task { id: id.clone() });
        ctx.emit(RunEvent::Plan);
        HostResult::ok(spawned_text(&id, &title))
    }

    /// The store does not take the helper: too many of them, or too deep.
    async fn refused(&self, problem: &TaskProblem) -> HostResult {
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: self.task_id.to_owned(),
            title: format!("{} helper refused", self.task_id),
            detail: problem.to_string(),
            link: "tasks",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a helper refusal failed");
        }
        HostResult::error(format!("Error: the helper was not added: {problem}. Fix it and call `spawn_helper` again."))
    }
}

/// What is wrong with `args` by themselves.
fn wrong_arguments(parent: &TaskRow, args: &SpawnHelperArgs) -> Vec<String> {
    let mut problems = Vec::new();
    let arg = TaskArg {
        key: String::new(),
        title: args.title.clone(),
        description: args.description.clone(),
        kind: args.kind.clone(),
        cluster: parent.cluster.clone(),
        priority: None,
        deps: Vec::new(),
        contract: String::new(),
        done_test: args.done_test.clone(),
        files: args.files.clone(),
        reads: Vec::new(),
        exclusive: Vec::new(),
        lease_mode: None,
    };
    arg.check_fields("helper", &mut problems);
    if args.description.trim().is_empty() {
        problems.push("helper: `description` is empty; say concretely what to find out and what to report".to_owned());
    }
    if args.kind != "research" {
        problems.push("helper: `kind` must be `research`: only research helpers can be delegated now".to_owned());
    }
    if !args.done_test.trim().is_empty() {
        problems.push(
            "helper: a helper does not take a `done_test`; leave it empty (research helpers only leave notes)"
                .to_owned(),
        );
    }
    problems
}
