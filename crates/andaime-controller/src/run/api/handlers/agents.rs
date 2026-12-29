//! The owner's actions on agents and clusters: pause, resume, stop, restart, a message, one more agent.

use super::{not_done, ok, path_id, record, run_ctx, tell_overseer};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{AgentCreate, AgentMessage, AgentPause, AgentRestart, AgentResume, AgentStop, Auth, ClusterPause};
use crate::panel::{ApiError, PanelState};
use crate::run::api::MAX_MESSAGE_CHARS;
use crate::run::api::views::{cluster_name, cluster_of};
use crate::run::overseer::{OWNER_WROTE, Told};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::supervisor::SupervisorError;
use crate::run::{RunCtx, RunEvent};
use andaime_store::{AgentState, AuditOutcome};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

async fn run_agent(ctx: &RunCtx, id: &str) -> Result<andaime_store::AgentRow, ApiError> {
    ctx.agent_called(id).await?.ok_or(ApiError::NotFound("no such agent"))
}

const OWNER_PAUSED: &str = "Paused by the owner.";
const OWNER_STOPPED: &str = "Stopped by the owner.";
const RESTARTING: &str = "Restarting from its checkpoint.";

/// Whether a pause reason is a hold by the owner (the agent, or its whole cluster). These
/// holds are never lifted automatically; the control agents and the watch respect them.
#[must_use]
pub(crate) fn owner_hold_reason(reason: &str) -> bool {
    matches!(reason, OWNER_PAUSED | OWNER_STOPPED | CLUSTER_PAUSED)
}

/// Whether the owner holds an agent from the panel: stopped (only the owner stops agents), or
/// paused by the owner, alone or with its cluster. The control agents never lift such a hold.
#[must_use]
pub(crate) fn held_by_owner(a: &andaime_store::AgentRow) -> bool {
    match a.state {
        AgentState::Stopped => true,
        AgentState::Paused => owner_hold_reason(&a.paused_reason),
        _ => false,
    }
}

pub(super) fn agent_error(e: SupervisorError) -> ApiError {
    match e {
        SupervisorError::NoSuchAgent(_) => ApiError::NotFound("no such agent"),
        SupervisorError::Closing => ApiError::BadRequest("the run is stopping".into()),
        e @ (SupervisorError::LeaseConflict { .. } | SupervisorError::RunPaused | SupervisorError::NotReady { .. }) => {
            ApiError::Conflict(e.to_string())
        }
        e => {
            tracing::error!(error = %e, "the supervisor failed a panel request");
            ApiError::Internal
        }
    }
}

/// Holds an agent, paused or stopped. Its live session stops at its next turn boundary; the
/// center's agents learn of the hold from the store.
async fn hold(st: &PanelState, ctx: &RunCtx, id: &str, state: AgentState, reason: &str) -> Result<(), ApiError> {
    if let Some(s) = st.projects.supervisor(&ctx.settings.project) {
        s.hold(id, state, reason).await.map_err(agent_error)?;
    } else {
        ctx.store.set_agent_hold(id, state, reason).await?;
        ctx.emit(RunEvent::Agent { id: id.to_owned() });
    }
    Ok(())
}

/// Lets a held agent go: it carries on its task in a new session, or waits idle for work.
async fn release(st: &PanelState, ctx: &RunCtx, id: &str) -> Result<(), ApiError> {
    if let Some(s) = st.projects.supervisor(&ctx.settings.project) {
        s.resume(id).await.map_err(agent_error)?;
    } else {
        ctx.store.set_agent_hold(id, AgentState::Idle, "").await?;
        ctx.emit(RunEvent::Agent { id: id.to_owned() });
    }
    Ok(())
}

pub(in crate::run::api) async fn pause_agent(
    State(st): State<PanelState>,
    auth: Auth<AgentPause>,
    Path(params): Path<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such agent")?;
    let ctx = run_ctx(&st, &project)?;
    let id = run_agent(&ctx, &id).await?.id;
    hold(&st, &ctx, &id, AgentState::Paused, OWNER_PAUSED).await?;
    record(&ctx, &id, format!("The owner paused {id}"), String::new(), "agents").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "agent.pause",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(ok())
}

pub(in crate::run::api) async fn resume_agent(
    State(st): State<PanelState>,
    auth: Auth<AgentResume>,
    Path(params): Path<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such agent")?;
    let ctx = run_ctx(&st, &project)?;
    let id = run_agent(&ctx, &id).await?.id;
    not_done(&ctx).await?;
    release(&st, &ctx, &id).await?;
    record(&ctx, &id, format!("The owner resumed {id}"), String::new(), "agents").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "agent.resume",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(ok())
}

/// Stops an agent: its session stops at once (the journal keeps it) and it waits for a resume.
pub(in crate::run::api) async fn stop_agent(
    State(st): State<PanelState>,
    auth: Auth<AgentStop>,
    Path(params): Path<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such agent")?;
    let ctx = run_ctx(&st, &project)?;
    let id = run_agent(&ctx, &id).await?.id;
    hold(&st, &ctx, &id, AgentState::Stopped, OWNER_STOPPED).await?;
    if let Some(s) = st.projects.supervisor(&ctx.settings.project) {
        s.stop_session(&id).await;
    }
    record(&ctx, &id, format!("The owner stopped {id}"), String::new(), "agents").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "agent.stop",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(ok())
}

/// Stops an agent's session at once and starts it again from its checkpoint.
pub(in crate::run::api) async fn restart_agent(
    State(st): State<PanelState>,
    auth: Auth<AgentRestart>,
    Path(params): Path<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such agent")?;
    let ctx = run_ctx(&st, &project)?;
    restart(&st, &ctx, &id).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "agent.restart",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(ok())
}

pub(super) async fn restart(st: &PanelState, ctx: &RunCtx, id: &str) -> Result<(), ApiError> {
    let id = &run_agent(ctx, id).await?.id;
    not_done(ctx).await?;
    if let Some(s) = st.projects.supervisor(&ctx.settings.project) {
        s.hold(id, AgentState::Stopped, RESTARTING).await.map_err(agent_error)?;
        s.stop_session(id).await;
    }
    release(st, ctx, id).await?;
    record(ctx, id, format!("The owner restarted {id} from its checkpoint"), String::new(), "agents").await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct MessageBody {
    text: String,
}

/// Hands the owner's message to an agent: its session reads it at its next turn boundary. The
/// overseer, which runs a session only to review, reads it as an escalation at its next review.
pub(in crate::run::api) async fn message_agent(
    State(st): State<PanelState>,
    auth: Auth<AgentMessage>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<MessageBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such agent")?;
    let ctx = run_ctx(&st, &project)?;
    let text = b.text.trim();
    if text.is_empty() || text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ApiError::BadRequest(format!("write a message of 1 to {MAX_MESSAGE_CHARS} characters")));
    }
    let id = run_agent(&ctx, &id).await?.id;
    not_done(&ctx).await?;
    let message = format!("The owner writes: {text}");
    if id == ctx.names.overseer() {
        tell_overseer(&ctx, message);
    } else {
        let told = match st.projects.supervisor(&ctx.settings.project) {
            Some(s) => s.tell(&id, &message).await,
            None => Told::NoTask,
        };
        if told == Told::NoTask {
            return Err(ApiError::BadRequest(format!("{id} has no task, so it has nothing to do with a message")));
        }
    }
    record(&ctx, &id, format!("{OWNER_WROTE}{id}"), text.to_owned(), "agents").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "agent.message",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    ctx.emit(RunEvent::Agent { id });
    Ok(ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct NewAgentBody {
    cluster: String,
}

/// Adds an agent to a configured cluster, numbered after the cluster's role.
pub(in crate::run::api) async fn new_agent(
    State(st): State<PanelState>,
    auth: Auth<AgentCreate>,
    Json(b): Json<NewAgentBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = run_ctx(&st, &project)?;
    let cluster = cluster_of(&ctx, &b.cluster).ok_or(ApiError::NotFound("no such cluster"))?;
    not_done(&ctx).await?;
    let role = serde_json::to_value(cluster.role).ok().and_then(|v| v.as_str().map(str::to_owned));
    let role = role.ok_or(ApiError::Internal)?;
    let prefix = ctx.names.crew(cluster.role);
    let id = ctx.store.create_owner_agent(ctx.run_id, &cluster.id, &role, &prefix).await?;
    record(&ctx, &id, format!("The owner added {id} to {}", cluster_name(&cluster.id)), String::new(), "agents")
        .await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "agent.create",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        &format!("cluster={}", cluster.id),
    )
    .await;
    ctx.emit(RunEvent::Agent { id: id.clone() });
    Ok(Json(json!({"id": id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct PausedBody {
    paused: bool,
}

pub(crate) const CLUSTER_PAUSED: &str = "The owner paused the cluster.";

/// Pauses every working agent of a cluster, or resumes those the cluster pause held.
pub(in crate::run::api) async fn pause_cluster(
    State(st): State<PanelState>,
    auth: Auth<ClusterPause>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<PausedBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such cluster")?;
    let ctx = run_ctx(&st, &project)?;
    hold_cluster(&st, &ctx, &id, b.paused).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "cluster.pause",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        &format!("paused={}", b.paused),
    )
    .await;
    Ok(Json(json!({"ok": true, "paused": b.paused})))
}

pub(super) async fn hold_cluster(st: &PanelState, ctx: &RunCtx, id: &str, paused: bool) -> Result<(), ApiError> {
    if id != CONTROL_CLUSTER && cluster_of(ctx, id).is_none() {
        return Err(ApiError::NotFound("no such cluster"));
    }
    if !paused {
        not_done(ctx).await?;
    }
    let mut refused: Option<ApiError> = None;
    for a in ctx.store.agents(ctx.run_id).await?.into_iter().filter(|a| a.cluster == id) {
        if paused {
            if !matches!(a.state, AgentState::Paused | AgentState::Stopped) {
                hold(st, ctx, &a.id, AgentState::Paused, CLUSTER_PAUSED).await?;
            }
        } else if a.state == AgentState::Paused && a.paused_reason == CLUSTER_PAUSED {
            // One agent whose task's lease another task holds now stays paused; the rest go on.
            if let Err(e) = release(st, ctx, &a.id).await {
                refused.get_or_insert(e);
            }
        }
    }
    if let Some(e) = refused {
        return Err(e);
    }
    let title = format!("The owner {} the cluster {}", if paused { "paused" } else { "resumed" }, cluster_name(id));
    record(ctx, id, title, String::new(), "agents").await
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
