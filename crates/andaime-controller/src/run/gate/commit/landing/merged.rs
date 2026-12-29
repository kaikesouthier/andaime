//! Main has the merge: the books say so, everybody hears it, and its branches go.

use crate::run::RunEvent;
use crate::run::gate::GateError;
use crate::run::gate::attempt::record_gate_event;
use crate::run::gate::commit::GateCommitter;
use crate::run::gate::commit::outcome::LandOutcome;
use crate::run::gate::commit::standing::Standing;
use crate::run::repo::task_branch;
use andaime_store::{GateRow, Level, TaskRow};

impl GateCommitter {
    /// Finalizes books for a candidate already on main (crash after CAS, or recovered landing):
    /// never moves main, writes the verdict for `main` only when it matches the
    /// candidate's recorded verdict, emits events and deletes branches.
    pub(in crate::run::gate::commit) async fn finalize(
        &self,
        at: &Standing,
        main: &str,
    ) -> Result<LandOutcome, GateError> {
        let (Some(commit), Some(_tree)) = (&at.attempt.merged_sha, &at.attempt.tree_sha) else {
            return Ok(LandOutcome::Superseded { reason: "the attempt has no recorded candidate".into() });
        };
        self.merged(at, commit, main, false).await
    }

    /// Writes the terminal books of an attempt whose `commit` is on `main`, all of them or none. `moved`: whether this
    /// landing moved main there.
    pub(super) async fn merged(
        &self,
        at: &Standing,
        commit: &str,
        main: &str,
        moved: bool,
    ) -> Result<LandOutcome, GateError> {
        let Standing { attempt, entry, task } = at;
        let mut data = task.data.clone();
        if attempt.task_tests.is_some() {
            data.tests = attempt.task_tests;
        }
        let main_verdict = attempt.main_test.clone().filter(|m| m.commit == main);
        let Some(ready) = self
            .ctx
            .store
            .gate_attempt_merged(
                attempt.id,
                entry.id,
                &task.id,
                &attempt.checks,
                commit,
                &data,
                attempt.sample,
                main_verdict.as_ref(),
            )
            .await?
        else {
            let main_has_it = if moved { "the compare-and-swap moved main" } else { "the candidate was on main" };
            let title = format!("The gate could not write the merge books for {}", task.id);
            let detail = format!("{main_has_it}, but the conditional gate/task rows refused");
            record_gate_event(&self.ctx, Level::Bad, &task.id, title, detail).await;
            return Ok(LandOutcome::Refused { reason: "the terminal store write was refused".into() });
        };
        self.emit_merged(entry, task, commit, &ready, moved).await;
        Ok(LandOutcome::Merged { commit: commit.to_owned(), ready })
    }

    async fn emit_merged(&self, entry: &GateRow, task: &TaskRow, commit: &str, ready: &[String], cas_win: bool) {
        tracing::info!(task = %task.id, %commit, unblocked = ready.len(), "the gate merged a task: main moved");
        let title = format!("{} merged", task.id);
        record_gate_event(&self.ctx, Level::Info, &task.id, title, task.title.clone()).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        for id in ready {
            self.ctx.emit(RunEvent::Task { id: id.clone() });
        }
        self.ctx.emit(RunEvent::Gate);
        self.delete_branch(&task_branch(task)).await;
        self.delete_entry_branches(task, entry).await;
        self.metrics.record_attempt_merged();
        if cas_win {
            self.metrics.record_cas_win();
        }
    }
}
