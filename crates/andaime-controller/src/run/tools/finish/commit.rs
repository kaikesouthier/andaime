//! The work is committed and pushed, and what that commit really changes.

use super::ending::Ending;
use super::{FinishError, Over, not_yours, refused, runs_under};
use crate::run::tools::closing::{AgentPlace, agent_place};
use crate::run::tools::commit::{changed_files, commit_exec};
use crate::run::tools::{text, too_big};
use andaime_store::lease::Lease;
use andaime_store::{LeaseMode, Level, NewEvent, TaskRow};
use serde_json::Value;
use std::fmt::Write as _;
use tokio_util::sync::CancellationToken;

/// An agent's work, committed and pushed.
pub(super) struct Work {
    pub(super) place: AgentPlace,
    pub(super) branch: String,
    pub(super) sha: String,
    /// The files it changes.
    pub(super) changed: Vec<String>,
    /// The task as it is since: a lease narrowed or released while the commit ran is the effective lease.
    pub(super) current: TaskRow,
    pub(super) mode: LeaseMode,
    /// Those of the files that the task did not declare. A serial task may not commit
    /// outside its write intent (`files` plus `exclusive` paths); an optimistic task warns
    /// and leaves overlap to the merge gate.
    pub(super) outside: Vec<String>,
    /// The memory dumps of programs that crashed, which are not in the commit.
    dumps: Vec<String>,
}

/// The files that the worker's answer to a commit names at `key`.
fn files_at(answer: &Value, key: &str) -> Vec<String> {
    let files = answer.get(key).and_then(Value::as_array).into_iter().flatten();
    files.filter_map(Value::as_str).map(str::to_owned).collect()
}

impl Ending<'_> {
    pub(super) async fn commit(&mut self) -> Result<Work, Over> {
        let place = agent_place(self.ctx, self.caller).await?;
        let task_id = &self.task.id;
        let branch = if self.data.branch.is_empty() { format!("task/{task_id}") } else { self.data.branch.clone() };
        let answer = self.push(&place).await?;
        let sha = text(&answer, "commit").to_owned();
        // The worker's commit reports what really changed on the branch (including files written
        // through the shell or left untracked).
        let current = self.still_own().await?;
        match too_big::told(self.ctx, self.caller, &self.task.id, &answer).await? {
            Ok(left_out) => self.note = left_out,
            Err(news) => return Err(refused(format!("Error: the task is not finished: {news}"))),
        }
        // A compromised or buggy worker could omit changed files to slip past the serial lease
        // check; when the controller's repository holds the pushed commit, its own diff is the
        // authoritative list. Fakes without the commit fall back to the worker's answer.
        let changed = changed_files(self.ctx, &sha, files_at(&answer, "files")).await;
        let (data, kind, policy) = (&current.data, &current.kind, self.ctx.settings.lease_policy);
        let outside = changed.iter().filter(|file| !Lease::declares_file(data, kind, policy, file)).cloned().collect();
        let mode = Lease::of_data(data, kind, policy).mode;
        Ok(Work { place, branch, sha, changed, current, mode, outside, dumps: files_at(&answer, "left_out") })
    }

    /// Commits and pushes what is in the agent's checkout; what its worker answers.
    async fn push(&self, place: &AgentPlace) -> Result<Value, Over> {
        let exec = commit_exec(self.caller, self.exec_id, &self.task, &place.worker, text(&self.status, "summary"));
        let out = self.tool.link.run(exec, place.sandbox.clone(), &CancellationToken::new()).await;
        let out = out.map_err(|e| FinishError::State(format!("the commit got no result: {e}")))?;
        if out.is_error {
            // Conflict markers and the like: the model can fix those.
            return Err(refused(format!(
                "Error: your work could not be committed, so the task is not finished:\n{}\nFix this, then call \
                 `finish` again.",
                out.content
            )));
        }
        Ok(serde_json::from_str(&out.content).unwrap_or(Value::Null))
    }

    /// The task as it is now, which is still the agent's.
    async fn still_own(&self) -> Result<TaskRow, Over> {
        let id = &self.task.id;
        let current = self.ctx.store.task(id).await?.ok_or_else(|| not_yours(id))?;
        if runs_under(&current, self.caller) { Ok(current) } else { Err(not_yours(id).into()) }
    }

    /// What the agent is told beside the good news: what is not in its commit, and what it did not declare.
    pub(super) async fn aside(&self, work: &Work) -> String {
        let mut aside = String::new();
        if !work.dumps.is_empty() {
            aside = format!(
                " Note: a program crashed here and left a dump of its memory, which is not committed: {}.",
                work.dumps.join(", ")
            );
        }
        if work.mode == LeaseMode::Optimistic && !work.outside.is_empty() {
            let outside = work.outside.join(", ");
            self.record_undeclared(&outside).await;
            let _ = write!(
                aside,
                " Note: changed files outside its declared writes ({outside}); the merge gate will resolve overlaps with \
                 other work."
            );
        }
        aside
    }

    async fn record_undeclared(&self, files: &str) {
        let task_id = &self.task.id;
        let event = NewEvent {
            level: Level::Info,
            kind: "lease",
            subject: task_id.clone(),
            title: format!("{task_id} changed files outside its declared writes"),
            detail: format!("{files}; the merge gate will resolve overlaps with other work."),
            link: "tasks",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(task = %task_id, error = %e, "could not record a task's undeclared files");
        }
    }
}
