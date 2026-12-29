//! One attempt at its worker: what its calls look like, and what it asks before each of them.

use super::candidate::Candidate;
use super::notes::base_counts;
use super::{AttemptOutcome, map_call_error, superseded_not_running};
use crate::run::gate::env::{Env, identity_of};
use crate::run::gate::metrics::GateMetrics;
use crate::run::gate::{ExecCall, GateError, GateExec, GateWorker, exec};
use crate::run::{RunCtx, repo, run_paused};
use andaime_core::ToolOutput;
use andaime_store::{AttemptState, EnvIdentity, GateAttemptRow, GateRow, TaskRow};
use serde_json::Value;
use std::sync::Arc;

/// One attempt while it runs.
pub(super) struct Attempt<'a> {
    pub(super) ctx: &'a RunCtx,
    pub(super) exec: &'a Arc<dyn GateExec>,
    pub(super) metrics: &'a Arc<GateMetrics>,
    /// Its row as the runner found it, and the time its merge took since.
    pub(super) row: GateAttemptRow,
    pub(super) entry: GateRow,
    pub(super) task: TaskRow,
    pub(super) worker: String,
    /// What the worker reported, if it is known.
    pub(super) info: Option<GateWorker>,
}

/// An attempt whose merge is at its worker, and the environment its checks run in there.
pub(super) struct Site<'a> {
    pub(super) attempt: Attempt<'a>,
    pub(super) on: Candidate,
    pub(super) env: Env,
}

impl<'a> Attempt<'a> {
    /// Takes up the attempt `id`, unless something it was made for changed since.
    pub(super) async fn begin(
        ctx: &'a RunCtx,
        exec: &'a Arc<dyn GateExec>,
        metrics: &'a Arc<GateMetrics>,
        id: i64,
        entry: GateRow,
        task: TaskRow,
    ) -> Result<Self, AttemptOutcome> {
        let row = match ctx.store.gate_attempt(id).await {
            Ok(Some(row)) if row.state == AttemptState::Running => row,
            Ok(_) => return Err(superseded_not_running()),
            Err(e) => return Err(AttemptOutcome::Infra(e.into())),
        };
        if row.plan_fp != repo::plan_fingerprint(&ctx.settings, &task) {
            return Err(AttemptOutcome::Superseded {
                cause: "plan_changed",
                reason: "the check plan changed while the attempt ran".to_owned(),
            });
        }
        if run_paused(ctx).await {
            return Err(AttemptOutcome::Paused);
        }
        let worker = row.worker_id.clone().unwrap_or_default();
        if worker.is_empty() {
            return Err(AttemptOutcome::WorkerGone("the attempt has no worker".to_owned()));
        }
        let mut attempt = Self { ctx, exec, metrics, row, entry, task, worker, info: None };
        attempt.still_worker().await?;
        attempt.info = exec.worker_info(&attempt.worker);
        if attempt.identity().tag() != attempt.row.env_tag {
            return Err(AttemptOutcome::Superseded {
                cause: "env_changed",
                reason: "the gate worker's environment changed while the attempt ran".to_owned(),
            });
        }
        Ok(attempt)
    }
}

impl Attempt<'_> {
    /// The worker's environment, as far as it is known without asking for its tools.
    pub(super) fn identity(&self) -> EnvIdentity {
        identity_of(&self.ctx.settings.project, self.info.as_ref())
    }

    /// Whether the worker can prove what a checkout holds.
    pub(super) fn verifies(&self) -> bool {
        self.info.as_ref().is_some_and(|w| w.verify_checkout)
    }

    /// The worker, if it can make another checkout beside this one and prove what it holds.
    pub(super) fn makes_checkouts(&self) -> Option<&GateWorker> {
        self.info.as_ref().filter(|w| w.makes_checkouts())
    }

    /// Whether the worker can go on with this attempt. One that only went silent a moment ago is waited
    /// for: what it runs goes on meanwhile.
    pub(super) async fn still_worker(&self) -> Result<(), AttemptOutcome> {
        let worker = &self.worker;
        if exec::goes_on(self.ctx, self.exec, worker).await.map_err(map_call_error)? {
            Ok(())
        } else {
            Err(AttemptOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")))
        }
    }

    /// Whether the worker may be asked for something more: the run is not paused, and it is there.
    pub(super) async fn may_ask(&self) -> Result<(), AttemptOutcome> {
        if run_paused(self.ctx).await {
            return Err(AttemptOutcome::Paused);
        }
        self.still_worker().await
    }

    /// What the ids of all its calls begin with.
    pub(super) fn exec_prefix(&self) -> String {
        repo::gate_exec_prefix(&self.task.id, self.entry.id, self.row.attempt_no)
    }

    /// The id of its call `step`: stable, so that a restart asks for the same call.
    pub(super) fn exec_id(&self, step: &str) -> String {
        repo::gate_exec_id(&self.task.id, self.entry.id, self.row.attempt_no, step)
    }

    /// Has the worker run `command` in the attempt's checkout, as the call `step`.
    pub(super) async fn shell(&self, step: &str, command: &str, secs: u32) -> Result<ToolOutput, GateError> {
        let call = ExecCall::shell(&self.worker, self.exec_id(step), &self.row.checkout_dir, command, secs);
        self.exec.exec(call, &self.ctx.shutdown).await
    }

    /// Has the worker do something with its repositories, as the call `id`.
    pub(super) async fn on_repo(&self, id: String, input: Value) -> Result<ToolOutput, AttemptOutcome> {
        self.exec.exec(ExecCall::repo(&self.worker, id, input), &self.ctx.shutdown).await.map_err(map_call_error)
    }

    /// As [`Self::on_repo`], and reads the answer to `action`. An error in it is the worker's failure.
    pub(super) async fn repo(&self, id: String, action: &str, input: Value) -> Result<Value, AttemptOutcome> {
        let out = self.on_repo(id, input).await?;
        repo::repo_answer(action, &out).map_err(|why| AttemptOutcome::Infra(GateError::Worker(why)))
    }
}

impl Site<'_> {
    /// Whether the attempt goes on: the run does, the worker is there, and what is found out on this base still
    /// helps the task to land ([`base_counts`]).
    pub(super) async fn goes_on(&self) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, task, .. } = &self.attempt;
        if run_paused(ctx).await {
            return Err(AttemptOutcome::Paused);
        }
        if ctx.shutdown.is_cancelled() {
            return Err(AttemptOutcome::Stopped);
        }
        self.attempt.still_worker().await?;
        base_counts(ctx, task, &self.on.base, &self.on.commit).await
    }
}
