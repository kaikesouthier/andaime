//! One planner's session: started, taken up again after a restart, and run to its end.

use super::add::AddTasks;
use super::amend::AmendTask;
use super::packet::packet_for;
use super::request::{PlanKind, PlanRequest, planner_priority, request_key, stored_request};
use super::retire::RetireTask;
use super::{PlanError, ReadTools, as_written};
use crate::run::control::{CONTROL_CLUSTER, ControllerHost, ended_label, run_control_session};
use crate::run::flow::FlowLimits;
use crate::run::journal::{StoreJournal, encode_packet, saved_from_rows};
use crate::run::lease_tools::{NarrowLease, ReleaseLease};
use crate::run::{Caller, ControllerTool, LiveSessions, ModelRole, RunCtx, RunEvent};
use andaime_agent::{Ended, HostResult, PathRules, Role, Saved, Spec, Ticket, system_prompt};
use andaime_core::ToolSpec;
use andaime_store::{AgentState, Level, NewAgent, NewEvent, StoreError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;

/// The session kind of a plan.
pub(super) const PLAN_KIND: &str = "plan";

/// Starts a plan session for `reason` on the base planner and runs it to its end.
///
/// # Errors
/// No model serves the planner now, or the store failed.
pub async fn plan(ctx: &RunCtx, tools: &ReadTools, reason: &str) -> Result<Ended, PlanError> {
    let request = PlanRequest::overseer(reason);
    plan_as(ctx, tools, &ctx.names.planner(1), &request, &LiveSessions::none()).await
}

pub(super) async fn plan_as(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let ended = plan_session(ctx, tools, agent, request, live).await;
    settle_repair_request(ctx, request, &ended).await;
    ended
}

async fn plan_session(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let routes = ctx.models.routes(ModelRole::Planner)?;
    let Some(mut request) = hold_targets(ctx, request).await? else { return Ok(Ended::Finished) };
    as_written::remind(ctx, &mut request).await?;
    let request = &request;
    ensure_agent(ctx, agent).await?;
    let working = live.working_on();
    let packet = packet_for(ctx, tools, request, &working).await?;
    let session = ctx.store.start_agent_session(agent, PLAN_KIND, None, &encode_packet(&packet)?).await?;
    // Persist the request with the session so a resumed or restarted plan keeps its budget and
    // kind, and `add_tasks` can enforce it.
    ctx.store.set_meta(&request_key(agent, session), &request.encode()).await?;
    tracing::info!(agent, session, reason = %request.reason, kind = request.kind.name(), "a planner starts a plan");
    Ok(run_session(ctx, tools, agent, routes, session, Saved::new(packet), request, live).await?)
}

/// Holds the tasks a Split/Reissue is about off dispatch, now that a planner works on them, and
/// returns the request for those: while it waited, an agent may have taken a task up or finished
/// it, and such a task is let be. `None`: no task is left to repair.
async fn hold_targets(ctx: &RunCtx, request: &PlanRequest) -> Result<Option<PlanRequest>, StoreError> {
    let (mut held, mut past) = (Vec::new(), Vec::new());
    for id in request.replace_targets() {
        if ctx.store.hold_for_repair(&id).await? {
            ctx.emit(RunEvent::Task { id: id.clone() });
            held.push(id);
        } else {
            let state = ctx.store.task(&id).await?.map_or_else(|| "gone".to_owned(), |t| t.state.to_string());
            past.push(format!("{id} is {state}"));
        }
    }
    if past.is_empty() {
        return Ok(Some(request.clone()));
    }
    let past = past.join(", ");
    let event = NewEvent {
        level: Level::Note,
        kind: "plan",
        subject: ctx.names.planner(1),
        title: "A repair was not needed any more".into(),
        detail: format!("When a planner was free, {past}: it goes on as it is."),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a plan event failed");
    }
    if held.is_empty() {
        return Ok(None);
    }
    let mut request = request.clone();
    let _ = write!(request.reason, "\n\nLeave these as they are, whatever is said of them above: {past}.");
    request.kind = PlanKind::Reissue { targets: held };
    Ok(Some(request))
}

/// Clears the repair-pending marker on every target task that still has one, so a task held
/// for a split/reissue is dispatchable again once the planner request ends without replacing it.
pub(super) async fn clear_repair_pending(ctx: &RunCtx, targets: &[String]) {
    for id in targets {
        match ctx.store.task(id).await {
            Ok(Some(task)) if task.data.repair_pending => {
                if let Err(e) = ctx.store.set_task_repair_pending(id, false).await {
                    tracing::warn!(task = %id, error = %e, "could not clear a task's repair marker");
                } else {
                    ctx.emit(RunEvent::Task { id: id.clone() });
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(task = %id, error = %e, "could not read a task's repair marker"),
        }
    }
}

/// Releases a Split/Reissue request's targets when its planner session ends for good, or could
/// not run (a `Stopped` session resumes from its journal and keeps the hold).
async fn settle_repair_request(ctx: &RunCtx, request: &PlanRequest, ended: &Result<Ended, PlanError>) {
    if !matches!(ended, Ok(Ended::Stopped)) {
        clear_repair_pending(ctx, &request.replace_targets()).await;
    }
}

/// Every planner's latest session that is a plan left open or `stopped` by a shutdown, in pool
/// order. Each planner's own rows and session number make its plan independently resumable.
pub(super) async fn resumable_sessions(ctx: &RunCtx) -> Result<Vec<(String, u32)>, PlanError> {
    let mut out = Vec::new();
    let mut agents = ctx.store.agents(ctx.run_id).await?;
    agents.sort_by_key(|a| ctx.names.planner_index(&a.id).unwrap_or(usize::MAX));
    for agent in agents {
        if ctx.names.planner_index(&agent.id).is_none() || agent.session == 0 {
            continue;
        }
        let Some(rows) = ctx.store.agent_session(&agent.id, agent.session).await? else { continue };
        if rows.kind == PLAN_KIND && (rows.ended.is_empty() || rows.ended == "stopped") {
            out.push((agent.id, agent.session));
        }
    }
    Ok(out)
}

pub(super) async fn resume_as(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    session: u32,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let request = stored_request(ctx, agent, session).await.unwrap_or_else(|| PlanRequest::overseer(""));
    let ended = resume_session(ctx, tools, agent, session, &request, live).await;
    settle_repair_request(ctx, &request, &ended).await;
    ended
}

async fn resume_session(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    session: u32,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let routes = ctx.models.routes(ModelRole::Planner)?;
    let rows = ctx
        .store
        .agent_session(agent, session)
        .await?
        .ok_or_else(|| PlanError::Resume(format!("session {session} is gone")))?;
    let saved = saved_from_rows(&rows)?;
    tracing::info!(agent, session, kind = request.kind.name(), "a planner resumes its plan");
    Ok(run_session(ctx, tools, agent, routes, session, saved, request, live).await?)
}

async fn ensure_agent(ctx: &RunCtx, id: &str) -> Result<(), StoreError> {
    let agent = NewAgent { id: id.into(), run_id: ctx.run_id, cluster: CONTROL_CLUSTER.into(), role: "planner".into() };
    ctx.store.upsert_agent(agent).await
}

#[allow(clippy::too_many_arguments, reason = "one caller starts a session, one resumes it")]
async fn run_session(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    routes: andaime_agent::Routes,
    session: u32,
    saved: Saved,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, StoreError> {
    let mut specs = tools.specs.clone();
    let parallel: HashSet<String> = specs.iter().map(|s| s.name.clone()).collect();
    let own = own_tools(live);
    specs.extend(own.iter().map(|t| t.spec()));
    let limits = FlowLimits::for_settings(&ctx.settings);
    let max_turns = limits.planner_turns(ctx.settings.max_turns);
    let max_turns = request.max_turns.map_or(max_turns, |m| max_turns.min(m.max(1)));
    let spec = Spec {
        agent: agent.into(),
        session,
        role: Role::Planner,
        system: system_prompt(Role::Planner, ctx.settings.standards.as_ref()),
        tools: specs,
        parallel,
        // The planner changes no file: it has no writing tool, so no lease applies.
        rules: PathRules::new(tools.workspace.clone(), &[]).unwrap_or_default(),
        ladder: ctx.settings.ladder,
        compact_at_pct: ctx.settings.compact_at_pct,
        // Planner sessions are capped well below `settings.max_turns` (default 40, never above
        // the run's own ceiling or the request's) so a flood of plans cannot hold the control
        // model for hours.
        max_turns,
        ticket: Ticket {
            agent: agent.into(),
            what: "plan".into(),
            // Fill/Unblock planners yield to audits and the overseer while sharing Master.
            priority: planner_priority(ctx.models.as_ref(), &request.kind),
            unblocks: 0,
        },
    };
    let caller = Caller { agent: agent.into(), session, role: Role::Planner, task: None };
    let host = Arc::new(ControllerHost::new(ctx.clone(), caller, own, Some(Arc::clone(&tools.host))));
    let journal = Arc::new(StoreJournal::new(ctx.clone(), agent, session));
    let ended = run_control_session(ctx, spec, routes, host, journal, saved).await;
    ctx.store.end_agent_session(agent, session, ended_label(&ended)).await?;
    ctx.store.set_agent_activity(agent, AgentState::Idle, "").await?;
    ctx.emit(RunEvent::Plan);
    Ok(ended)
}

/// The plan master's own controller tools, besides the read-only worker tools.
fn own_tools(live: &LiveSessions) -> Vec<Arc<dyn ControllerTool>> {
    vec![
        Arc::new(AddTasks),
        Arc::new(AmendTask),
        Arc::new(RetireTask::new(live.clone())),
        Arc::new(NarrowLease),
        Arc::new(ReleaseLease),
        Arc::new(FinishPlan),
    ]
}

/// The specs of the plan master's own tools, whose text counts against its packet budget.
pub(super) fn own_specs() -> Vec<ToolSpec> {
    own_tools(&LiveSessions::none()).iter().map(|t| t.spec()).collect()
}

/// `finish` for the plan master: ends the plan with its summary.
struct FinishPlan;

#[async_trait]
impl ControllerTool for FinishPlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finish".into(),
            description: "End the plan, with a short summary of it.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"summary": {"type": "string"}},
                "required": ["summary"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let summary = args.get("summary").and_then(Value::as_str).unwrap_or_default().trim().to_owned();
        let event = NewEvent {
            level: Level::Info,
            kind: "plan",
            subject: caller.agent.clone(),
            title: "The plan master finished a plan".into(),
            detail: summary,
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording the plan's end failed");
        }
        HostResult::ending("Finished.")
    }
}
