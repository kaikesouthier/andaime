//! Work is handed in on main as it is now.
//!
//! The gate merges main into it anyway. Done here, what does not fit together is found by the agent that
//! still knows its work, minutes and not a whole check later, and what the machine tries and checks at
//! `finish` is what will land.

use super::closing::AgentPlace;
use super::commit::commit_exec;
use super::finish::{FinishError, FinishTool};
use super::text;
use crate::git::{MAIN, full_sha};
use crate::run::host::task_dir;
use crate::run::{Caller, RunCtx, repo};
use andaime_agent::HostResult;
use andaime_store::TaskRow;

impl FinishTool {
    /// Merges main into the pushed work `sha` of `task` if it moved on, and pushes that. Returns the commit
    /// to go on with, or what the agent is told of files that both changed: the merge is left in its
    /// checkout for it to resolve. A merge that could not be made is left to the gate.
    ///
    /// # Errors
    /// The merge was made and could not be pushed: the next `finish` does that.
    pub(super) async fn on_new_main(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        place: &AgentPlace,
        sha: &str,
    ) -> Result<Result<String, HostResult>, FinishError> {
        let project = &ctx.settings.project;
        let moved = async {
            let main = ctx.repos.rev(project, MAIN).await?.filter(|main| full_sha(main) && full_sha(sha));
            let Some(main) = main else { return Ok(false) };
            Ok::<_, crate::git::GitError>(
                ctx.repos.has_commit(project, sha).await? && !ctx.repos.is_ancestor(project, &main, sha).await?,
            )
        };
        match moved.await {
            Ok(true) => {}
            Ok(false) => return Ok(Ok(sha.to_owned())),
            Err(error) => {
                tracing::warn!(task = %task.id, %error, "could not see whether main moved on");
                return Ok(Ok(sha.to_owned()));
            }
        }
        let dir = task_dir(&caller.agent, &task.id);
        let exec = repo::sync_exec(format!("{exec_id}.newmain"), &place.worker, &dir, MAIN, &caller.agent);
        let conflicts = match self.ask(exec, place, "the merge of main").await {
            Ok(answer) => repo::sync_conflicts(&answer.to_string()),
            Err(error) => {
                tracing::warn!(task = %task.id, %error, "could not bring the latest main to an agent");
                return Ok(Ok(sha.to_owned()));
            }
        };
        if !conflicts.is_empty() {
            return Ok(Err(HostResult::error(format!(
                "Error: the task is not finished. Main moved on while you worked, and both changed: {}. Its latest \
                 commit is being merged into your branch: resolve the conflicts in these files, keep what both are \
                 for, remove every conflict marker, run your tests, then call `finish` again.",
                conflicts.join(", ")
            ))));
        }
        let exec = commit_exec(caller, &format!("{exec_id}.merged"), task, &place.worker, "");
        let pushed = self.ask(exec, place, "the push of your work with the latest main").await?;
        Ok(match text(&pushed, "commit") {
            merged if full_sha(merged) => Ok(merged.to_owned()),
            _ => Ok(sha.to_owned()),
        })
    }
}
