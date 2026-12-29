//! The work is committed on the task's branch, and what belongs beside it is laid there.

use super::closing::agent_place;
use super::{text, too_big};
use crate::git::{MAIN, full_sha};
use crate::run::host::{WorkerLink, task_dir};
use crate::run::{Caller, RunCtx, repo};
use andaime_store::{NewExec, TaskRow};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// How long a commit and push may take on the worker, in seconds.
pub(super) const COMMIT_TIMEOUT_SECS: u32 = 600;
/// How long files laid beside its work may take.
const LAY_SECS: u32 = 60;

/// The id of the commit that the call `exec_id` begins with.
pub(crate) fn commit_id(exec_id: &str) -> String {
    format!("{exec_id}.commit")
}

/// The commit and push of what the agent's checkout of `task` holds. It is the agent's call too:
/// it runs in the agent's sandbox, or not at all.
pub(super) fn commit_exec(caller: &Caller, exec_id: &str, task: &TaskRow, worker: &str, summary: &str) -> NewExec {
    let id = &task.id;
    let message =
        if summary.is_empty() { format!("{id}: {}", task.title) } else { format!("{id}: {}\n\n{summary}", task.title) };
    let input = repo::commit_input(&task_dir(&caller.agent, id), &repo::task_branch(task), &message, &caller.agent);
    repo::repo_exec(commit_id(exec_id), worker, input, COMMIT_TIMEOUT_SECS, &caller.agent)
}

/// An agent's work as it was committed and pushed.
pub(crate) struct Committed {
    pub(crate) sha: String,
    pub(crate) worker: String,
    /// What the agent is told with whatever comes of it: the files it has and the commit has not.
    pub(crate) note: String,
}

/// Commits and pushes the agent's work as it is now, without ending its task.
///
/// # Errors
/// What the agent is told: what stands in the way of a commit, or what was left out of it.
pub(crate) async fn commit_work(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    caller: &Caller,
    exec_id: &str,
    task: &TaskRow,
    summary: &str,
) -> Result<Committed, String> {
    let place = agent_place(ctx, caller).await.map_err(|e| e.to_string())?;
    let exec = commit_exec(caller, exec_id, task, &place.worker, summary);
    let out = link
        .run(exec, place.sandbox, &CancellationToken::new())
        .await
        .map_err(|e| format!("the commit got no result: {e}"))?;
    if out.is_error {
        return Err(format!("your work could not be committed:\n{}", out.content));
    }
    let answer: Value = serde_json::from_str(&out.content).unwrap_or(Value::Null);
    let note = too_big::told(ctx, caller, &task.id, &answer).await.map_err(|e| e.to_string())??;
    match text(&answer, "commit") {
        sha if full_sha(sha) => Ok(Committed { sha: sha.to_owned(), worker: place.worker, note }),
        _ => Err("the commit named no commit".to_owned()),
    }
}

/// Runs `command` in the agent's checkout, to lay something there beside its work.
///
/// # Errors
/// Why it could not.
pub(crate) async fn lay_beside(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    caller: &Caller,
    exec_id: &str,
    (task, command): (&TaskRow, &str),
) -> Result<(), String> {
    let place = agent_place(ctx, caller).await.map_err(|e| e.to_string())?;
    let (input, timeout) = repo::shell_input(command, LAY_SECS);
    let exec = NewExec {
        id: Some(format!("{exec_id}.lay")),
        worker_id: place.worker,
        tool: "shell".into(),
        input,
        cwd: Some(task_dir(&caller.agent, &task.id)),
        timeout_secs: u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX),
        requested_by: caller.agent.clone(),
    };
    let out = link.run(exec, place.sandbox, &CancellationToken::new()).await.map_err(|e| e.to_string())?;
    let failed = out.is_error || out.metadata.get("exit_code").and_then(Value::as_i64).is_some_and(|code| code != 0);
    if failed { Err(repo::first_line(&out.content)) } else { Ok(()) }
}

/// The files a commit changed and main does not have so already: the controller's own diff of the pushed commit
/// (base main to head) when it holds that commit, otherwise the worker's reported list (fake links and
/// repository-less fixtures).
pub(super) async fn changed_files(ctx: &RunCtx, sha: &str, reported: Vec<String>) -> Vec<String> {
    if sha.is_empty() || !full_sha(sha) {
        return reported;
    }
    let project = &ctx.settings.project;
    match ctx.repos.has_commit(project, sha).await {
        Ok(true) => {}
        Ok(false) => return reported,
        Err(e) => {
            tracing::warn!(commit = %sha, error = %e, "could not check the commit in the repository; using the worker's file list");
            return reported;
        }
    }
    let main = match ctx.repos.rev(project, MAIN).await {
        Ok(Some(main)) => main,
        Ok(None) => return reported,
        Err(e) => {
            tracing::warn!(commit = %sha, error = %e, "could not read main; using the worker's file list");
            return reported;
        }
    };
    match ctx.repos.new_to(project, &main, sha).await {
        Ok(files) => files,
        Err(e) => {
            tracing::warn!(commit = %sha, error = %e, "could not diff the commit; using the worker's file list");
            reported
        }
    }
}
