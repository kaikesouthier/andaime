//! The merge that an attempt checks: the one it recorded before, or a new one.

use super::merge::{MergeExpect, MergeVerdict, assess_merge, verify_candidate};
use super::notes::{base_counts, persist_progress};
use super::site::Attempt;
use super::verdict::{strings, text};
use super::{AttemptOutcome, ms_since, superseded_not_running};
use crate::git::{MAIN, full_sha};
use crate::run::gate::GateError;
use crate::run::gate::below::{self, Start};
use crate::run::repo;
use crate::run::repo::task_branch;
use serde_json::Value;
use std::time::Instant;

/// The task's work merged into main, or into the work it builds on.
pub(in crate::run::gate) struct Candidate {
    pub(in crate::run::gate) base: String,
    pub(in crate::run::gate) head: String,
    pub(in crate::run::gate) commit: String,
    pub(in crate::run::gate) tree: String,
}

/// What a new merge is made of.
struct Parts {
    /// The task's branch, and where it was before the merge was asked for.
    branch: String,
    before: Option<String>,
    /// The branch it is merged into: main, or that of the work it builds on.
    onto: String,
}

fn branch_changed(reason: String) -> AttemptOutcome {
    AttemptOutcome::Superseded { cause: "task_branch_changed", reason }
}

impl Attempt<'_> {
    /// Has the merge made, and records it. One that is recorded already only has to be there still.
    pub(super) async fn candidate(&mut self) -> Result<Candidate, AttemptOutcome> {
        let row = &self.row;
        if let (Some(base), Some(head), Some(commit), Some(tree)) =
            (row.base_sha.clone(), row.task_head_sha.clone(), row.merged_sha.clone(), row.tree_sha.clone())
        {
            let on = Candidate { base, head, commit, tree };
            self.still_there(&on).await?;
            Ok(on)
        } else {
            self.merge().await
        }
    }

    async fn still_there(&self, on: &Candidate) -> Result<(), AttemptOutcome> {
        let branch = task_branch(&self.task);
        let head = self.branch_head(&branch).await?;
        if head.as_deref() != Some(on.head.as_str()) {
            return Err(branch_changed(format!("the task branch {branch} moved while the attempt ran")));
        }
        verify_candidate(self.ctx, on, &self.row.gate_branch, &branch).await
    }

    async fn branch_head(&self, branch: &str) -> Result<Option<String>, AttemptOutcome> {
        let head = self.ctx.repos.rev(&self.ctx.settings.project, branch).await;
        head.map_err(|e| AttemptOutcome::Infra(e.into()))
    }

    async fn merge(&mut self) -> Result<Candidate, AttemptOutcome> {
        self.may_ask().await?;
        let branch = task_branch(&self.task);
        let before = self.branch_head(&branch).await?;
        let onto = match below::start(self.ctx, &self.task).await.map_err(AttemptOutcome::Infra)? {
            Start::Main => MAIN.to_owned(),
            Start::Lower(lower) => lower.branch,
            Start::Not => {
                let (cause, reason) = below::moved(&self.task).unwrap_or((below::MOVED, String::new()));
                return Err(AttemptOutcome::Superseded { cause, reason });
            }
        };
        let parts = Parts { branch, before, onto };
        let started = Instant::now();
        let merged = self.merged(&parts).await?;
        let on = self.assessed(&parts, &merged).await?;
        let (ctx, id) = (self.ctx, self.row.id);
        match ctx.store.attempt_record_candidate(id, &on.base, &on.head, &on.commit, &on.tree).await {
            Ok(true) => {}
            Ok(false) => return Err(superseded_not_running()),
            Err(e) => return Err(AttemptOutcome::Infra(e.into())),
        }
        base_counts(ctx, &self.task, &on.base, &on.commit).await?;
        // In the row, for what the attempt stores later goes on from there.
        let row = &mut self.row;
        row.timings.merge_ms = row.timings.merge_ms.saturating_add(ms_since(started));
        persist_progress(ctx, id, &row.checks, row.audits, row.no_verdicts, &row.timings).await?;
        Ok(on)
    }

    /// Has the worker merge, and gives back what it says of the merge it made.
    async fn merged(&self, Parts { branch, onto, .. }: &Parts) -> Result<Value, AttemptOutcome> {
        let (project, dir) = (&self.ctx.settings.project, &self.row.checkout_dir);
        let message = format!("Merge {branch}: {}", self.task.title);
        let input = repo::merge_input(project, dir, branch, onto, &self.row.gate_branch, &message);
        let out = self.on_repo(self.exec_id("merge"), input).await?;
        let merged = match repo::repo_answer("merge", &out) {
            Ok(v) => v,
            Err(why) if why.contains("is not in the repository") && why.contains("branch") => {
                return Err(branch_changed(format!("the task branch {branch} is not in the repository: {why}")));
            }
            Err(why) => return Err(AttemptOutcome::Infra(GateError::Worker(why))),
        };
        if merged.get("merged").and_then(Value::as_bool) == Some(true) {
            return Ok(merged);
        }
        let files = strings(merged.get("conflicts"));
        Err(match text(&merged, "base") {
            Some(base) if full_sha(&base) => AttemptOutcome::Conflict { base, onto: onto.clone(), files },
            _ => AttemptOutcome::Infra(GateError::Worker(format!(
                "the merge conflict answered without a base commit: {merged}"
            ))),
        })
    }

    /// Holds what the worker says of its merge against the controller's own repository.
    async fn assessed(&self, parts: &Parts, merged: &Value) -> Result<Candidate, AttemptOutcome> {
        // The base of a merge onto main has to be main's. One onto other work has to be that work.
        let lower = if parts.onto == MAIN { None } else { text(merged, "base") };
        if let Some(base) = &lower {
            base_counts(self.ctx, &self.task, base, "").await?;
        }
        let expect = MergeExpect {
            base: lower.as_deref(),
            head: None,
            gate_branch: &self.row.gate_branch,
            branch: &parts.branch,
            branch_before: parts.before.as_deref(),
        };
        match assess_merge(self.ctx, &expect, merged).await.map_err(AttemptOutcome::Infra)? {
            MergeVerdict::Accepted(found) => {
                Ok(Candidate { base: found.base, head: found.head, commit: found.commit, tree: found.tree })
            }
            MergeVerdict::BranchMoved(reason) => Err(branch_changed(reason)),
            MergeVerdict::Invalid(reason) => Err(AttemptOutcome::Superseded { cause: "worker_fault", reason }),
        }
    }

    /// Sends the task back if `on` changes what belongs to the owner. It is not looked at any further then: no
    /// check could make it right.
    pub(super) async fn leaves_owners_files(&self, on: &Candidate) -> Result<(), AttemptOutcome> {
        let (ctx, project) = (self.ctx, &self.ctx.settings.project);
        let changed = ctx.repos.changed_files(project, &on.base, &on.commit).await;
        let changed = changed.map_err(|e| AttemptOutcome::Infra(e.into()))?;
        let mut reason = crate::run::reads::more_than_answers(&ctx.settings, &changed);
        if reason.is_none() {
            let kept_out = crate::brief::keeps_out(&ctx.store, project, &ctx.settings.gate.owned, &changed).await;
            reason = kept_out.map_err(|e| AttemptOutcome::Infra(e.into()))?;
        }
        match reason {
            Some(reason) => {
                Err(AttemptOutcome::SentBack { checks: self.row.checks.clone(), reason, cause: "owners_file" })
            }
            None => Ok(()),
        }
    }
}
