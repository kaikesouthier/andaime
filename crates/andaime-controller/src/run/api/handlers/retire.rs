//! The owner takes a task out of the run, also one that the gate is checking.

use super::agents::agent_error;
use super::{not_done, ok, path_id, record, run_ctx, run_task};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, TaskRetire};
use crate::panel::{ApiError, PanelState};
use crate::run::gate::{GateExec, HubExec};
use crate::run::supervisor::{RETIRED, Supervisor};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{AgentState, AttemptState, AuditOutcome, GateAttemptRow, RetireProblem, StoreError, TaskRow};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct RetireBody {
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
    let prefix = crate::run::gate::attempt_exec_prefix(&attempt.task_id, attempt.gate_id, attempt.attempt_no);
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
pub(in crate::run::api) async fn retire(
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
    let retirement = Retirement { ctx: &ctx, id: &id, reason, force: b.force };
    // Serialize with the dispatcher like a reassign.
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    // A forced retirement can supersede a live attempt: hold the gate's landing lock from the
    // check through the store write, so no landing can move main between them.
    let control = if b.force { st.projects.gate_control(&ctx.settings.project) } else { None };
    let _landing = match &control {
        Some(control) => Some(control.lock().await),
        None => None,
    };
    let task = retirement.stop_owner(supervisor.as_ref()).await?;
    retirement.take_out().await?;
    if let Some(owner) = &task.owner {
        retirement.free_owner(owner).await?;
    }
    let detail = retirement.detail();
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
    if b.force {
        ctx.emit(RunEvent::Gate);
    }
    ctx.emit(RunEvent::Plan);
    Ok(ok())
}

/// A task on its way out of the run. Its steps are taken under the locks that [`retire`] holds.
struct Retirement<'a> {
    ctx: &'a RunCtx,
    id: &'a str,
    reason: String,
    /// Also when the gate is checking the task.
    force: bool,
}

impl Retirement<'_> {
    /// Refuses a task that cannot be retired as it stands now.
    async fn check(&self) -> Result<(), ApiError> {
        match self.ctx.store.retire_check_with(self.ctx.run_id, self.id, self.force).await? {
            Some(problem) => Err(retire_error(problem)),
            None => Ok(()),
        }
    }

    /// Ends the session of the task's owner, if it has one, and returns the task as it is then.
    async fn stop_owner(&self, supervisor: Option<&Supervisor>) -> Result<TaskRow, ApiError> {
        let (ctx, id) = (self.ctx, self.id);
        // Read under the locks: a dispatch pass this waited for may have given the task to an agent,
        // whose session must end with it.
        let task = run_task(ctx, id).await?;
        // Validate before touching the owner's session: a refused retirement leaves it running.
        self.check().await?;
        let (Some(owner), Some(s)) = (&task.owner, supervisor) else { return Ok(task) };
        // Only the owner's session on this task ends: a stale owner already working on another
        // task keeps that session. `take_task_under_gate` checks the task it holds.
        s.take_task_under_gate(owner, id, RETIRED).await.map_err(agent_error)?;
        // The session may have finished the task or the task moved on meanwhile.
        let now = ctx.store.task(id).await?.filter(|now| now.run_id == ctx.run_id && now.state == task.state);
        let now = now.ok_or_else(|| {
            ApiError::Conflict(format!("{id} moved while its owner's session stopped and cannot be retired"))
        })?;
        // A finish while the session stopped may have put the task in the gate and started a
        // check: refuse before the store write, as the first check did.
        self.check().await?;
        Ok(now)
    }

    /// Takes the task out of the run in the store, and cleans up what the gate did with it.
    async fn take_out(&self) -> Result<(), ApiError> {
        let (store, run_id) = (&self.ctx.store, self.ctx.run_id);
        // Kept before the store write: after a forced retirement these entries' active attempts are
        // the ones the store superseded and whose live work and branches must be cleaned up.
        let open_gates: Vec<i64> = if self.force {
            store.gate_open_entries(run_id).await?.into_iter().filter(|g| g.task_id == self.id).map(|g| g.id).collect()
        } else {
            Vec::new()
        };
        if let Err(problem) = store.retire_task_with(run_id, self.id, &self.reason, self.force).await? {
            return Err(retire_error(problem));
        }
        // The task is out whatever comes of this: its owner has to be freed and the retirement recorded.
        if self.force
            && let Err(error) = self.abandon_attempts(open_gates).await
        {
            tracing::warn!(task = %self.id, %error, "could not clean up after a retired task's checks");
        }
        Ok(())
    }

    /// Cleans up the attempts of the gate's entries `open_gates` that the retirement superseded.
    async fn abandon_attempts(&self, open_gates: Vec<i64>) -> Result<(), StoreError> {
        let reason = if self.reason.is_empty() {
            "retired by owner".to_owned()
        } else {
            format!("retired by owner: {}", self.reason)
        };
        for gate_id in open_gates {
            for attempt in self.ctx.store.gate_attempts(gate_id).await? {
                if attempt.state == AttemptState::Superseded && attempt.cause == "retired" {
                    abandon_retired_attempt(self.ctx, &attempt, &reason).await;
                }
            }
        }
        Ok(())
    }

    /// Takes the retired task off its `owner`, if it still has it.
    async fn free_owner(&self, owner: &str) -> Result<(), ApiError> {
        let store = &self.ctx.store;
        let Some(agent) = store.agent(owner).await?.filter(|a| a.task_id.as_deref() == Some(self.id)) else {
            return Ok(());
        };
        // Its session on the task is over: it never resumes on a task it no longer has.
        let open = match agent.session {
            0 => false,
            n => store
                .agent_session(owner, n)
                .await?
                .is_some_and(|r| r.task_id.as_deref() == Some(self.id) && r.ended.is_empty()),
        };
        if open {
            store.end_agent_session(owner, agent.session, RETIRED).await?;
        }
        store.set_agent_work(owner, None, None).await?;
        if !matches!(agent.state, AgentState::Paused | AgentState::Stopped) {
            store.set_agent_activity(owner, AgentState::Idle, "").await?;
        }
        self.ctx.emit(RunEvent::Agent { id: owner.to_owned() });
        Ok(())
    }

    /// How it was retired, for the records.
    fn detail(&self) -> String {
        match (self.force, self.reason.as_str()) {
            (true, "") => "force=true".to_owned(),
            (true, reason) => format!("force=true; {reason}"),
            (false, reason) => reason.to_owned(),
        }
    }
}
