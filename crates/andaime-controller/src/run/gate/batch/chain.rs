//! The merges of a batch: main and each member's branch in turn, one step on the other, until one commit has
//! everybody's work.

mod member;
mod merge;

use super::outcome::{BatchOutcome, infra};
use super::site::{Batch, Combined};
use crate::git::{MAIN, full_sha};
use crate::run::gate::left_out;
use crate::run::repo;
use andaime_store::BatchLeftOut;
use member::Member;

/// What a member is merged onto: main, or the step before.
struct Onto {
    commit: String,
    branch: String,
}

/// The branch that a step is pushed to.
struct StepBranch {
    name: String,
    /// Whether the step had begun already when the gate was stopped.
    resumed: bool,
}

impl Batch<'_> {
    /// Merges the members that are not merged yet, on from the step that the store has. Who cannot be merged, or
    /// has nothing to merge, leaves the batch: its row and its entries are then as they are without them.
    pub(super) async fn chain(&mut self) -> Result<(), BatchOutcome> {
        while self.step() < self.entries.len() {
            self.merge_next().await?;
        }
        Ok(())
    }

    /// The member whose turn it is, by its place.
    fn step(&self) -> usize {
        self.row.step as usize
    }

    /// The batch fails at the step it is at.
    fn fails(&self, cause: &'static str, reason: impl Into<String>) -> BatchOutcome {
        BatchOutcome::Failed { step: Some(self.step()), reason: reason.into(), cause }
    }

    async fn merge_next(&mut self) -> Result<(), BatchOutcome> {
        self.grounded().await?;
        let member = self.member().await?;
        let commit =
            if self.step() == 0 { self.row.base_sha.clone() } else { self.row.head_sha.clone().unwrap_or_default() };
        // A member already contained in the chain (a zero-commit branch, or work that main or a
        // member before it has) is not a merge step: the batch goes on without it.
        if self.contained(&member.entry.task_head_sha, &commit).await? {
            return self.leaves_contained(&member, &commit).await;
        }
        let onto = self.onto(commit).await?;
        let branch = self.begin_step().await?;
        let pushed = if branch.resumed { self.pushed_before(&member, &onto, &branch.name).await } else { None };
        let merged = match pushed {
            Some(merged) => Some(merged),
            None => self.merge(&member, &onto, &branch.name).await?,
        };
        match merged {
            Some(merged) => self.record(&merged, &branch.name).await,
            None => Ok(()),
        }
    }

    /// Whether the next member can be merged now: the first one with the branch main itself, the others with the
    /// step before.
    async fn grounded(&self) -> Result<(), BatchOutcome> {
        self.may_ask().await?;
        let grounded = if self.step() == 0 { self.on_main().await } else { self.stands().await };
        if grounded { Ok(()) } else { Err(self.stale().await) }
    }

    /// Whether `commit` has the work at `head` already.
    async fn contained(&self, head: &str, commit: &str) -> Result<bool, BatchOutcome> {
        let (repos, project) = (&self.ctx.repos, &self.ctx.settings.project);
        if head == commit {
            return Ok(true);
        }
        if !full_sha(head) || !full_sha(commit) {
            return Ok(false);
        }
        let has_head = repos.has_commit(project, head).await.map_err(infra)?;
        let has_commit = repos.has_commit(project, commit).await.map_err(infra)?;
        Ok(has_head && has_commit && repos.is_ancestor(project, head, commit).await.map_err(infra)?)
    }

    async fn leaves_contained(&mut self, member: &Member, commit: &str) -> Result<(), BatchOutcome> {
        let entry = &member.entry;
        let left = BatchLeftOut {
            task_id: entry.task_id.clone(),
            gate_id: entry.gate_id,
            attempt_id: entry.attempt_id,
            with: self.entries.iter().take(self.step()).map(|e| e.task_id.clone()).collect(),
            ..BatchLeftOut::default()
        };
        if self.goes_on_without(left).await? {
            return Ok(());
        }
        let (who, at) = (&entry.task_id, repo::short_commit(commit));
        Err(self.fails("no_op_member", format!("the member {who} is already contained in {at} (no-op merge)")))
    }

    /// Goes on without the member that `left`. False when nobody would be in it any more.
    async fn goes_on_without(&mut self, left: BatchLeftOut) -> Result<bool, BatchOutcome> {
        left_out::go_on_without(self.ctx, &mut self.row, &mut self.entries, left).await.map_err(infra)
    }

    /// Where the member is merged onto, which is at `commit`: main, or the branch of the step before, which has to be
    /// there still.
    async fn onto(&self, commit: String) -> Result<Onto, BatchOutcome> {
        if self.step() == 0 {
            return Ok(Onto { commit, branch: MAIN.to_owned() });
        }
        let branch = if self.row.branch_pending { &self.row.prev_branch } else { &self.row.branch };
        if commit.is_empty() || branch.is_empty() {
            return Err(self.fails("invalid_state", "the batch chain has no previous step"));
        }
        if self.branch_head(branch).await.as_deref() != Some(commit.as_str()) {
            let reason = format!("the batch step branch {branch} no longer points at the recorded commit {commit}");
            return Err(self.fails("invalid_state", reason));
        }
        Ok(Onto { commit, branch: branch.clone() })
    }

    async fn branch_head(&self, branch: &str) -> Option<String> {
        self.ctx.repos.rev(&self.ctx.settings.project, branch).await.ok().flatten()
    }

    /// Stores the branch that the step will push before the merge is asked for (P0-09), unless it is stored
    /// already.
    async fn begin_step(&self) -> Result<StepBranch, BatchOutcome> {
        if self.row.branch_pending {
            return Ok(StepBranch { name: self.row.branch.clone(), resumed: true });
        }
        let name = repo::batch_step_branch(self.row.id, self.step());
        if self.ctx.store.gate_batch_begin_step(self.row.id, self.row.step, &name).await.map_err(infra)? {
            Ok(StepBranch { name, resumed: false })
        } else {
            Err(self.fails("invalid_state", "the batch changed concurrently"))
        }
    }

    /// Crash-after-push-before-record: if the stored pending branch already holds a verified
    /// merge commit with the expected parents, it is adopted instead of merging again.
    async fn pushed_before(&self, member: &Member, onto: &Onto, branch: &str) -> Option<Combined> {
        let (repos, project) = (&self.ctx.repos, &self.ctx.settings.project);
        let commit = self.branch_head(branch).await.filter(|commit| full_sha(commit))?;
        if !repos.has_commit(project, &commit).await.unwrap_or(false) {
            return None;
        }
        let parents = repos.parents(project, &commit).await.unwrap_or_default();
        if parents != [onto.commit.as_str(), member.entry.task_head_sha.as_str()] {
            return None;
        }
        let tree = repos.tree(project, &commit).await.ok()?;
        Some(Combined { commit, tree })
    }

    /// Stores the step that `merged` is, and goes on to the next one.
    async fn record(&mut self, merged: &Combined, branch: &str) -> Result<(), BatchOutcome> {
        let (store, id) = (&self.ctx.store, self.row.id);
        let Combined { commit, tree } = merged;
        let recorded = store.gate_batch_record_step(id, self.row.step, commit, branch, tree, &self.worker).await;
        if !recorded.map_err(infra)? {
            return Err(self.fails("invalid_state", "the batch changed while its step merged"));
        }
        let _ = store.gate_batch_timings(id, &self.timings).await;
        let row = store.gate_batch(id).await.map_err(infra)?;
        self.row = row.ok_or_else(|| self.fails("invalid_state", "the batch disappeared"))?;
        Ok(())
    }
}
