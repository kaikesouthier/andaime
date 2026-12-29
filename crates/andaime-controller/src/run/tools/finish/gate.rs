//! The last steps of a build task: its branch has something to merge, and it enters the merge gate.

use super::commit::Work;
use super::ending::Ending;
use super::{FinishError, Over, finished};
use crate::git::{MAIN, full_sha};
use crate::run::RunEvent;
use crate::run::tools::closing::{close, landed, outside_lease, refusal};
use andaime_agent::HostResult;
use andaime_store::{CheckCacheEntry, FinishOutcome, FinishTo, Level, NewEvent, StoreError};

/// A commit as it is named to an agent.
fn shortened(sha: &str) -> String {
    sha.chars().take(10).collect()
}

impl Ending<'_> {
    /// A branch with nothing of its own is refused, for the model to say what it means by it,
    /// without opening a gate entry: whether main moved since the branch was cut makes no
    /// difference. A branch main took in already is finalized books-only as merged.
    pub(super) async fn brings_something(&self, work: &Work) -> Result<(), Over> {
        let Self { tool, ctx, caller, exec_id, task, data, .. } = self;
        let (repos, project, branch) = (&ctx.repos, &ctx.settings.project, work.branch.as_str());
        let Some((head, main)) = self.heads(branch).await else { return Ok(()) };
        let there = repos.is_ancestor(project, &head, &main).await.unwrap_or(false);
        let short = shortened(&head);
        if there && landed(ctx, &head, &main).await.unwrap_or(false) {
            return Err(Over::Told(self.already_merged(branch, &short).await?));
        }
        // What was committed and taken back again is nothing either.
        if there || repos.new_to(project, &main, &head).await.is_ok_and(|files| files.is_empty()) {
            let told = tool.changed_nothing(ctx, caller, exec_id, (task, data), (branch, &short)).await?;
            return Err(Over::Told(told));
        }
        Ok(())
    }

    /// The commits that `branch` and main are at, when the controller's repository can compare them.
    async fn heads(&self, branch: &str) -> Option<(String, String)> {
        let (repos, project) = (&self.ctx.repos, &self.ctx.settings.project);
        let head = repos.rev(project, branch).await.ok().flatten();
        let main = repos.rev(project, MAIN).await.ok().flatten();
        let (head, main) = head.zip(main).filter(|(head, main)| full_sha(head) && full_sha(main))?;
        repos.has_commit(project, &head).await.unwrap_or(false).then_some((head, main))
    }

    /// Closes a task whose `branch`, at the commit `short`, main took in already.
    async fn already_merged(&self, branch: &str, short: &str) -> Result<HostResult, Over> {
        let (ctx, task_id) = (self.ctx, &self.task.id);
        if let Some(refused) = close(ctx, self.caller, task_id, &self.data).await? {
            return Ok(refused);
        }
        if let Err(e) = ctx.repos.delete_branch(&ctx.settings.project, branch).await {
            tracing::warn!(branch = %branch, error = %e, "could not delete an already-merged task branch");
        }
        let event = NewEvent {
            level: Level::Info,
            kind: "gate",
            subject: task_id.clone(),
            title: format!("{task_id} already merged: branch head {short} is in main"),
            detail: format!("The task branch {branch} is already contained in main; no gate attempt was needed."),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task_id, error = %e, "could not record the already-merged event");
        }
        Ok(finished(format!("Finished: {task_id} is already merged in main ({short}).")))
    }

    /// See [`FinishTool::quick_checks`](super::FinishTool::quick_checks).
    pub(super) async fn quick_checks(&mut self, work: &Work, sha: &str) -> Result<Vec<CheckCacheEntry>, Over> {
        let Self { tool, ctx, caller, exec_id, .. } = *self;
        let commit = [sha, &work.place.worker, &work.branch];
        let checked = tool.quick_checks(ctx, caller, &self.task.id, exec_id, &mut self.data, commit).await;
        checked.map_err(Over::Told)
    }

    /// Checks the work, now at the commit `sha`, and gives it to the gate.
    pub(super) async fn enter_gate(&mut self, work: &Work, sha: &str, aside: &str) -> Result<HostResult, Over> {
        let cache_writes = self.quick_checks(work, sha).await?;
        self.give_to_gate().await?;
        self.keep_checks(&cache_writes).await;
        self.ctx.emit(RunEvent::Task { id: self.task.id.clone() });
        self.ctx.emit(RunEvent::Gate);
        let short = shortened(sha);
        Ok(finished(format!("Finished: your work is committed ({short}) and waits in the merge gate.{aside}")))
    }

    /// The task may have moved on while the commit ran: it enters the gate only if it is
    /// still this agent's, in the same transaction that checks.
    async fn give_to_gate(&self) -> Result<(), Over> {
        let (ctx, id, policy) = (self.ctx, &self.task.id, self.ctx.settings.lease_policy);
        match ctx.store.finish_task(ctx.run_id, id, &self.caller.agent, &self.data, FinishTo::Gate, policy).await {
            Ok(FinishOutcome::Done(_)) => Ok(()),
            // Defensive: the pre-check ran before the commit. Nothing enters the gate; the
            // pushed commit is harmless and idempotent on the next `finish`.
            Ok(refused) => Err(Over::Told(refusal(ctx, id, refused).await?)),
            Err(StoreError::LeaseOutside { files }) => Err(Over::Told(outside_lease(&files))),
            Err(e) => Err(FinishError::Store(e).into()),
        }
    }

    /// Keeps what the quick checks found, for the gate not to run them again.
    async fn keep_checks(&self, found: &[CheckCacheEntry]) {
        let task_id = &self.task.id;
        for entry in found {
            if let Err(e) = self.ctx.store.gate_cache_put(entry).await {
                tracing::warn!(task = %task_id, slot = %entry.slot, error = %e, "could not store a preflight cache entry");
            } else {
                tracing::debug!(task = %task_id, slot = %entry.slot, "gate cache put");
            }
        }
    }
}
