//! The owner's actions on tasks: a new one, its priority, another agent for it, or a split.

use super::agents::agent_error;
use super::{not_done, ok, path_id, record, run_ctx, run_task};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, TaskAdd, TaskPriority, TaskReassign, TaskSplit};
use crate::panel::{ApiError, PanelState};
use crate::run::RunEvent;
use crate::run::api::MAX_MESSAGE_CHARS;
use crate::run::api::views::cluster_of;
use crate::run::done::RUN_DONE;
use crate::run::overseer::OWNER;
use crate::run::plan::{TASK_PRIORITIES, TaskArg};
use crate::run::supervisor::Supervisor;
use andaime_agent::{Priority, Role};
use andaime_store::{AgentState, AuditOutcome, LeaseMode, TaskState, check_done_test};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct AddTaskBody {
    title: String,
    #[serde(default)]
    description: String,
    cluster: String,
    #[serde(default)]
    done_test: String,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
    #[serde(default)]
    exclusive: Vec<String>,
    #[serde(default)]
    lease_mode: Option<LeaseMode>,
    #[serde(default)]
    deps: Vec<String>,
}

/// Adds the owner's task. It meets the plan master's checks: a lease of valid globs and a
/// done-test for build work, one short title line, bounded text, dependencies in this run.
pub(in crate::run::api) async fn add_task(
    State(st): State<PanelState>,
    auth: Auth<TaskAdd>,
    Json(b): Json<AddTaskBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let role = cluster_of(&ctx, &b.cluster).map(|c| c.role);
    let kind = if role == Some(Role::Researcher) { "research" } else { "build" };
    let arg = TaskArg {
        title: b.title,
        description: b.description,
        kind: kind.into(),
        cluster: b.cluster,
        deps: b.deps.iter().map(|d| d.trim().to_owned()).collect(),
        done_test: b.done_test,
        files: b.files.iter().map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()).collect(),
        reads: b.reads.iter().map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()).collect(),
        exclusive: b.exclusive.iter().map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()).collect(),
        lease_mode: b.lease_mode,
        ..TaskArg::default()
    };
    let mut problems = Vec::new();
    let mut task = arg.check(&ctx, "the task", OWNER, &mut problems);
    if !task.data.done_test.trim().is_empty() {
        let check = check_done_test(&task.kind, &task.data.done_test);
        for p in &check.problems {
            problems.push(format!("the task: {p}"));
        }
        if let Some(from) = &check.normalized_from {
            tracing::info!(from = %from, to = %check.command, "normalized an owner task's done_test");
        }
        task.data.done_test = check.command;
    }
    if !problems.is_empty() {
        return Err(ApiError::BadRequest(problems.join("; ")));
    }
    let title = task.title.clone();
    let ids = ctx.store.add_tasks(ctx.run_id, vec![task]).await?.map_err(|e| match e {
        // Done between the check above and the write.
        andaime_store::TaskProblem::RunDone => ApiError::Conflict(RUN_DONE.into()),
        e => ApiError::BadRequest(e.to_string()),
    })?;
    let id = ids.into_iter().next().ok_or(ApiError::Internal)?;
    record(&ctx, &id, format!("The owner added {id}"), title, "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.add",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    ctx.emit(RunEvent::Plan);
    ctx.emit(RunEvent::Task { id: id.clone() });
    Ok(Json(json!({"id": id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct PriorityBody {
    priority: Priority,
}

pub(in crate::run::api) async fn set_priority(
    State(st): State<PanelState>,
    auth: Auth<TaskPriority>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<PriorityBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    run_task(&ctx, &id).await?;
    let text = serde_json::to_value(b.priority).ok().and_then(|v| v.as_str().map(str::to_owned));
    let text = text.ok_or(ApiError::Internal)?;
    // `control` is the overseer's and the masters' rank: a task's turns never compete with theirs.
    if !TASK_PRIORITIES.contains(&text.as_str()) {
        return Err(ApiError::BadRequest(format!("a task's priority is one of {}", TASK_PRIORITIES.join(", "))));
    }
    ctx.store.set_task_priority(&id, &text).await?;
    record(&ctx, &id, format!("The owner set the priority of {id} to {text}"), String::new(), "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.priority",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        &format!("priority={text}"),
    )
    .await;
    ctx.emit(RunEvent::Task { id });
    Ok(ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct ReassignBody {
    #[serde(default)]
    agent: String,
}

/// Whether the owner may move a task: it is waiting for an agent or with one.
fn movable(t: &andaime_store::TaskRow) -> Result<(), ApiError> {
    if matches!(t.state, TaskState::Ready | TaskState::Running | TaskState::SentBack | TaskState::Paused) {
        return Ok(());
    }
    Err(ApiError::BadRequest(format!("{} is {}: only ready, running, sent back or paused tasks move", t.id, t.state)))
}

/// Takes a task from its owner and makes it ready for any idle agent of its cluster. The
/// owner's session ends first, so no two agents ever hold the task and its lease.
pub(in crate::run::api) async fn reassign(
    State(st): State<PanelState>,
    auth: Auth<TaskReassign>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<ReassignBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    if !b.agent.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "choosing the agent comes later: leave it empty to hand the task to any idle agent".into(),
        ));
    }
    movable(&run_task(&ctx, &id).await?)?;
    not_done(&ctx).await?;
    // Serialize with the dispatcher: a reassign and a dispatch pass never decide on the same
    // task at once.
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    // Read under the lock: a dispatch pass this waited for may have given the task to an agent.
    let mut t = run_task(&ctx, &id).await?;
    movable(&t)?;
    if let (Some(owner), Some(s)) = (&t.owner, &supervisor) {
        // Only the owner's session on this task ends: a stale owner that is already working on
        // another task keeps that session. `take_task_under_gate` checks the task it holds.
        s.take_task_under_gate(owner, &id, "reassigned").await.map_err(agent_error)?;
        // The session may have finished the task meanwhile.
        t = run_task(&ctx, &id).await?;
        movable(&t)?;
    }
    ctx.store.set_task_state(&id, TaskState::Ready, Some(None)).await?;
    if t.data.repair_pending {
        // It waits for no planner any more: one that has it in hand finds it taken.
        ctx.store.set_task_repair_pending(&id, false).await?;
    }
    if let Some(owner) = &t.owner {
        let row = ctx.store.agent(owner).await?.filter(|a| a.task_id.as_deref() == Some(id.as_str()));
        if let Some(a) = row {
            // Its session on the task is over: it never resumes on a task it no longer has.
            let open = match a.session {
                0 => false,
                n => ctx
                    .store
                    .agent_session(owner, n)
                    .await?
                    .is_some_and(|r| r.task_id.as_deref() == Some(id.as_str()) && r.ended.is_empty()),
            };
            if open {
                ctx.store.end_agent_session(owner, a.session, "reassigned").await?;
            }
            ctx.store.set_agent_work(owner, None, None).await?;
            if !matches!(a.state, AgentState::Paused | AgentState::Stopped) {
                ctx.store.set_agent_activity(owner, AgentState::Idle, "").await?;
            }
            ctx.emit(RunEvent::Agent { id: owner.clone() });
        }
    }
    let detail = t.owner.map_or_else(String::new, |o| format!("taken from {o}"));
    record(&ctx, &id, format!("The owner handed {id} to any idle agent"), detail, "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.reassign",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    ctx.emit(RunEvent::Task { id });
    Ok(ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct SplitBody {
    instructions: String,
}

/// Asks the overseer to split a task: it decides, and the plan master splits.
pub(in crate::run::api) async fn split(
    State(st): State<PanelState>,
    auth: Auth<TaskSplit>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<SplitBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    let instructions = b.instructions.trim();
    if instructions.is_empty() || instructions.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ApiError::BadRequest(format!("write instructions of 1 to {MAX_MESSAGE_CHARS} characters")));
    }
    run_task(&ctx, &id).await?;
    not_done(&ctx).await?;
    record(&ctx, &id, format!("The owner asked to split {id}"), instructions.to_owned(), "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.split",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    ctx.emit(RunEvent::Escalation {
        agent: OWNER.into(),
        reason: format!("The owner asks to split {id}: {instructions}"),
    });
    Ok(ok())
}
