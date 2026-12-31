//! A waiting entry gets an attempt on a worker, or an attempt is taken from its worker again.

use super::env::identity_of;
use super::failure;
use super::select::carry_for_next;
use super::{Gate, GateError, MoveDelta, attempt_exec_prefix};
use crate::run::{RunEvent, repo};
use andaime_store::{GateAttemptRow, GateRow, TaskRow};

impl Gate {
    /// The tag of the environment that `worker` has now; empty for one that is not there.
    pub(super) fn env_tag(&self, worker: &str) -> String {
        identity_of(self.project(), self.exec.worker_info(worker).as_ref()).tag()
    }

    /// Gives `entry` a new attempt in the place `slot` on `worker`, with a checkout and a branch of its own. `None` when
    /// the entry does not wait for one any more, or the place is taken.
    pub(super) async fn claim(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        worker: &str,
        slot: u32,
    ) -> Result<Option<GateAttemptRow>, GateError> {
        let store = &self.ctx.store;
        let no = store.gate_attempt_next_no(entry.id).await?;
        let dir = repo::attempt_dir(self.project(), entry.id, no, &repo::new_ulid());
        let branch = repo::gate_branch(task, entry, no);
        let plan_fp = repo::plan_fingerprint(&self.ctx.settings, task);
        let env_tag = self.env_tag(worker);
        let carry = carry_for_next(store.latest_gate_attempt(entry.id).await?.as_ref());
        let claimed =
            store.claim_gate_attempt(entry.id, no, slot, worker, &dir, &branch, &plan_fp, &env_tag, carry).await?;
        if claimed.is_some() {
            self.last_worker = Some(worker.to_owned());
            self.metrics.record_attempt_started();
            self.ctx.emit(RunEvent::Gate);
        }
        Ok(claimed)
    }

    /// Stops what the worker of `attempt` still runs for it, and supersedes it for `cause`. The entry waits for another.
    /// Returns the superseded row (with its cumulative failure streak) when it did.
    pub(super) async fn give_up(
        &self,
        attempt: &GateAttemptRow,
        cause: &str,
        reason: &str,
    ) -> Result<Option<GateAttemptRow>, GateError> {
        let worker = attempt.worker_id.as_deref().unwrap_or_default();
        let prefix = attempt_exec_prefix(&attempt.task_id, attempt.gate_id, attempt.attempt_no);
        let _ = self.exec.abandon_prefix(worker, &prefix, reason).await;
        let failures = u32::from(failure::bounds_retries(cause));
        self.committer.supersede(attempt, cause, reason, MoveDelta::NONE, failures).await
    }
}
