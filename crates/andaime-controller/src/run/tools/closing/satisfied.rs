//! The end of a task that main satisfies already: how the machine finds out whether it does.

mod claim;

use super::{REASON_SHOWN, close, empty_branch};
use crate::git::{MAIN, full_sha};
use crate::run::control::quote;
use crate::run::gate::failure;
use crate::run::prove::ahead::FOUND_DONE;
use crate::run::prove::is_wrong;
use crate::run::repo::{self, short_commit};
use crate::run::tools::finish::{FinishError, FinishTool, finished};
use crate::run::{Caller, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolOutput;
use andaime_store::{Level, NewEvent, ProofResult, TaskData, TaskRow, TestCounts, check_done_test};
use claim::Claim;
use serde_json::{Value, json};

/// The end of a done-test's output kept in the task's result and given to the agent, in bytes.
const OUTPUT_KEPT: usize = 4096;

/// The changed files a checkout's status names, for a sentence: ` (a.py, b.py and 3 more)`, or
/// nothing where it names none (an older worker).
fn changed_files(status: &Value) -> String {
    const SHOWN: usize = 8;
    let named: Vec<&str> =
        status.get("changed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if named.is_empty() {
        return String::new();
    }
    let count = status.get("changed_count").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
    let shown = named.iter().take(SHOWN).copied().collect::<Vec<_>>().join(", ");
    match count.unwrap_or(named.len()).saturating_sub(SHOWN.min(named.len())) {
        0 => format!(" ({shown})"),
        more => format!(" ({shown} and {more} more)"),
    }
}

/// What the trials of an outcome on main say about a task that is to make a step of it work.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Tried {
    /// The step works there, or main moved since the last trial. The task may end: should the step still
    /// fail when the outcome is tried again, a new piece of work begins by itself.
    Ends,
    /// It was tried on this very main, and the step does not work; with what its agent is told.
    NotYet(String),
}

/// Looks up how the outcome that `task` works on did on main. `None`: it works on none, or it was never
/// tried.
pub(super) async fn tried_on_main(ctx: &RunCtx, task: &TaskRow) -> Result<Option<Tried>, FinishError> {
    let Some(id) = task.data.outcome.as_deref().filter(|_| task.writes_test().is_none()) else { return Ok(None) };
    if is_wrong(ctx, id).await? {
        return Ok(Some(Tried::Ends)); // what a wrong test says of main holds nobody up
    }
    let project = &ctx.settings.project;
    let Some(row) = ctx.store.outcomes(project).await?.into_iter().find(|r| r.id == id) else { return Ok(None) };
    let runs = ctx.store.proof_runs_on_main(project, id, row.mark_at).await?;
    let Some(last) = runs.iter().rfind(|r| r.run.result != ProofResult::Broken) else { return Ok(None) };
    let steps = u32::try_from(row.data.steps.len()).unwrap_or(u32::MAX);
    let wanted = task
        .title
        .strip_prefix(&format!("{id} step "))
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(step, _)| step.trim().parse::<u32>().ok())
        .map_or(steps, |step| step.min(steps));
    let main = ctx.repos.rev(project, MAIN).await.map_err(|e| unreadable(&e))?.unwrap_or_default();
    if last.run.green >= wanted || last.run.commit != main {
        return Ok(Some(Tried::Ends));
    }
    Ok(Some(Tried::NotYet(format!(
        "Error: main does not do it yet. The machine tried {id} on main at {}, which is main now, and step {} did not \
         work: {}\nFind out why the machine sees something else than you do, and mend that. If the test itself is \
         wrong, call `finish` with `outcome` = `blocked` and say what is wrong with it.",
        short_commit(&last.run.commit),
        last.run.green.saturating_add(1),
        quote(&last.run.detail, REASON_SHOWN)
    ))))
}

/// Why the done-test of `task` says nothing about this task, if it does not.
fn proves_nothing(ctx: &RunCtx, task: &TaskRow) -> Option<String> {
    let command = task.data.done_test.trim();
    if let Some(why) = failure::noop_done_test(command) {
        return Some(why.to_owned());
    }
    if let Some(problem) = check_done_test(&task.kind, command).problems.into_iter().next() {
        return Some(problem);
    }
    let settings = &ctx.settings;
    let general = settings.checks.iter().map(|c| c.command.as_str()).chain(settings.done_test.as_deref());
    general
        .map(str::trim)
        .any(|c| c == command)
        .then(|| "the done-test is the project's general check, which passes on any good main".to_owned())
}

/// Whether the done-test passed, as the gate judges it: it exited 0, and if it reports tests, at
/// least one ran and none failed. Otherwise why not.
fn judge(out: &ToolOutput, tests: Option<TestCounts>) -> Result<(), String> {
    let code = out.metadata.get("exit_code").and_then(Value::as_i64);
    if out.metadata.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return Err("it timed out".into());
    }
    match (code, tests) {
        (Some(0), _) if out.is_error => Err("it could not run".into()),
        (Some(0), Some(t)) if t.failed > 0 => Err(format!("{} test(s) failed", t.failed)),
        (Some(0), Some(t)) if t.passed == 0 => Err("it ran no test".into()),
        (Some(0), _) => Ok(()),
        (Some(code), _) => Err(format!("it exited with {code}")),
        (None, _) => Err("it did not run to its end".into()),
    }
}

/// The end of `text`, at most [`OUTPUT_KEPT`] bytes, on a character boundary.
fn tail(text: &str) -> &str {
    let text = text.trim_end();
    let mut at = text.len().saturating_sub(OUTPUT_KEPT);
    while !text.is_char_boundary(at) {
        at += 1;
    }
    text.get(at..).unwrap_or_default()
}

fn unreadable(e: &crate::git::GitError) -> FinishError {
    FinishError::State(format!("the repository could not be read: {e}"))
}

impl FinishTool {
    /// Ends a task its agent says is done on main already: runs the done-test there and closes
    /// the task without the gate when it passes.
    pub(in crate::run::tools) async fn satisfied(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        data: TaskData,
        reason: &str,
    ) -> Result<HostResult, FinishError> {
        let tried = tried_on_main(ctx, task).await?;
        if let Some(Tried::NotYet(told)) = &tried {
            return Ok(HostResult::error(told.clone()));
        }
        let suggested = task.suggested() || tried.is_some();
        if let Some(why) = proves_nothing(ctx, task).filter(|_| !suggested) {
            let reason = format!(
                "{} says main does this already: {reason}\nIts done-test cannot show that: {why}.",
                caller.agent
            );
            let ask = "check main, then retire the task or give it a done-test of its own";
            return self.hand_back(ctx, caller, exec_id, task, &data, (FOUND_DONE, &reason, ask)).await;
        }
        let claim = Claim::new(self, ctx, caller, exec_id, task).await?;
        let (own, pushed) = claim.own_work().await?;
        if let Some(what) = own {
            return Ok(HostResult::error(format!(
                "Error: your checkout or {} has {what}, so this is not only what main does already. If the task \
                 needs them, call `finish` without `outcome`: they go to the merge gate. If it does not, undo them \
                 first.",
                repo::task_branch(task)
            )));
        }
        let main = claim.bring_to_main().await?;
        if suggested {
            return self.nothing_to_do(ctx, caller, task, data, (reason, &main, pushed)).await;
        }
        let shown = claim.run_done_test(main).await?;
        if let Err(why) = judge(&shown.out, shown.tests) {
            return Ok(HostResult::error(format!(
                "Error: {} is not satisfied on main ({}): the machine ran `{}` there and {why}.\n{}\nDo the \
                 task's work, then call `finish` again; or, if it cannot be done as it is written, call `finish` with \
                 `outcome` = `blocked` and a `reason`.",
                task.id,
                short_commit(&shown.commit),
                claim.command(),
                tail(&shown.out.content)
            )));
        }
        claim.close(data, &shown, pushed, reason).await
    }

    /// Closes a task of the machine's own whose agent looked and found nothing to do. `end`: why, the main
    /// it looked at, and whether its branch was pushed.
    async fn nothing_to_do(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        task: &TaskRow,
        mut data: TaskData,
        end: (&str, &str, bool),
    ) -> Result<HostResult, FinishError> {
        let (reason, main, pushed) = end;
        data.actual_files.clear();
        if let Some(result) = data.result.as_mut().and_then(Value::as_object_mut) {
            result.insert("outcome".into(), json!("already_satisfied"));
            result.insert("commit".into(), json!(main));
        }
        if let Some(refused) = close(ctx, caller, &task.id, &data).await? {
            return Ok(refused);
        }
        let branch = repo::task_branch(task);
        if pushed && let Err(e) = ctx.repos.delete_branch(&ctx.settings.project, &branch).await {
            tracing::warn!(%branch, error = %e, "could not delete the branch of a task without a change");
        }
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: task.id.clone(),
            title: format!("{} closed without a change: nothing had to be mended", task.id),
            detail: format!("{}'s reason: {reason}", caller.agent),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task.id, error = %e, "could not record a task without a change");
        }
        Ok(finished(format!("Finished: {} is closed without a change.", task.id)))
    }

    /// What `finish` answers to work that is called done, while its `branch` at the commit `head` brings nothing to
    /// main: nothing of it could be merged, and a reviewer could only send it back. Where the test of its outcome was
    /// found wrong, that is how it ends.
    ///
    /// Seen live: a builder heard that the test was wrong and that its work was good without it. It took back what it
    /// had built only to please that test, which was all of it. Two reviewers in a row sent the empty change back.
    pub(in crate::run::tools) async fn changed_nothing(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        (task, data): (&TaskRow, &TaskData),
        (branch, head): (&str, &str),
    ) -> Result<HostResult, FinishError> {
        match task.data.outcome.as_deref() {
            Some(outcome) if is_wrong(ctx, outcome).await? => {
                let reason = "the test of its outcome was found wrong, and the product needs no change for it";
                self.satisfied(ctx, caller, exec_id, task, data.clone(), reason).await
            }
            _ => Ok(empty_branch(branch, head)),
        }
    }
}

/// Whether main has the commit `sha`.
async fn on_main(ctx: &RunCtx, sha: &str, main: &str) -> Result<bool, FinishError> {
    let project = &ctx.settings.project;
    if !full_sha(sha) || !full_sha(main) {
        return Ok(false);
    }
    let known = ctx.repos.has_commit(project, sha).await.map_err(|e| unreadable(&e))?;
    Ok(known && ctx.repos.is_ancestor(project, sha, main).await.map_err(|e| unreadable(&e))?)
}

/// Whether the commit `sha` brings nothing to main: main has it, or its branch took back all that it changed.
async fn nothing_new(ctx: &RunCtx, sha: &str, main: &str) -> Result<bool, FinishError> {
    if on_main(ctx, sha, main).await? {
        return Ok(true);
    }
    let project = &ctx.settings.project;
    if !full_sha(sha) || !full_sha(main) || !ctx.repos.has_commit(project, sha).await.map_err(|e| unreadable(&e))? {
        return Ok(false);
    }
    Ok(ctx.repos.new_to(project, main, sha).await.map_err(|e| unreadable(&e))?.is_empty())
}

#[cfg(test)]
#[path = "satisfied_tests.rs"]
mod tests;
