//! The change handlers: the owner's actions on agents, clusters, decisions and tasks.

use super::super::desk::{Action, CardOption, FROM_OVERSEER, card_options};
use super::super::done::RUN_DONE;
use super::super::gate::{GateExec, HubExec};
use super::super::lease_tools::record_lease_change;
use super::super::overseer::{self, OWNER, OWNER_WROTE, Told};
use super::super::plan::{CONTROL_CLUSTER, TASK_PRIORITIES, TaskArg};
use super::super::prove::{words::ANSWER_CHARS, yours};
use super::super::supervisor::{RETIRED, Supervisor, SupervisorError};
use super::super::{RunCtx, RunEvent};
use super::MAX_MESSAGE_CHARS;
use super::views::{cluster_name, cluster_of};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{
    AgentCreate, AgentMessage, AgentPause, AgentRestart, AgentResume, AgentStop, Auth, ClusterPause, DeskAnswer,
    Permission, TaskAdd, TaskLease, TaskPriority, TaskReassign, TaskRetire, TaskSplit, authorize,
};
use crate::panel::{ApiError, PanelState};
use andaime_agent::{Priority, Role};
use andaime_store::{
    AgentState, AttemptState, AuditOutcome, CardAnswer, CardKind, CardRow, CardState, GateAttemptRow, LeaseMode,
    LeasePatch, LeaseProblem, LeaseRelease, Level, Matter, NewEvent, RetireProblem, TaskState, check_done_test,
};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) fn path_id(params: &HashMap<String, String>, what: &'static str) -> Result<String, ApiError> {
    params.get("id").cloned().ok_or(ApiError::NotFound(what))
}

pub(super) fn run_ctx(st: &PanelState, project: &str) -> Result<RunCtx, ApiError> {
    st.projects.run_ctx(project).ok_or_else(|| ApiError::BadRequest("no run is configured".into()))
}

/// Refuses what would start work in a done run (409): new tasks or agents, resuming,
/// restarting or messaging an agent, resuming a cluster, handing a task on or splitting it.
/// Pausing and stopping still work.
pub(super) async fn not_done(ctx: &RunCtx) -> Result<(), ApiError> {
    match ctx.store.run_by_id(ctx.run_id).await? {
        Some(run) if run.is_done() => Err(ApiError::Conflict(RUN_DONE.into())),
        _ => Ok(()),
    }
}

fn ok() -> Json<Value> {
    Json(json!({"ok": true}))
}

/// Records what the owner changed.
async fn record(
    ctx: &RunCtx,
    subject: &str,
    title: String,
    detail: String,
    link: &'static str,
) -> Result<(), ApiError> {
    let kind = if link == "agents" { "agent" } else { "task" };
    ctx.store
        .add_event(NewEvent { level: Level::Info, kind, subject: subject.to_owned(), title, detail, link })
        .await?;
    Ok(())
}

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

fn agent_error(e: SupervisorError) -> ApiError {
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

pub(super) async fn pause_agent(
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

pub(super) async fn resume_agent(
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
pub(super) async fn stop_agent(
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
pub(super) async fn restart_agent(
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

async fn restart(st: &PanelState, ctx: &RunCtx, id: &str) -> Result<(), ApiError> {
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
pub(super) struct MessageBody {
    text: String,
}

/// Hands the owner's message to an agent: its session reads it at its next turn boundary. The
/// overseer, which runs a session only to review, reads it as an escalation at its next review.
pub(super) async fn message_agent(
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

/// The owner's words to the overseer: it reads them as an escalation at its next review.
fn tell_overseer(ctx: &RunCtx, message: String) {
    ctx.emit(RunEvent::Escalation { agent: OWNER.into(), reason: message });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewAgentBody {
    cluster: String,
}

/// Adds an agent to a configured cluster, numbered after the cluster's role.
pub(super) async fn new_agent(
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
pub(super) struct PausedBody {
    paused: bool,
}

pub(crate) const CLUSTER_PAUSED: &str = "The owner paused the cluster.";

/// Pauses every working agent of a cluster, or resumes those the cluster pause held.
pub(super) async fn pause_cluster(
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

async fn hold_cluster(st: &PanelState, ctx: &RunCtx, id: &str, paused: bool) -> Result<(), ApiError> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecideBody {
    /// The option's key: `a`, `b` or `c`.
    option: String,
    /// The owner's own words, for an option that takes them.
    #[serde(default)]
    text: String,
}

/// The words that came with the answer `option`: there where it takes them, and only there.
fn words_for<'a>(option: &CardOption, text: &'a str) -> Result<&'a str, ApiError> {
    let text = text.trim();
    let chars = text.chars().count();
    match option.action.takes_words() {
        true if (1..=ANSWER_CHARS).contains(&chars) => Ok(text),
        true => Err(ApiError::BadRequest(format!("say what to change in 1 to {ANSWER_CHARS} characters, not {chars}"))),
        false if chars == 0 => Ok(text),
        false => Err(ApiError::BadRequest(format!("the answer `{}` takes no words", option.key))),
    }
}

/// The owner answers a decision card: the choice is recorded, its action done through the same
/// code as the panel's own buttons, the card closed. An answer to a question of the overseer
/// goes back to it as the owner's escalation. A card is answered once (409 after); a card of
/// another run is unknown (404).
pub(super) async fn decide(
    State(st): State<PanelState>,
    auth: Auth<DeskAnswer>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<DecideBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such decision")?;
    let ctx = run_ctx(&st, &project)?;
    let project = ctx.settings.project.clone();
    let id: i64 = id.trim_start_matches("D-").parse().map_err(|_| ApiError::NotFound("no such decision"))?;
    let card =
        ctx.store.card(id).await?.filter(|c| c.run_id == ctx.run_id).ok_or(ApiError::NotFound("no such decision"))?;
    if card.kind != CardKind::Decision {
        return Err(ApiError::BadRequest("this card asks nothing".into()));
    }
    if card.state != CardState::Open {
        return Err(ApiError::Conflict("this decision is already answered".into()));
    }
    let option = card_options(&card)
        .into_iter()
        .find(|o| o.key == b.option)
        .ok_or_else(|| ApiError::BadRequest(format!("this decision has no option `{}`", b.option)))?;
    let words = words_for(&option, &b.text)?;
    // The action the chosen option performs needs its own permission too, so an answer cannot
    // bypass a permission through a card; spend cards also need spend approval.
    if card.matter == Matter::Spend {
        authorize(&auth.principal, Permission::ProjectSpendApprove, Some(&project))?;
    }
    let action_perm = match &option.action {
        Action::PauseRun => Some(Permission::RunPause),
        Action::ResumeRun => Some(Permission::RunResume),
        Action::PauseCluster { .. } => Some(Permission::ClusterPause),
        Action::RestartAgent { .. } => Some(Permission::AgentRestart),
        Action::DrainWorker { .. }
        | Action::UndrainWorker { .. }
        | Action::RepairWorker { .. }
        | Action::DoctorWorker { .. } => Some(Permission::SystemFleetManage),
        // In a done project what is to be changed takes a new run.
        Action::Look { good: false, .. } if not_done(&ctx).await.is_err() => Some(Permission::RunNew),
        Action::Outcome { .. } | Action::Look { .. } => Some(Permission::TaskPriority),
        Action::Brief { .. } => Some(Permission::ProjectConfigure),
        Action::Answer | Action::MessageOverseer { .. } => None,
    };
    if let Some(perm) = action_perm {
        authorize(&auth.principal, perm, Some(&project))?;
    }
    let role = auth.principal.role_for_project(&project);
    let actor = AuditActor::from_principal(&auth.principal);
    let target = format!("D-{id}");
    // Claim it first: of two answers at once, one wins; the attribution is written in the claim.
    let claimed = ctx
        .store
        .answer_card_as(
            id,
            CardAnswer {
                option: &option.key,
                answered_by: Some(&auth.principal.user_id),
                answered_by_name: &auth.principal.display_name,
                answered_role: &role,
                answered_via: auth.principal.via.as_str(),
            },
        )
        .await?;
    if !claimed {
        record_audit(&st, &actor, "desk.answer", Some(&project), &target, AuditOutcome::Denied, "already answered")
            .await;
        return Err(ApiError::Conflict("this decision is already answered".into()));
    }
    let mut answered = vec![card.clone()];
    answered.extend(ctx.store.merged_cards(id).await?);
    let told = match act(&st, &ctx, &option, words).await {
        Ok(told) => told,
        Err(e) => {
            ctx.store.reopen_card(id).await?;
            record_audit(
                &st,
                &actor,
                "desk.answer",
                Some(&project),
                &target,
                AuditOutcome::Failed,
                &format!("option={}", option.key),
            )
            .await;
            return Err(e);
        }
    };
    record_audit(
        &st,
        &actor,
        "desk.answer",
        Some(&project),
        &target,
        AuditOutcome::Ok,
        &format!("option={} matter={} consequence={}", option.key, card.matter, option.consequence),
    )
    .await;
    // What the overseer hears, in one escalation: the answers to its questions, then the
    // owner's words, so one review reads them together.
    let mut answers: Vec<String> =
        answered.iter().filter(|c| c.source == FROM_OVERSEER).map(|q| answer_line(q, &card, &option)).collect();
    if let Some(text) = told {
        answers.push(format!("On D-{id}: {text}"));
    }
    if !answers.is_empty() {
        let label = if auth.principal.is_system_owner() {
            "The owner answers:".to_owned()
        } else {
            format!("{} ({role}) answers:", auth.principal.display_name)
        };
        tell_overseer(&ctx, format!("{label} {}", answers.join(" ")));
    }
    let title = if auth.principal.is_system_owner() {
        format!("Owner decided: {} → {}", card.title, option.label)
    } else {
        format!("{} ({role}) decided: {} → {}", auth.principal.display_name, card.title, option.label)
    };
    let event = NewEvent {
        level: Level::Info,
        kind: "desk",
        subject: format!("D-{id}"),
        title,
        detail: if words.is_empty() { option.consequence.clone() } else { words.to_owned() },
        link: "overview",
    };
    ctx.store.add_event(event).await?;
    ctx.emit(RunEvent::Desk);
    Ok(Json(json!({"ok": true, "id": id, "option": option.key})))
}

/// The overseer's own question `asked`, answered through the desk's `card` with `picked`.
fn answer_line(asked: &CardRow, card: &CardRow, picked: &CardOption) -> String {
    if asked.id == card.id {
        return overseer::answer_line(asked, picked);
    }
    // The desk merged the question into its own card: the owner's choice, in the card's words.
    format!(
        "Answer to D-{} \"{}\": \"{}\" ({}), on the desk as \"{}\".",
        asked.id, asked.title, picked.label, picked.consequence, card.title
    )
}

/// Does what the owner's choice does; returns the owner's words for the overseer, if any.
async fn act(st: &PanelState, ctx: &RunCtx, option: &CardOption, said: &str) -> Result<Option<String>, ApiError> {
    match &option.action {
        // The answer itself goes back to the overseer.
        Action::Answer => not_done(ctx).await.map(|()| None),
        Action::MessageOverseer { text } => not_done(ctx).await.map(|()| Some(text.clone())),
        Action::Outcome { id, go } => {
            if *go {
                not_done(ctx).await?;
                let (project, active) = (&ctx.settings.project, andaime_store::OutcomeState::Active);
                ctx.store.set_outcome_state(project, id, active, "").await?;
                ctx.emit(RunEvent::Run);
            }
            Ok(None)
        }
        Action::Brief { say } => {
            not_done(ctx).await?;
            Ok(crate::run::prove::look::said(ctx, say).await.map(|()| None)?)
        }
        Action::Look { id, good } => {
            let kept = if *good { yours::good(ctx, id).await } else { Ok(yours::change(ctx, id, said).await?) };
            let kept = kept.map_err(|error| {
                tracing::error!(outcome = %id, %error, "could not keep what the owner said of an outcome");
                ApiError::Internal
            })?;
            if !kept {
                return Err(ApiError::Conflict("this is not asked for any more".into()));
            }
            if !good && not_done(ctx).await.is_err() {
                let (projects, project) = (st.projects.clone(), ctx.settings.project.clone());
                crate::panel::to_its_end(async move { projects.run_new(&project).await }).await?;
            }
            Ok(None)
        }
        Action::PauseRun => Ok(crate::panel::set_run_paused(st, &ctx.settings.project, true).await.map(|()| None)?),
        Action::ResumeRun => {
            not_done(ctx).await?;
            Ok(crate::panel::set_run_paused(st, &ctx.settings.project, false).await.map(|()| None)?)
        }
        Action::PauseCluster { cluster } => hold_cluster(st, ctx, cluster, true).await.map(|()| None),
        Action::RestartAgent { agent } => restart(st, ctx, agent).await.map(|()| None),
        Action::DrainWorker { worker, mode } => {
            let op = st
                .hub
                .request_worker_operation(worker, "drain", json!({"mode": mode}))
                .await
                .map_err(worker_op_error)?;
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("?");
            tracing::info!(worker = %worker, mode = %mode, op = %op_id, "owner desk requested a worker drain");
            Ok(None)
        }
        Action::UndrainWorker { worker } => {
            st.hub.verified_undrain(worker).await.map_err(worker_op_error)?;
            tracing::info!(worker = %worker, "owner desk verified and undrained a worker");
            Ok(None)
        }
        Action::RepairWorker { worker } => {
            let op = st
                .hub
                .request_worker_operation(worker, "repair", json!({"reason": "owner desk"}))
                .await
                .map_err(worker_op_error)?;
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("?");
            tracing::info!(worker = %worker, op = %op_id, "owner desk requested a worker repair");
            Ok(None)
        }
        Action::DoctorWorker { worker } => {
            st.hub.worker_doctor(worker).await.map_err(worker_op_error)?;
            tracing::info!(worker = %worker, "owner desk ran the worker doctor");
            Ok(None)
        }
    }
}

fn worker_op_error(e: crate::hub::WorkerOpError) -> ApiError {
    match e {
        crate::hub::WorkerOpError::NoSuchWorker(_) => ApiError::NotFound("no such worker"),
        crate::hub::WorkerOpError::Revoked(_) => ApiError::BadRequest("this worker was revoked".into()),
        crate::hub::WorkerOpError::NotConnected(_) => ApiError::Conflict("the worker is not connected".into()),
        crate::hub::WorkerOpError::Failed(message) => ApiError::Conflict(message),
        crate::hub::WorkerOpError::Store(e) => ApiError::from(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AddTaskBody {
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
pub(super) async fn add_task(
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

/// The run's task, for an owner's action; a replaced task left the graph, as on the Tasks page.
async fn run_task(ctx: &RunCtx, id: &str) -> Result<andaime_store::TaskRow, ApiError> {
    let task = ctx.store.task(id).await?.filter(|t| t.run_id == ctx.run_id && t.state != TaskState::Replaced);
    task.ok_or(ApiError::NotFound("no such task"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PriorityBody {
    priority: Priority,
}

pub(super) async fn set_priority(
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
pub(super) struct ReassignBody {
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
pub(super) async fn reassign(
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
pub(super) struct RetireBody {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    force: bool,
}

/// Maps a refused retirement to the API status: a live gate attempt or a task that already left
/// open work is a conflict; everything else the store refuses is a bad request.
fn retire_error(problem: RetireProblem) -> ApiError {
    let text = problem.to_string();
    match problem {
        RetireProblem::GateActive(..) => ApiError::Conflict(text),
        RetireProblem::NotRetirable(_, why) if why == "it is merged" || why == "it is replaced" => {
            ApiError::Conflict(text)
        }
        RetireProblem::NotRetirable(..) => ApiError::BadRequest(text),
    }
}

/// Cleans up a live attempt that a forced retirement superseded: abandons its open gate execs on
/// its worker and deletes its exact gate branch, never the task branch.
async fn abandon_retired_attempt(ctx: &RunCtx, attempt: &GateAttemptRow, reason: &str) {
    let worker = attempt.worker_id.clone().unwrap_or_default();
    let prefix = super::super::gate::attempt_exec_prefix(&attempt.task_id, attempt.gate_id, attempt.attempt_no);
    let exec = HubExec::of_run(ctx);
    if let Err(e) = exec.abandon_prefix(&worker, &prefix, reason).await {
        tracing::warn!(attempt = attempt.id, worker = %worker, error = %e, "could not abandon a retired gate attempt's execs");
    }
    if !attempt.gate_branch.is_empty()
        && let Err(e) = ctx.repos.delete_branch(&ctx.settings.project, &attempt.gate_branch).await
    {
        tracing::warn!(
            attempt = attempt.id,
            branch = %attempt.gate_branch,
            error = %e,
            "could not delete a retired gate attempt's branch"
        );
    }
}

/// Retires a task from the run: its dependents stop waiting on it, a queued gate entry is
/// withdrawn, and any live owner session ends first. A task the gate is actively checking is
/// refused with a conflict, leaving the attempt and the owner's session alone, unless `force`
/// is set: then the retirement takes the gate's landing lock, closes its open entries, supersedes
/// its active attempts, abandons their workers' execs and deletes their gate branches (the task's
/// own branch and attempt history are kept).
pub(super) async fn retire(
    State(st): State<PanelState>,
    auth: Auth<TaskRetire>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<RetireBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    run_task(&ctx, &id).await?;
    not_done(&ctx).await?;
    let reason = crate::run::lease_tools::bounded_reason(&b.reason);
    let force = b.force;
    // Serialize with the dispatcher like a reassign.
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    // A forced retirement can supersede a live attempt: hold the gate's landing lock from the
    // check through the store write, so no landing can move main between them.
    let control = if force { st.projects.gate_control(&ctx.settings.project) } else { None };
    let _landing = match &control {
        Some(control) => Some(control.lock().await),
        None => None,
    };
    // Read under the locks: a dispatch pass this waited for may have given the task to an agent,
    // whose session must end with it.
    let mut t = run_task(&ctx, &id).await?;
    // Validate before touching the owner's session: a refused retirement leaves it running.
    if let Some(problem) = ctx.store.retire_check_with(ctx.run_id, &id, force).await? {
        return Err(retire_error(problem));
    }
    if let (Some(owner), Some(s)) = (&t.owner, &supervisor) {
        // Only the owner's session on this task ends: a stale owner already working on another
        // task keeps that session. `take_task_under_gate` checks the task it holds.
        s.take_task_under_gate(owner, &id, RETIRED).await.map_err(agent_error)?;
        // The session may have finished the task or the task moved on meanwhile.
        let row = ctx.store.task(&id).await?.filter(|row| row.run_id == ctx.run_id);
        let Some(row) = row else {
            return Err(ApiError::Conflict(format!(
                "{id} moved while its owner's session stopped and cannot be retired"
            )));
        };
        if row.state != t.state {
            return Err(ApiError::Conflict(format!(
                "{id} moved while its owner's session stopped and cannot be retired"
            )));
        }
        t = row;
        // A finish while the session stopped may have put the task in the gate and started a
        // check: refuse before the store write, as the first check did.
        if let Some(problem) = ctx.store.retire_check_with(ctx.run_id, &id, force).await? {
            return Err(retire_error(problem));
        }
    }
    // Kept before the store write: after a forced retirement these entries' active attempts are
    // the ones the store superseded and whose live work and branches must be cleaned up.
    let open_gates: Vec<i64> = if force {
        ctx.store.gate_open_entries(ctx.run_id).await?.into_iter().filter(|g| g.task_id == id).map(|g| g.id).collect()
    } else {
        Vec::new()
    };
    if let Err(problem) = ctx.store.retire_task_with(ctx.run_id, &id, &reason, force).await? {
        return Err(retire_error(problem));
    }
    if force {
        let abandon_reason =
            if reason.is_empty() { "retired by owner".to_owned() } else { format!("retired by owner: {reason}") };
        for gate_id in open_gates {
            for attempt in ctx.store.gate_attempts(gate_id).await? {
                if attempt.state == AttemptState::Superseded && attempt.cause == "retired" {
                    abandon_retired_attempt(&ctx, &attempt, &abandon_reason).await;
                }
            }
        }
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
                ctx.store.end_agent_session(owner, a.session, RETIRED).await?;
            }
            ctx.store.set_agent_work(owner, None, None).await?;
            if !matches!(a.state, AgentState::Paused | AgentState::Stopped) {
                ctx.store.set_agent_activity(owner, AgentState::Idle, "").await?;
            }
            ctx.emit(RunEvent::Agent { id: owner.clone() });
        }
    }
    let detail = if force {
        if reason.is_empty() { "force=true".to_owned() } else { format!("force=true; {reason}") }
    } else {
        reason.clone()
    };
    record(&ctx, &id, format!("The owner retired {id}"), detail.clone(), "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.retire",
        Some(ctx.settings.project.as_str()),
        &id,
        AuditOutcome::Ok,
        &detail,
    )
    .await;
    ctx.emit(RunEvent::Task { id });
    if force {
        ctx.emit(RunEvent::Gate);
    }
    ctx.emit(RunEvent::Plan);
    Ok(ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SplitBody {
    instructions: String,
}

/// Asks the overseer to split a task: it decides, and the plan master splits.
pub(super) async fn split(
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

/// Maps a refused lease edit to the API status: stale revision or wrong state is a conflict,
/// an absent task is 404, everything else is a bad request.
fn lease_problem(problem: &LeaseProblem) -> ApiError {
    match problem {
        LeaseProblem::StaleRev { .. } | LeaseProblem::State { .. } => ApiError::Conflict(problem.to_string()),
        LeaseProblem::NotFound(_) => ApiError::NotFound("no such task"),
        _ => ApiError::BadRequest(problem.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NarrowLeaseBody {
    lease_rev: u64,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    exclusive: Option<Vec<String>>,
    #[serde(default)]
    reads: Option<Vec<String>>,
    #[serde(default)]
    reason: String,
}

/// Narrows a task's lease monotonically through the owner's API.
pub(super) async fn narrow_lease(
    State(st): State<PanelState>,
    auth: Auth<TaskLease>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<NarrowLeaseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let task = run_task(&ctx, &id).await?;
    // Serialize with the dispatcher like a reassign.
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    let patch = LeasePatch { files: b.files, exclusive: b.exclusive, reads: b.reads };
    let change = ctx
        .store
        .narrow_lease(ctx.run_id, &task.id, b.lease_rev, &patch, ctx.settings.lease_policy)
        .await?
        .map_err(|e| lease_problem(&e))?;
    let reason = crate::run::lease_tools::bounded_reason(&b.reason);
    let actor = auth.principal.username.clone();
    record_lease_change(&ctx, &task.id, b.lease_rev, &change, "narrowed", &actor, &reason).await?;
    record(&ctx, &task.id, format!("The owner narrowed {}'s lease", task.id), reason, "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.lease.narrow",
        Some(ctx.settings.project.as_str()),
        &task.id,
        AuditOutcome::Ok,
        &format!("lease_rev {} -> {}", b.lease_rev, change.lease_rev),
    )
    .await;
    Ok(ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReleaseLeaseBody {
    lease_rev: u64,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    exclusive: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
    #[serde(default)]
    reason: String,
}

/// Releases scopes from a task's lease through the owner's API.
pub(super) async fn release_lease(
    State(st): State<PanelState>,
    auth: Auth<TaskLease>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<ReleaseLeaseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let task = run_task(&ctx, &id).await?;
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    let release = LeaseRelease { files: b.files, exclusive: b.exclusive, reads: b.reads };
    let change = ctx
        .store
        .release_lease(ctx.run_id, &task.id, b.lease_rev, &release, ctx.settings.lease_policy)
        .await?
        .map_err(|e| lease_problem(&e))?;
    let reason = crate::run::lease_tools::bounded_reason(&b.reason);
    let actor = auth.principal.username.clone();
    record_lease_change(&ctx, &task.id, b.lease_rev, &change, "released", &actor, &reason).await?;
    record(&ctx, &task.id, format!("The owner released {}'s lease scopes", task.id), reason, "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.lease.release",
        Some(ctx.settings.project.as_str()),
        &task.id,
        AuditOutcome::Ok,
        &format!("lease_rev {} -> {}", b.lease_rev, change.lease_rev),
    )
    .await;
    Ok(ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::AgentRow as StoredAgent;
    use serde_json::json;

    #[test]
    fn only_a_pause_or_stop_from_the_panel_is_the_owners_hold() {
        let agent = |state, reason: &str| StoredAgent {
            id: "builder-01".into(),
            run_id: 1,
            cluster: "store".into(),
            role: "builder".into(),
            state,
            updated_at: 0,
            worker_id: None,
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: reason.into(),
            data: json!({}),
            origin: andaime_store::AgentOrigin::Configured,
        };
        assert!(held_by_owner(&agent(AgentState::Stopped, OWNER_STOPPED)));
        assert!(held_by_owner(&agent(AgentState::Paused, OWNER_PAUSED)));
        assert!(held_by_owner(&agent(AgentState::Paused, CLUSTER_PAUSED)));
        assert!(!held_by_owner(&agent(AgentState::Paused, "overseer: loops")));
        assert!(!held_by_owner(&agent(AgentState::Paused, "watchdogs: stuck")));
        assert!(!held_by_owner(&agent(AgentState::Idle, "")));
    }
}
