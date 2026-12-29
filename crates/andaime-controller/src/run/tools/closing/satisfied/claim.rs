//! An agent's claim that main does its task already, looked into step by step.

use super::{changed_files, nothing_new, on_main, tail, unreadable};
use crate::git::MAIN;
use crate::run::gate::counts;
use crate::run::host::task_dir;
use crate::run::repo::{self, DONE_TEST_TIMEOUT_SECS, short_commit};
use crate::run::tools::closing::{AgentPlace, agent_place, close};
use crate::run::tools::finish::{FinishError, FinishTool, finished};
use crate::run::tools::text;
use crate::run::{Caller, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolOutput;
use andaime_store::{Level, NewEvent, NewExec, TaskData, TaskRow, TestCounts};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// How long the status and sync calls before the done-test may take, in seconds.
const REPO_SECS: u32 = 600;

/// The task that is said to be done, and where its agent's checkout is.
pub(super) struct Claim<'a> {
    tool: &'a FinishTool,
    ctx: &'a RunCtx,
    caller: &'a Caller,
    exec_id: &'a str,
    task: &'a TaskRow,
    place: AgentPlace,
    dir: String,
    branch: String,
}

/// What the done-test said on main.
pub(super) struct Shown {
    /// The commit it ran on.
    pub(super) commit: String,
    pub(super) out: ToolOutput,
    pub(super) tests: Option<TestCounts>,
}

impl<'a> Claim<'a> {
    pub(super) async fn new(
        tool: &'a FinishTool,
        ctx: &'a RunCtx,
        caller: &'a Caller,
        exec_id: &'a str,
        task: &'a TaskRow,
    ) -> Result<Self, FinishError> {
        let place = agent_place(ctx, caller).await?;
        let dir = task_dir(&caller.agent, &task.id);
        Ok(Self { tool, ctx, caller, exec_id, task, place, dir, branch: repo::task_branch(task) })
    }

    /// The done-test.
    pub(super) fn command(&self) -> &'a str {
        self.task.data.done_test.trim()
    }

    async fn main(&self) -> Result<String, FinishError> {
        Ok(self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await.map_err(|e| unreadable(&e))?.unwrap_or_default())
    }

    /// What the checkout or the pushed branch has that main does not, and whether the branch was pushed.
    /// What is not on main is work for the gate, which this end would lose.
    pub(super) async fn own_work(&self) -> Result<(Option<String>, bool), FinishError> {
        let Self { ctx, place, exec_id, .. } = self;
        let input = repo::checkout_status_input(&self.dir);
        let exec = repo::repo_exec(format!("{exec_id}.status"), &place.worker, input, REPO_SECS, &self.caller.agent);
        let status = self.tool.ask(exec, place, "the look at your checkout").await?;
        let main = self.main().await?;
        let pushed = ctx.repos.rev(&ctx.settings.project, &self.branch).await.map_err(|e| unreadable(&e))?;
        let head = text(&status, "head").to_owned();
        if status.get("clean").and_then(Value::as_bool) != Some(true) {
            return Ok((Some(format!("uncommitted changes{}", changed_files(&status))), pushed.is_some()));
        }
        for sha in std::iter::once(&head).chain(&pushed) {
            if !nothing_new(ctx, sha, &main).await? {
                return Ok((Some("commits that main does not have".to_owned()), pushed.is_some()));
            }
        }
        Ok((None, pushed.is_some()))
    }

    /// Brings the checkout to what is on main: the branch has nothing of its own. Returns the commit of
    /// main it is at.
    pub(super) async fn bring_to_main(&self) -> Result<String, FinishError> {
        let Self { ctx, place, exec_id, .. } = self;
        let exec = repo::sync_exec(format!("{exec_id}.main"), &place.worker, &self.dir, MAIN, &self.caller.agent);
        let synced = self.tool.ask(exec, place, "bringing your checkout to main").await?;
        let head = text(&synced, "head").to_owned();
        let main = self.main().await?;
        if synced.get("clean").and_then(Value::as_bool) != Some(true) || !nothing_new(ctx, &head, &main).await? {
            return Err(FinishError::State("your checkout could not be brought to main".into()));
        }
        if !on_main(ctx, &head, &main).await? {
            return Ok(main); // a merge that holds the same goes with its branch
        }
        Ok(head)
    }

    /// Runs the done-test in the checkout, which is at `commit`.
    pub(super) async fn run_done_test(&self, commit: String) -> Result<Shown, FinishError> {
        let (input, time) = repo::shell_input(self.command(), DONE_TEST_TIMEOUT_SECS);
        let exec = NewExec {
            id: Some(format!("{}.donetest", self.exec_id)),
            worker_id: self.place.worker.clone(),
            tool: "shell".into(),
            input,
            cwd: Some(self.dir.clone()),
            timeout_secs: u32::try_from(time.as_secs()).unwrap_or(DONE_TEST_TIMEOUT_SECS),
            requested_by: self.caller.agent.clone(),
        };
        let out = self
            .tool
            .link
            .run(exec, self.place.sandbox.clone(), &CancellationToken::new())
            .await
            .map_err(|e| FinishError::State(format!("the done-test got no result: {e}")))?;
        let tests = counts::parse(&out.content);
        Ok(Shown { commit, out, tests })
    }

    /// Closes the task without the gate: its done-test passed on main. `pushed`: its branch was, and goes.
    pub(super) async fn close(
        &self,
        mut data: TaskData,
        shown: &Shown,
        pushed: bool,
        reason: &str,
    ) -> Result<HostResult, FinishError> {
        let Self { ctx, caller, task, branch, .. } = self;
        self.note(&mut data, shown);
        if let Some(refused) = close(ctx, caller, &task.id, &data).await? {
            return Ok(refused);
        }
        if pushed && let Err(e) = ctx.repos.delete_branch(&ctx.settings.project, branch).await {
            tracing::warn!(branch = %branch, error = %e, "could not delete the branch of a satisfied task");
        }
        let (at, command) = (short_commit(&shown.commit), self.command());
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: task.id.clone(),
            title: format!("{} closed without the gate: main satisfies it already ({at})", task.id),
            detail: format!("The done-test `{command}` passed on main. {}'s reason: {reason}", caller.agent),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task.id, error = %e, "could not record a satisfied task");
        }
        Ok(finished(format!("Finished: the done-test passes on main ({at}), so {} is closed.", task.id)))
    }

    /// Puts what was `shown` into the task's result.
    fn note(&self, data: &mut TaskData, shown: &Shown) {
        data.tests = shown.tests.or(data.tests);
        data.actual_files.clear();
        if let Some(result) = data.result.as_mut().and_then(Value::as_object_mut) {
            result.insert("outcome".into(), json!("already_satisfied"));
            result.insert("commit".into(), json!(shown.commit));
            result.insert("command".into(), json!(self.command()));
            result.insert("output".into(), json!(tail(&shown.out.content)));
        }
    }
}
