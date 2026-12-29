//! The overseer ends the run, once nothing is open.

use super::{arg, failed, offers_finish_run};
use crate::run::RunCtx;
use crate::run::done::{Finish, declare, short};
use crate::run::prove::all_work;
use andaime_agent::HostResult;
use andaime_store::RunEnd;
use serde_json::Value;

/// `finish_run`: ends a run without a done-test, refused while a task is open. A call repeated
/// after a restart finds the run done and ends nothing twice.
pub(super) async fn finish_run(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let summary = arg(args, "summary")?;
    if !offers_finish_run(&ctx.settings) {
        return Err(HostResult::error(
            "Error: this project has a done-test: the run is done when it passes on main with no task open.",
        ));
    }
    // A project without a repository ends on no commit.
    let commit = match ctx.repos.rev(&ctx.settings.project, crate::git::MAIN).await {
        Ok(commit) => commit,
        Err(crate::git::GitError::NoRepo(_)) => None,
        Err(e) => {
            tracing::error!(error = %e, "finish_run could not read main");
            return Err(HostResult::error("Error: the controller could not read main now; try again."));
        }
    };
    let main = commit.as_deref().unwrap_or_default();
    if let Some(Err(open)) = all_work(ctx, main).await.map_err(|e| failed(&e))? {
        return Err(HostResult::error(format!(
            "Error: the run ends when every outcome works on main, and these do not or were not tried on it: {open}. \
             Finish the review instead."
        )));
    }
    let at = commit.as_deref().map_or_else(|| "main has no commit".to_owned(), |c| format!("main at {}", short(c)));
    let finish = Finish {
        commit,
        summary: summary.to_owned(),
        detail: format!("The overseer finished the run, {at}: {summary}"),
    };
    match declare(ctx, finish).await.map_err(|e| failed(&e))? {
        RunEnd::Done(_) => {
            ctx.store.add_review(ctx.run_id, summary).await.map_err(|e| failed(&e))?;
            Ok(HostResult::ending("The run is done."))
        }
        RunEnd::AlreadyDone(_) => Ok(HostResult::ending("The run is done.")),
        RunEnd::Open(open) => {
            let n = open.len();
            let listed: Vec<&str> = open.iter().take(10).map(String::as_str).collect();
            let more = if n > listed.len() { ", …" } else { "" };
            Err(HostResult::error(format!(
                "Error: {n} task(s) are still open ({}{more}). The run can end only when every task is merged or \
                 replaced: let them finish, or split or re-plan what is stuck, then finish the review.",
                listed.join(", ")
            )))
        }
        RunEnd::Missing => Err(HostResult::error("Error: the run is not in the store.")),
    }
}
