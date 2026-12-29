//! One merge of a batch: asked of the worker, and held against the controller's own repository.

use super::super::outcome::{BatchOutcome, infra};
use super::super::site::{Batch, Combined};
use super::Onto;
use super::member::Member;
use crate::run::gate::attempt::{MergeExpect, MergeVerdict, assess_merge, ms_since, strings, text};
use crate::run::gate::{GateError, left_out};
use crate::run::repo;
use serde_json::Value;
use std::time::Instant;

impl Batch<'_> {
    /// Has the worker merge `member` and push that to `step_branch`. `None`: it does not merge, and left the batch.
    pub(super) async fn merge(
        &mut self,
        member: &Member,
        onto: &Onto,
        step_branch: &str,
    ) -> Result<Option<Combined>, BatchOutcome> {
        self.may_ask().await?;
        let (project, dir) = (&self.ctx.settings.project, &self.row.checkout_dir);
        let message = format!("Merge {} (batch {})", member.branch, self.row.id);
        let input = repo::merge_input(project, dir, &member.branch, &onto.branch, step_branch, &message);
        let started = Instant::now();
        // By its rank: another member may have been at this step before.
        let answer = self.repo(&format!("merge{}", member.entry.rank), "merge", input).await?;
        self.timings.merge_ms = self.timings.merge_ms.saturating_add(ms_since(started));
        if answer.get("merged").and_then(Value::as_bool) != Some(true) {
            self.leaves_conflict(member, strings(answer.get("conflicts"))).await?;
            return Ok(None);
        }
        let merged = self.assessed(member, onto, step_branch, &answer).await?;
        if self.step() == 0 && !self.on_main().await {
            return Err(self.stale().await);
        }
        Ok(Some(merged))
    }

    /// Goes on without `member`, which does not merge in `files`.
    async fn leaves_conflict(&mut self, member: &Member, files: Vec<String>) -> Result<(), BatchOutcome> {
        let before = self.entries.get(..self.step()).unwrap_or_default();
        let left = left_out::leaves(self.ctx, &member.entry, before, files.clone()).await.map_err(infra)?;
        if self.goes_on_without(left).await? {
            Ok(())
        } else if self.step() == 0 {
            Err(BatchOutcome::Conflict { files })
        } else {
            Err(self.fails("invalid_state", "the batch changed while its step merged"))
        }
    }

    /// Holds what the worker says of its merge against the controller's own repository.
    async fn assessed(
        &self,
        member: &Member,
        onto: &Onto,
        step_branch: &str,
        answer: &Value,
    ) -> Result<Combined, BatchOutcome> {
        let head = member.entry.task_head_sha.as_str();
        let expect = MergeExpect {
            base: Some(&onto.commit),
            head: Some(head),
            gate_branch: step_branch,
            branch: &member.branch,
            branch_before: Some(head),
        };
        let reason = match assess_merge(self.ctx, &expect, answer).await.map_err(infra)? {
            MergeVerdict::Accepted(found) if found.no_op => {
                let reason = format!("the batch step merge of {} was a no-op", member.entry.task_id);
                return Err(self.fails("task_branch_changed", reason));
            }
            MergeVerdict::Accepted(found) => return Ok(Combined { commit: found.commit, tree: found.tree }),
            MergeVerdict::BranchMoved(reason) => return Err(self.fails("task_branch_changed", reason)),
            MergeVerdict::Invalid(reason) => reason,
        };
        let no_op = answer.get("no_op").and_then(Value::as_bool) == Some(true)
            || text(answer, "commit").as_deref() == Some(onto.commit.as_str());
        if no_op {
            return Err(self.fails("no_op_member", format!("the batch step merge was a no-op: {reason}")));
        }
        // Another batch landed before the worker fetched main: that is nobody's fault.
        if self.step() == 0 && !self.on_main().await {
            return Err(self.stale().await);
        }
        Err(BatchOutcome::Infra(GateError::Worker(reason)))
    }
}
