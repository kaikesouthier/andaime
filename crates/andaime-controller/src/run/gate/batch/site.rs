//! One batch at its worker: what its calls look like, and what it asks before each of them.

use super::outcome::{BatchOutcome, infra, invalid, map_call_error};
use crate::git::{MAIN, full_sha};
use crate::run::gate::env::{Env, identity_of};
use crate::run::gate::metrics::GateMetrics;
use crate::run::gate::parts::Before;
use crate::run::gate::{ExecCall, GateError, GateExec, GateWorker, exec};
use crate::run::{RunCtx, repo, run_paused};
use andaime_core::ToolOutput;
use andaime_store::{BatchState, BatchTimings, EnvIdentity, GateBatchEntryRow, GateBatchRow, GateCheck};
use serde_json::Value;
use std::sync::Arc;

/// One batch while it runs.
pub(super) struct Batch<'a> {
    pub(super) ctx: &'a RunCtx,
    pub(super) exec: &'a Arc<dyn GateExec>,
    pub(super) metrics: &'a Arc<GateMetrics>,
    /// Its row and its members, as the last merge left them.
    pub(super) row: GateBatchRow,
    pub(super) entries: Vec<GateBatchEntryRow>,
    /// What its members passed of the long checks together already.
    pub(super) before: Before,
    pub(super) worker: String,
    /// What the worker reported, if it is known.
    pub(super) info: Option<GateWorker>,
    /// The times it had before its checks, with those of its merges.
    pub(super) timings: BatchTimings,
}

/// What the checks of a batch run on: main with every member's work.
pub(super) struct Combined {
    pub(super) commit: String,
    pub(super) tree: String,
}

/// A batch whose members are all merged at its worker, and the environment its checks run in there.
pub(super) struct Site<'a> {
    pub(super) batch: Batch<'a>,
    pub(super) on: Combined,
    pub(super) env: Env,
}

impl<'a> Batch<'a> {
    /// Takes up the batch `id`, unless something it was made for changed since. Its members are read if
    /// `entries` has none.
    pub(super) async fn begin(
        ctx: &'a RunCtx,
        exec: &'a Arc<dyn GateExec>,
        metrics: &'a Arc<GateMetrics>,
        id: i64,
        mut entries: Vec<GateBatchEntryRow>,
        before: Before,
    ) -> Result<Self, BatchOutcome> {
        let row = ctx.store.gate_batch(id).await.map_err(infra)?;
        let row = row.ok_or_else(|| invalid("the batch no longer exists"))?;
        if !matches!(row.state, BatchState::Constructing | BatchState::Checking) {
            return Err(invalid(format!("the batch is {} and cannot run", row.state)));
        }
        if repo::batch_plan_fingerprint(&ctx.settings) != row.plan_fp {
            return Err(BatchOutcome::Failed {
                step: None,
                reason: "the check plan changed while the batch ran".into(),
                cause: "plan_changed",
            });
        }
        let (worker, timings) = (row.worker_id.clone().unwrap_or_default(), row.timings);
        let info = None;
        let mut batch = Self { ctx, exec, metrics, row, entries: Vec::new(), before, worker, info, timings };
        batch.may_ask().await?;
        batch.info = exec.worker_info(&batch.worker);
        if entries.is_empty() {
            entries = ctx.store.gate_batch_entries(id).await.map_err(infra)?;
        }
        if entries.is_empty() {
            return Err(invalid("the batch has no members"));
        }
        batch.entries = entries;
        Ok(batch)
    }
}

impl Batch<'_> {
    /// The worker's environment, as far as it is known without asking for its tools.
    pub(super) fn identity(&self) -> EnvIdentity {
        identity_of(&self.ctx.settings.project, self.info.as_ref())
    }

    /// Whether the worker can prove what a checkout holds.
    pub(super) fn verifies(&self) -> bool {
        self.info.as_ref().is_some_and(|w| w.verify_checkout)
    }

    /// Whether the worker can go on with this batch, as for an attempt.
    pub(super) async fn still_worker(&self) -> Result<(), BatchOutcome> {
        let worker = &self.worker;
        if exec::goes_on(self.ctx, self.exec, worker).await.map_err(map_call_error)? {
            Ok(())
        } else {
            Err(BatchOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")))
        }
    }

    /// Whether the worker may be asked for something more: the run is not paused, and it is there.
    pub(super) async fn may_ask(&self) -> Result<(), BatchOutcome> {
        if run_paused(self.ctx).await {
            return Err(BatchOutcome::Paused);
        }
        self.still_worker().await
    }

    /// Whether the batch goes on: the run does, the worker is there, and main is what it was built on or went on
    /// from there. What becomes of a batch that passed and lost main is for the landing to say.
    pub(super) async fn goes_on(&self) -> Result<(), BatchOutcome> {
        self.may_ask().await?;
        if self.stands().await { Ok(()) } else { Err(self.stale().await) }
    }

    async fn main_now(&self) -> String {
        self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await.ok().flatten().unwrap_or_default()
    }

    /// Whether main is still where the batch starts from.
    pub(super) async fn on_main(&self) -> bool {
        self.main_now().await == self.row.base_sha
    }

    /// Whether main is what the batch was built on, or went on from there.
    pub(super) async fn stands(&self) -> bool {
        let (base, main) = (&self.row.base_sha, self.main_now().await);
        main == *base
            || (full_sha(&main)
                && self.ctx.repos.is_ancestor(&self.ctx.settings.project, base, &main).await.unwrap_or(false))
    }

    pub(super) async fn stale(&self) -> BatchOutcome {
        BatchOutcome::Stale { new_main: self.main_now().await }
    }

    /// Has the worker run `command` in the batch's checkout, as its call `step`.
    pub(super) async fn shell(&self, step: &str, command: &str, secs: u32) -> Result<ToolOutput, GateError> {
        let id = repo::batch_exec_id(self.row.id, step);
        let call = ExecCall::shell(&self.worker, id, &self.row.checkout_dir, command, secs);
        self.exec.exec(call, &self.ctx.shutdown).await
    }

    /// Has the worker do something with its repositories, as the call `step`, and reads its answer to `action`. An
    /// error in it is the worker's failure.
    pub(super) async fn repo(&self, step: &str, action: &str, input: Value) -> Result<Value, BatchOutcome> {
        let call = ExecCall::repo(&self.worker, repo::batch_exec_id(self.row.id, step), input);
        let out = self.exec.exec(call, &self.ctx.shutdown).await.map_err(map_call_error)?;
        repo::repo_answer(action, &out).map_err(|why| BatchOutcome::Infra(GateError::Worker(why)))
    }

    /// The tasks whose work is in it.
    pub(super) fn tasks(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.task_id.as_str()).collect()
    }

    /// Whose work is in the combined tree, for a reason its agent reads when there is only one.
    pub(super) fn whose(&self) -> String {
        match self.entries.as_slice() {
            [_] => "your branch".to_owned(),
            _ => self.tasks().join(", "),
        }
    }

    /// The project's done-test, if it has one.
    pub(super) fn project_test(&self) -> Option<&str> {
        self.ctx.settings.done_test.as_deref().map(str::trim).filter(|cmd| !cmd.is_empty())
    }

    /// Stores what its checks came to so far, unless it is no longer the gate's to change.
    pub(super) async fn keep_checks(&self, checks: &[GateCheck]) -> Result<(), BatchOutcome> {
        if self.ctx.store.gate_batch_checks(self.row.id, checks).await.map_err(infra)? {
            Ok(())
        } else {
            Err(invalid("the batch changed during its checks"))
        }
    }
}
