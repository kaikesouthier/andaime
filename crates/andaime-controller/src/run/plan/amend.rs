//! `amend_task`: a planner mends a task that stands still.

mod check;

use super::request::{PlanKind, PlanRequest, request_key};
use super::{TASK_PRIORITIES, as_written, store_failed};
use crate::run::{Caller, ControllerTool, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{AmendProblem, Level, NewEvent, TaskAmend, TaskRow, TaskState};
use async_trait::async_trait;
use check::DoneTest;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;

/// `amend_task`: repair a task's packet in place (without replacing it or adding rows).
pub struct AmendTask;

#[derive(Debug, Default, Deserialize)]
struct AmendArgs {
    task: String,
    /// Compare-and-set on the task's `lease_rev`; defaults to the revision read now.
    #[serde(default)]
    lease_rev: Option<u64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    contract: Option<String>,
    #[serde(default)]
    done_test: Option<String>,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    reads: Option<Vec<String>>,
    #[serde(default)]
    exclusive: Option<Vec<String>>,
    #[serde(default)]
    deps: Option<Vec<String>>,
    #[serde(default)]
    priority: Option<String>,
    /// Not said: a paused task goes on, for nobody works on it before.
    #[serde(default)]
    requeue: Option<bool>,
    #[serde(default)]
    reset_send_backs: bool,
    #[serde(default)]
    clear_failure: bool,
}

fn amend_error(problem: &AmendProblem) -> HostResult {
    HostResult::error(format!("Error: the task was not amended: {problem}. Nothing was written."))
}

#[async_trait]
impl ControllerTool for AmendTask {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "amend_task".into(),
            description: "Repair a non-running task's packet in place: fix done_test/files/reads/exclusive/deps/\
                          description/contract/priority and reset its failure counters. A paused task goes back to \
                          work with it. Allowed for ready, waiting, sent-back and paused tasks; never for running, \
                          gated, merged or replaced tasks. Done-test validation applies (no bare `python`, \
                          placeholders)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "The task id, such as T-012"},
                    "lease_rev": {"type": "integer", "description": "Optional compare-and-set revision from the task line; defaults to the current one"},
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "contract": {"type": "string"},
                    "done_test": {"type": "string", "description": "A real test command, scoped to the task; no bare `python`, `true`, `echo` or placeholders"},
                    "files": {"type": "array", "items": {"type": "string"}, "description": "Replacement write globs (a build task must keep at least one)"},
                    "reads": {"type": "array", "items": {"type": "string"}},
                    "exclusive": {"type": "array", "items": {"type": "string"}},
                    "deps": {"type": "array", "items": {"type": "string"}, "description": "Replacement dependency ids"},
                    "priority": {"type": "string", "enum": TASK_PRIORITIES},
                    "requeue": {"type": "boolean", "description": "Move the task back to ready (or waiting if dependencies are open), resetting its failure state and send-back counters. A paused task is moved unless this is false: then nobody works on it"},
                    "reset_send_backs": {"type": "boolean"},
                    "clear_failure": {"type": "boolean"}
                },
                "required": ["task"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        match serde_json::from_value(args.clone()) {
            Ok(args) => amend(ctx, caller, args).await.unwrap_or_else(|refusal| refusal),
            Err(e) => HostResult::error(format!("Error: the arguments do not fit amend_task: {e}")),
        }
    }
}

/// Amends the task that `args` name. `Err`: nothing was written, with why.
async fn amend(ctx: &RunCtx, caller: &Caller, mut args: AmendArgs) -> Result<HostResult, HostResult> {
    let id = args.task.trim().to_owned();
    if id.is_empty() {
        return Err(HostResult::error("Error: `task` is missing; it must be a non-empty task id."));
    }
    request_allows(ctx, caller, &id).await?;
    let task = task_of_run(ctx, &id).await?;
    if as_written::stays(ctx, &task) {
        args.keep_words(&task)?;
    }
    let done_test = check::check(ctx, &args, &task).await?;
    let expected_rev = args.lease_rev.unwrap_or(task.data.lease_rev);
    let (amend, normalized) = args.amendment(done_test, &task);
    let policy = ctx.settings.lease_policy;
    let amended = match ctx.store.amend_task(ctx.run_id, &id, Some(expected_rev), &amend, policy).await {
        Ok(Ok(row)) => row,
        Ok(Err(problem)) => return Err(amend_error(&problem)),
        Err(e) => return Err(store_failed(&e)),
    };
    let detail = told(&amend, normalized.as_deref(), amended.state);
    record(ctx, &id, &detail).await;
    ctx.emit(RunEvent::Task { id: id.clone() });
    Ok(HostResult::ok(format!("Amended {id}: {detail}",)))
}

/// Whether the request that the caller answers is about the task `id`, if it answers one.
async fn request_allows(ctx: &RunCtx, caller: &Caller, id: &str) -> Result<(), HostResult> {
    let raw = ctx.store.meta(&request_key(&caller.agent, caller.session)).await.map_err(|e| store_failed(&e))?;
    let Some(request) = raw.map(|v| PlanRequest::parse(&v)) else { return Ok(()) };
    Err(HostResult::error(match &request.kind {
        PlanKind::Fill { .. } | PlanKind::Unblock { .. } => format!(
            "Error: this is a {} request: `amend_task` is only allowed for repair (Split/Reissue) or \
             general planning requests.",
            request.kind.name()
        ),
        PlanKind::Split { target } if target != id => {
            format!("Error: this Split request targets `{target}`; `amend_task` can only amend that task, not `{id}`.")
        }
        PlanKind::Reissue { targets } if !targets.iter().any(|t| t == id) => {
            format!("Error: this Reissue request targets {}; `amend_task` cannot amend `{id}`.", targets.join(", "))
        }
        _ => return Ok(()),
    }))
}

async fn task_of_run(ctx: &RunCtx, id: &str) -> Result<TaskRow, HostResult> {
    match ctx.store.task(id).await {
        Ok(Some(t)) if t.run_id == ctx.run_id => Ok(t),
        Ok(_) => Err(HostResult::error(format!("Error: there is no task `{id}` in this run."))),
        Err(e) => Err(store_failed(&e)),
    }
}

impl AmendArgs {
    /// Leaves the words and the test of `task` as they are, which only its owner changes. `Err`: the call would
    /// change them.
    fn keep_words(&mut self, task: &TaskRow) -> Result<(), HostResult> {
        let words = [
            ("title", self.title.take(), &task.title),
            ("description", self.description.take(), &task.data.description),
            ("contract", self.contract.take(), &task.data.contract),
            ("done_test", self.done_test.take(), &task.data.done_test),
        ];
        let new = words.iter().filter(|(_, new, was)| new.as_ref().is_some_and(|new| new.trim() != was.trim()));
        let new: Vec<&str> = new.map(|(field, ..)| *field).collect();
        if new.is_empty() {
            return Ok(());
        }
        Err(HostResult::error(format!(
            "Error: {} of {} cannot be changed: {}. Nothing was written.",
            new.join(", "),
            task.id,
            as_written::told(&[task.id.as_str()])
        )))
    }

    /// The amendment as the store takes it, and what was normalized in its done-test.
    fn amendment(self, done_test: DoneTest, task: &TaskRow) -> (TaskAmend, Option<String>) {
        let amend = TaskAmend {
            title: self.title.as_ref().map(|t| t.trim().to_owned()),
            description: self.description,
            contract: self.contract,
            done_test: done_test.command,
            files: self.files,
            reads: self.reads,
            exclusive: self.exclusive,
            deps: self.deps,
            priority: self.priority,
            reset_send_backs: self.reset_send_backs,
            clear_failure: self.clear_failure,
            requeue: self.requeue.unwrap_or(task.state == TaskState::Paused),
        };
        (amend, done_test.normalized)
    }
}

/// The fields that `amend` sets, by the names the planner knows.
fn changed_fields(amend: &TaskAmend) -> Vec<&'static str> {
    let fields = [
        ("title", amend.title.is_some()),
        ("description", amend.description.is_some()),
        ("contract", amend.contract.is_some()),
        ("done_test", amend.done_test.is_some()),
        ("files", amend.files.is_some()),
        ("reads", amend.reads.is_some()),
        ("exclusive", amend.exclusive.is_some()),
        ("deps", amend.deps.is_some()),
        ("priority", amend.priority.is_some()),
    ];
    fields.into_iter().filter(|(_, set)| *set).map(|(field, _)| field).collect()
}

/// What was done to a task, which is in `state` now.
fn told(amend: &TaskAmend, normalized: Option<&str>, state: TaskState) -> String {
    let changed = changed_fields(amend);
    let mut told = if changed.is_empty() {
        "Packet counters/state repaired.".to_owned()
    } else {
        format!("Changed {}.", changed.join(", "))
    };
    if let Some(note) = normalized {
        let _ = write!(told, " {note}.");
    }
    told.push_str(match state {
        TaskState::Ready => " It is ready to dispatch.",
        TaskState::Waiting => " It waits on open dependencies.",
        TaskState::Paused => " It stays paused: nobody works on it until it is amended with `requeue`.",
        _ => "",
    });
    told
}

async fn record(ctx: &RunCtx, id: &str, detail: &str) {
    let event = NewEvent {
        level: Level::Info,
        kind: "task",
        subject: id.to_owned(),
        title: format!("{id} was amended"),
        detail: detail.to_owned(),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a task amendment failed");
    }
}
