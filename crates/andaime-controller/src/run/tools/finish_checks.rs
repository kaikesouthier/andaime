//! What `finish` runs before the gate does: the task's own test and the quick checks.

use super::closing;
use super::closing::{End, close};
use super::commit::COMMIT_TIMEOUT_SECS;
use super::finish::{FinishError, FinishTool, finished};
use crate::git::{MAIN, full_sha};
use crate::run::dispatch::landing;
use crate::run::host::task_dir;
use crate::run::prove::write;
use crate::run::prove::write::HandIn;
use crate::run::{Caller, RunCtx, RunEvent, preflight, repo};
use andaime_agent::HostResult;
use andaime_store::{CheckCacheEntry, TaskData, TaskRow};

impl FinishTool {
    /// Ends a task that writes the test of an outcome, or the list of them: that is kept in the
    /// store, and nothing of it reaches the gate or main.
    pub(super) async fn finish_test(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: TaskRow,
        end: End,
    ) -> Result<HostResult, FinishError> {
        let blocked = match &end {
            End::Blocked(reason) => Some(reason.as_str()),
            End::Done | End::Satisfied(_) => None,
        };
        let text = match write::hand_in(&self.link, ctx, (caller, exec_id), &task, blocked).await? {
            HandIn::Refused(why) => {
                return Ok(HostResult::error(format!("Error: the task is not finished: {why}")));
            }
            HandIn::Ended(text) => return Ok(finished(text)),
            HandIn::Kept(text) => text,
        };
        if let Some(refused) = close(ctx, caller, &task.id, &task.data).await? {
            return Ok(refused);
        }
        // No builder is to find it there.
        if let Err(error) = ctx.repos.delete_branch(&ctx.settings.project, &repo::task_branch(&task)).await {
            tracing::warn!(task = %task.id, %error, "could not delete the branch of a test or a list");
        }
        Ok(finished(text))
    }

    /// Runs the checks the project wants at `finish` ([`preflight`], opt-in) on a commit, given as
    /// its id, its worker and its branch. What they found goes into `data`. Infrastructure
    /// problems count as nothing found: the merge gate looks again. The cache entries are for
    /// the caller to store once the task enters the gate.
    ///
    /// # Errors
    /// The answer to the model when a check really failed: the task stays its own.
    pub(super) async fn quick_checks(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        task_id: &str,
        exec_id: &str,
        data: &mut TaskData,
        [sha, worker, branch]: [&str; 3],
    ) -> Result<Vec<CheckCacheEntry>, HostResult> {
        let gate = &ctx.settings.gate;
        let done_test_opted = preflight::runs_done_test(&ctx.settings, &data.done_test);
        let some = !gate.at_finish.is_empty() || ctx.settings.checks.iter().any(|c| c.pre_gate) || done_test_opted;
        if !gate.pre_gate || !some {
            return Ok(Vec::new());
        }
        let ask = preflight::Ask { caller, task_id, exec_id, data, sha, worker, branch };
        let outcome = preflight::run(ctx, &self.link, &ask).await;
        let cached = outcome.preflight().checks.iter().filter(|c| c.cached).count();
        tracing::info!(
            task = %task_id, state = outcome.state(), checks = outcome.preflight().checks.len(), cached,
            budget_ms = gate.pre_gate_timeout_secs.saturating_mul(1000), "finish preflight"
        );
        let (preflight, writes, tests) = match outcome {
            preflight::Outcome::Passed { preflight, writes, tests } => (preflight, writes, tests),
            preflight::Outcome::Unknown { preflight, tests } => (preflight, Vec::new(), tests),
            preflight::Outcome::Failed { preflight, error } => {
                if let Err(e) = ctx.store.record_preflight(task_id, &caller.agent, &preflight).await {
                    tracing::warn!(task = %task_id, error = %e, "could not record a failed preflight");
                }
                ctx.emit(RunEvent::Task { id: task_id.to_owned() });
                return Err(HostResult::error(error));
            }
        };
        data.tests = tests.or(data.tests);
        data.preflight = Some(preflight);
        Ok(writes)
    }

    /// Looks through the documents a research task wrote, before they may go to main without the
    /// gate.
    pub(super) async fn inspect(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        place: &closing::AgentPlace,
        sha: &str,
    ) -> Result<landing::Finding, FinishError> {
        let project = &ctx.settings.project;
        let unread = |e: crate::git::GitError| FinishError::State(format!("the repository could not be read: {e}"));
        let base = match ctx.repos.rev(project, MAIN).await.map_err(unread)? {
            Some(main) if full_sha(sha) && ctx.repos.has_commit(project, sha).await.map_err(unread)? => {
                ctx.repos.merge_base(project, &main, sha).await.map_err(unread)?
            }
            _ => None,
        };
        let Some(base) = base else {
            return Ok(landing::Finding::Unfit("the controller's repository does not have the commit".into()));
        };
        let input = repo::diff_input(&task_dir(&caller.agent, &task.id), &base, sha, landing::MAX_PATCH_BYTES);
        let exec = repo::repo_exec(format!("{exec_id}.diff"), &place.worker, input, COMMIT_TIMEOUT_SECS, &caller.agent);
        let answer = self.ask(exec, place, "the look at your files").await?;
        Ok(landing::inspect(&answer))
    }
}
