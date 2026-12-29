//! Main has the batch: the books of all its members say so, everybody hears it, and its branches go.

use super::landing::Landing;
use crate::run::RunEvent;
use crate::run::gate::GateError;
use crate::run::gate::attempt::{ms_since, record_gate_event};
use crate::run::gate::commit::outcome::LandOutcome;
use crate::run::repo::task_branch;
use andaime_store::{GateBatchEntryRow, Level};
use std::time::Instant;

impl Landing<'_> {
    /// Writes the terminal books of the batch and its members, all of them or none: its `commit` is on `main`. `began`:
    /// when this landing began to move main there, if it was this one that did.
    pub(super) async fn merged(
        &self,
        commit: &str,
        main: &str,
        began: Option<Instant>,
    ) -> Result<LandOutcome, GateError> {
        let (committer, batch) = (self.committer, &self.batch);
        let (store, metrics) = (&committer.ctx.store, &committer.metrics);
        // Before the books: they end the batch, and one that ended takes no times any more.
        if let Some(began) = began {
            let mut timings = batch.timings;
            timings.landing_ms = ms_since(began);
            let _ = store.gate_batch_timings(batch.id, &timings).await;
        }
        let verdict = batch.main_test.clone().filter(|m| m.commit == commit && main == commit);
        let Some(ready) = store.gate_batch_merged(batch.id, commit, batch.sample, verdict.as_ref()).await? else {
            self.tell_refused().await;
            return Ok(LandOutcome::Refused { reason: "the batch terminal store write was refused".into() });
        };
        metrics.record_batch_landed(self.entries.len());
        if began.is_some() {
            metrics.record_cas_win();
        }
        self.note_binding(commit).await;
        for entry in &self.entries {
            self.member_merged(entry, commit).await?;
        }
        for id in &ready {
            committer.ctx.emit(RunEvent::Task { id: id.clone() });
        }
        committer.ctx.emit(RunEvent::Gate);
        committer.delete_batch_branches(batch.id).await;
        Ok(LandOutcome::Merged { commit: commit.to_owned(), ready })
    }

    async fn tell_refused(&self) {
        let subject = self.entries.first().map_or("gate", |e| e.task_id.as_str());
        let title = format!("The gate could not write the batch merge books for batch {}", self.batch.id);
        let detail = "the compare-and-swap moved main, but the conditional gate/task rows refused".to_owned();
        record_gate_event(&self.committer.ctx, Level::Bad, subject, title, detail).await;
    }

    /// Explicit separate tree binding (audit P0-08): per-entry verdicts stay bound to each
    /// member's individually checked attempt commit/tree; only the batch integration checks
    /// and project done-test bind to the combined tree. Recorded here and in `gate_batch.binding`.
    async fn note_binding(&self, commit: &str) {
        let (id, tree) = (self.batch.id, self.batch.tree_sha.as_deref().unwrap_or(""));
        let detail = format!(
            "batch {id} landed {commit}: per-entry checks, task done-test and audit remain bound to each member's check tree (gate_batch_entry.attempt_tree_sha); batch integration checks and project done-test bind to the combined tree {tree}"
        );
        let title = "gate.batch_separate_binding".to_owned();
        record_gate_event(&self.committer.ctx, Level::Note, &format!("batch-{id}"), title, detail).await;
    }

    /// Tells everybody that the member `entry` is on main, and removes its branches.
    async fn member_merged(&self, entry: &GateBatchEntryRow, commit: &str) -> Result<(), GateError> {
        let committer = self.committer;
        let Some(task) = committer.ctx.store.task(&entry.task_id).await? else { return Ok(()) };
        tracing::info!(task = %task.id, %commit, batch = self.batch.id, "the gate merged a task: main moved");
        let title = format!("{} merged", task.id);
        record_gate_event(&committer.ctx, Level::Info, &task.id, title, task.title.clone()).await;
        committer.ctx.emit(RunEvent::Task { id: task.id.clone() });
        committer.metrics.record_attempt_merged();
        committer.delete_branch(&task_branch(&task)).await;
        committer.delete_entry_branches_by_id(&task.id, entry.gate_id).await;
        Ok(())
    }
}
