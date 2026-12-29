//! The other ends of a task at `finish`: main does already what it asks, or it cannot be done as
//! it is written.
//!
//! "Already satisfied" is the agent's claim, never its proof: the controller brings the agent's
//! checkout to the current main and runs the task's done-test there itself. A done-test that
//! proves nothing about this task (none, a placeholder, or the project's own check) cannot close
//! it, so the overseer decides. A task that the machine made from what it saw on something finished has
//! no done-test: its agent looked, and says why nothing is to be done. Nor has a task that makes a step of
//! an outcome work: the machine tries the outcome on main itself, and that decides
//! ([`tried_on_main`](satisfied::tried_on_main)).
//! "Blocked" hands the task back with the reason, for the planner or the overseer to repair.

mod satisfied;
mod slips;

pub(super) use self::slips::{emptied, heap, unseen};
use super::finish::{
    FinishError, FinishTool, finish_barrier_error, finished, open_children_list, record_barrier_refusal,
};
use super::text;
use crate::run::control::quote;
use crate::run::host::task_dir;
use crate::run::repo::{self, first_line};
use crate::run::{Caller, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_proto::Sandbox;
use andaime_store::{FinishOutcome, FinishTo, Level, NewEvent, NewExec, StoreError, TaskData, TaskRow};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// How much of an agent's reason an escalation repeats, in characters.
const REASON_SHOWN: usize = 600;
/// How many moves of main are looked back through for the one that brought a branch in.
const LOOK_BACK: usize = 500;

/// How an agent ends its task.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum End {
    /// Its work is in the checkout.
    Done,
    /// Main does already what the task asks; with why.
    Satisfied(String),
    /// The task cannot be done as it is written; with why.
    Blocked(String),
}

impl End {
    /// The end `args` ask for, or what is wrong with them.
    pub(super) fn of(args: &Value) -> Result<Self, String> {
        let reason = text(args, "reason").trim().to_owned();
        let end = match text(args, "outcome").trim() {
            "" | "done" => return Ok(Self::Done),
            "already_satisfied" => Self::Satisfied(reason.clone()),
            "blocked" => Self::Blocked(reason.clone()),
            other => {
                return Err(format!("`outcome` is `{other}`, but it is `done`, `already_satisfied` or `blocked`"));
            }
        };
        if reason.is_empty() {
            return Err("this `outcome` needs a `reason`: say what you found, with the files or commands that show \
                        it"
            .into());
        }
        Ok(end)
    }
}

/// Where an agent's calls run.
pub(super) struct AgentPlace {
    pub(super) worker: String,
    pub(super) sandbox: Option<Sandbox>,
}

/// The agent's worker and sandbox.
pub(super) async fn agent_place(ctx: &RunCtx, caller: &Caller) -> Result<AgentPlace, FinishError> {
    let agent = ctx.store.agent(&caller.agent).await?;
    let Some((worker, cluster)) = agent.and_then(|a| Some((a.worker_id?, a.cluster))) else {
        return Err(FinishError::State("you have no worker".into()));
    };
    let sandbox = ctx
        .settings
        .agent_sandbox(&caller.agent, &cluster)
        .map_err(|e| FinishError::State(format!("your sandbox cannot be made ({e}), so nothing was committed")))?;
    Ok(AgentPlace { worker, sandbox })
}

/// Closes `task_id` without the gate and announces it. Returns the answer that refuses it when a
/// helper is open or the commit leaves the task's lease.
pub(super) async fn close(
    ctx: &RunCtx,
    caller: &Caller,
    task_id: &str,
    data: &TaskData,
) -> Result<Option<HostResult>, FinishError> {
    let policy = ctx.settings.lease_policy;
    match ctx.store.finish_task(ctx.run_id, task_id, &caller.agent, data, FinishTo::Merged, policy).await {
        Ok(FinishOutcome::Done(ready)) => {
            for id in std::iter::once(task_id.to_owned()).chain(ready) {
                ctx.emit(RunEvent::Task { id });
            }
            Ok(None)
        }
        Ok(refused) => refusal(ctx, task_id, refused).await.map(Some),
        Err(StoreError::LeaseOutside { files }) => Ok(Some(outside_lease(&files))),
        Err(e) => Err(e.into()),
    }
}

/// `word` as one word of a shell command.
pub(in crate::run) fn in_quotes(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// What `finish` answers when the store did not end the task.
pub(super) async fn refusal(ctx: &RunCtx, task_id: &str, outcome: FinishOutcome) -> Result<HostResult, FinishError> {
    let FinishOutcome::ChildrenOpen(open) = outcome else { return Err(FinishError::NotYours(task_id.to_owned())) };
    let list = open_children_list(&open);
    record_barrier_refusal(ctx, task_id, &list).await;
    Ok(finish_barrier_error(task_id, &list))
}

/// What `finish` answers when the store found files outside the task's lease.
pub(super) fn outside_lease(files: &str) -> HostResult {
    HostResult::error(format!(
        "Error: the commit changes files outside this task's file lease: {files}. The task is not finished; revert or \
         move those changes, then call `finish` again."
    ))
}

/// The answer to a plain `finish` on a branch with nothing of its own: what the agent can do.
pub(super) fn empty_branch(branch: &str, head: &str) -> HostResult {
    HostResult::error(format!(
        "Error: no changes were committed on {branch} ({head}) that main does not have, so there is nothing to merge. \
         Do one of these:\n\
         - Make the task's change, then call `finish` again.\n\
         - If main does already what the task asks, call `finish` with `outcome` = `already_satisfied` and a `reason`. \
         The machine runs the done-test on main and closes the task. Do not commit a file only to have a commit.\n\
         - If the task cannot be done as it is written, or its test is wrong, call `finish` with `outcome` = \
         `blocked` and a `reason`."
    ))
}

/// Ends the session of an agent whose task is not its own any more: nothing it could call again
/// would work.
pub(super) async fn moved_on(ctx: &RunCtx, task_id: &str) -> HostResult {
    let now = match ctx.store.task(task_id).await {
        Ok(Some(t)) => {
            format!("it is {} and {}", t.state, t.owner.map_or("nobody has it".into(), |o| format!("{o} has it")))
        }
        Ok(None) => "it does not exist any more".into(),
        Err(_) => "it was taken off you".into(),
    };
    HostResult {
        content: format!(
            "Error: task {task_id} is not running under you now ({now}), so nothing was finished. This session ends here."
        ),
        is_error: true,
        end: true,
        images: Vec::new(),
    }
}

/// Whether main has `head` because the work on it landed: main took it in through a merge. A
/// branch cut from main that never got a commit is on main's own line instead, however far main
/// has moved since.
pub(super) async fn landed(ctx: &RunCtx, head: &str, main: &str) -> Result<bool, crate::git::GitError> {
    let project = &ctx.settings.project;
    let mut at = main.to_owned();
    for _ in 0..LOOK_BACK {
        if at == head {
            return Ok(false);
        }
        let Some(before) = ctx.repos.parents(project, &at).await?.into_iter().next() else { return Ok(false) };
        if !ctx.repos.is_ancestor(project, head, &before).await? {
            return Ok(true);
        }
        at = before;
    }
    // Too far back to tell: then it takes the done-test to close the task.
    Ok(false)
}

impl FinishTool {
    /// Runs one repo call of the agent's and reads its answer.
    pub(super) async fn ask(&self, exec: NewExec, place: &AgentPlace, what: &str) -> Result<Value, FinishError> {
        let out = repo::run(self.link.as_ref(), exec, place.sandbox.clone(), &CancellationToken::new())
            .await
            .map_err(|e| FinishError::State(format!("{what} failed: {}", first_line(&e.to_string()))))?;
        repo::repo_answer(what, &out).map_err(FinishError::State)
    }

    /// Takes the task off its agent and asks the overseer to decide about it. `why` is the cause
    /// kept with the task, the reason, and what the overseer is asked to do.
    pub(super) async fn hand_back(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        data: &TaskData,
        why: (&str, &str, &str),
    ) -> Result<HostResult, FinishError> {
        let (cause, reason, ask) = why;
        self.keep_work(ctx, caller, exec_id, task).await;
        let result = data.result.clone().unwrap_or_default();
        match ctx.store.hand_back_task(ctx.run_id, &task.id, &caller.agent, &result, cause, reason).await? {
            FinishOutcome::Done(_) => {}
            refused => return refusal(ctx, &task.id, refused).await,
        }
        // The prover follows up on its own pieces of work, and the critic on what it found.
        let own = task.own_piece() || task.builds_slice() || task.suggested();
        let event = NewEvent {
            level: if own { Level::Info } else { Level::Warn },
            kind: "task",
            subject: task.id.clone(),
            title: format!("{} was handed back by {}", task.id, caller.agent),
            detail: reason.to_owned(),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task.id, error = %e, "could not record a task handed back");
        }
        ctx.emit(RunEvent::Task { id: task.id.clone() });
        if own {
            let done = "Finished: the next one on this reads your reason and your work, and goes on from there.";
            return Ok(finished(done));
        }
        ctx.emit(RunEvent::Escalation {
            agent: caller.agent.clone(),
            reason: format!("handed {} back, which is paused now: {}. {ask}", task.id, quote(reason, REASON_SHOWN)),
        });
        Ok(finished(format!("Finished: {} is handed back with your reason; the overseer decides about it.", task.id)))
    }

    /// Commits and pushes what the agent has so far, so whoever gets the task next starts from
    /// it. The hand-back does not depend on it.
    async fn keep_work(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, task: &TaskRow) {
        let kept = async {
            let place = agent_place(ctx, caller).await?;
            let exec = repo::commit_exec(
                format!("{exec_id}.keep"),
                &place.worker,
                &task_dir(&caller.agent, &task.id),
                &repo::task_branch(task),
                &format!("{}: work so far, handed back", task.id),
                &caller.agent,
                &caller.agent,
            );
            self.ask(exec, &place, "commit").await
        };
        if let Err(e) = kept.await {
            tracing::info!(task = %task.id, error = %e, "the work on a task handed back was not kept");
        }
    }
}

#[cfg(test)]
#[path = "closing_tests.rs"]
pub(super) mod tests;
