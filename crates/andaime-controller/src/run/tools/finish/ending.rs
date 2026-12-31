//! How a task ends, step by step, once it is clear that its agent may end it.

use super::commit::Work;
use super::{FinishError, FinishTool, Over, finished};
use crate::run::prove::write::HandIn;
use crate::run::prove::{claim, mend, wave};
use crate::run::tools::closing::{End, close};
use crate::run::tools::{parse_counts, text};
use crate::run::{Caller, RunCtx};
use andaime_agent::HostResult;
use andaime_store::{TaskData, TaskRow};
use serde_json::Value;

/// One call of `finish`, for a task that is its agent's to end.
pub(super) struct Ending<'a> {
    pub(super) tool: &'a FinishTool,
    pub(super) ctx: &'a RunCtx,
    pub(super) caller: &'a Caller,
    pub(super) exec_id: &'a str,
    pub(super) task: TaskRow,
    /// What the agent says of its work.
    pub(super) status: Value,
    /// The task's data, with that and with what was found out since.
    pub(super) data: TaskData,
    /// What is added to the answer, whichever it is.
    pub(super) note: String,
}

impl<'a> Ending<'a> {
    pub(super) fn new(
        tool: &'a FinishTool,
        ctx: &'a RunCtx,
        (caller, exec_id): (&'a Caller, &'a str),
        task: TaskRow,
        status: Value,
    ) -> Self {
        let mut data = task.data.clone();
        data.tests = parse_counts(text(&status, "tests")).or(data.tests);
        data.result = Some(status.clone());
        Self { tool, ctx, caller, exec_id, task, status, data, note: String::new() }
    }

    /// Ends the task as its agent asks for, and says how that went.
    pub(super) async fn answer(mut self, end: End) -> Result<HostResult, FinishError> {
        let mut answer = match self.run(end).await {
            Ok(answer) | Err(Over::Told(answer)) => answer,
            Err(Over::Failed(error)) => return Err(error),
        };
        answer.content.push_str(&self.note);
        Ok(answer)
    }

    async fn run(&mut self, end: End) -> Result<HostResult, Over> {
        let Self { tool, ctx, caller, exec_id, .. } = *self;
        if self.task.aside() {
            let task = TaskRow { data: self.data.clone(), ..self.task.clone() };
            return Ok(tool.finish_test(ctx, caller, exec_id, task, end).await?);
        }
        match end {
            End::Blocked(reason) => self.blocked(&reason).await,
            End::Satisfied(reason) if !self.is_research() => {
                Ok(tool.satisfied(ctx, caller, exec_id, &self.task, self.data.clone(), &reason).await?)
            }
            End::Done | End::Satisfied(_) => self.done().await,
        }
    }

    pub(super) fn is_research(&self) -> bool {
        self.task.kind == "research"
    }

    /// The task cannot be done as it is written.
    async fn blocked(&self, reason: &str) -> Result<HostResult, Over> {
        let Self { tool, ctx, caller, exec_id, task, .. } = self;
        if task.plans()
            && let HandIn::Ended(text) = wave::blocked(ctx, caller, task, reason).await?
        {
            return Ok(finished(text));
        }
        if let Some(told) = tool.owner_changed(ctx, caller, exec_id, task).await {
            return Ok(told);
        }
        if let Some(told) = Box::pin(claim::answer(ctx, &tool.link, (caller, exec_id), task, reason)).await? {
            return Ok(HostResult::ok(told));
        }
        if let Some(told) = mend::gives_up(ctx, task).await? {
            return Ok(told);
        }
        self.hand_back(("blocked", reason, "Repair, split or retire it")).await
    }

    /// See [`FinishTool::hand_back`].
    pub(super) async fn hand_back(&self, why: (&str, &str, &str)) -> Result<HostResult, Over> {
        let Self { tool, ctx, caller, exec_id, task, data, .. } = self;
        Ok(tool.hand_back(ctx, caller, exec_id, task, data, why).await?)
    }

    /// The work is in the agent's checkout, or in the shared memory.
    async fn done(&mut self) -> Result<HostResult, Over> {
        // Research that declares no file leaves notes only: there is nothing to commit.
        if self.is_research() && self.data.files.is_empty() {
            return self.close("Finished: your notes are in the shared memory.").await;
        }
        let work = self.commit().await?;
        // Each round of `finish` costs the agent a long wait for its model: it hears at once all that is wrong.
        let mut reasons = self.keeps_rules(&work).await?;
        reasons.keep(self.plan_holds(&work).await)?;
        if self.is_research() {
            reasons.tell(Ok(()))?;
            self.end_with_documents(&work).await?;
        }
        reasons.keep(self.was_looked_at(&work).await)?;
        self.data.actual_files.clone_from(&work.changed);
        self.brings_something(&work).await?;
        let sha = reasons.tell(self.on_new_main(&work).await)?;
        let aside = self.aside(&work).await;
        self.gets_further(&work, &sha).await?;
        self.enter_gate(&work, &sha, &aside).await
    }

    /// Closes the task without the gate, with the answer `done`.
    pub(super) async fn close(&self, done: &str) -> Result<HostResult, Over> {
        let refused = close(self.ctx, self.caller, &self.task.id, &self.data).await?;
        Ok(refused.unwrap_or_else(|| finished(done)))
    }

    async fn on_new_main(&self, work: &Work) -> Result<String, Over> {
        let Self { tool, ctx, caller, exec_id, task, .. } = self;
        tool.on_new_main(ctx, caller, exec_id, task, &work.place, &work.sha).await?.map_err(Over::Told)
    }
}
