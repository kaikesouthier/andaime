//! The first message of a session, or the one it goes on from.

mod fresh;

use crate::run::host::Place;
use crate::run::journal::load_session;
use crate::run::repo;
use crate::run::supervisor::{PACKET_NOTES, Supervisor, SupervisorError, aside};
use andaime_agent::{Ctl, JournalError, Saved};
use andaime_core::{ChatMessage, ContentPart};
use andaime_store::{AgentRow, NewExec, NoteRow, NotesFor, StoreError, TaskRow, TaskState};
use serde_json::Value;
use std::collections::HashSet;

/// Helper children of `task` whose close notice the session's saved history already holds
/// (the quoted `[andaime] Helper T-00x ...` machine message). A close that happened while the
/// parent had no live session is not in the history and is announced on launch.
fn announced_children(saved: &Saved, children: &[TaskRow]) -> HashSet<String> {
    let mut texts: Vec<&str> = Vec::new();
    for (_, message) in &saved.messages {
        if let ChatMessage::User { content } = message {
            for part in content {
                if let ContentPart::Text { text } = part {
                    texts.push(text);
                }
            }
        }
    }
    children
        .iter()
        .filter(|c| matches!(c.state, TaskState::Merged | TaskState::Replaced))
        .filter(|c| {
            let marker = format!("[andaime] Helper {} ", c.id);
            texts.iter().any(|text| text.trim_start().starts_with(marker.as_str()))
        })
        .map(|c| c.id.clone())
        .collect()
}

impl Supervisor {
    /// Closed helper children of `task` whose close notice the saved session history holds.
    pub(super) async fn history_announced(
        &self,
        task: &TaskRow,
        saved: &Saved,
    ) -> Result<HashSet<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let children = ctx.store.children(ctx.run_id, &task.id).await?;
        Ok(announced_children(saved, &children))
    }

    /// Session `n` of `agent`, as the journal holds it.
    pub(super) async fn load(&self, agent: &str, n: u32) -> Result<Saved, SupervisorError> {
        let (_, saved) = load_session(&self.inner.ctx.store, agent, n)
            .await?
            .ok_or_else(|| SupervisorError::Journal(JournalError(format!("session {n} of {agent} is not stored"))))?;
        Ok(saved)
    }

    /// The notes of other agents that fit `task`, the best first; none if they cannot be read.
    pub(super) async fn notes_of(&self, task: &TaskRow) -> Vec<NoteRow> {
        let store = &self.inner.ctx.store;
        let found = async {
            let helpers = store.children(task.run_id, &task.id).await?;
            let close = [&task.id].into_iter().chain(&task.deps).chain(&task.data.replaces).chain(&task.data.parent);
            let about = NotesFor {
                run_id: task.run_id,
                title: task.title.clone(),
                text: format!("{}\n{}", task.data.description, task.data.contract),
                files: task.data.files.clone(),
                tasks: close.chain(helpers.iter().map(|h| &h.id)).cloned().collect(),
            };
            store.notes_for(about, PACKET_NOTES).await
        };
        found.await.unwrap_or_else(|error: StoreError| {
            tracing::warn!(task = %task.id, %error, "could not search the notes");
            Vec::new()
        })
    }

    /// Lays beside the agent's work what it is told in short, if there is any ([`aside`]). Returns
    /// whether the files are there.
    pub(super) async fn lay_aside(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        id: String,
        (reasons, notes): (&[String], &[NoteRow]),
        ctl: &Ctl,
    ) -> Result<bool, SupervisorError> {
        match aside::lay(&task.id, reasons, notes) {
            Some(command) => self.lay(agent, place, id, &command, ctl).await,
            None => Ok(false),
        }
    }

    /// Lays what a task starts from into the agent's checkout. Returns whether it is there.
    async fn lay(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: String,
        command: &str,
        ctl: &Ctl,
    ) -> Result<bool, SupervisorError> {
        if self.inner.ctx.settings.only_reads() {
            // Nothing but the owner's checks runs there.
            return Ok(false);
        }
        let (input, timeout) = repo::shell_input(command, 60);
        let exec = NewExec {
            id: Some(id),
            worker_id: place.worker.clone(),
            tool: "shell".into(),
            input,
            cwd: Some(place.dir.clone()),
            timeout_secs: u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX),
            requested_by: agent.id.clone(),
        };
        match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
            // A command that ran and failed is an answer too: only its exit code says so.
            Ok(out) => Ok(out.metadata.get("exit_code").and_then(Value::as_i64).is_none_or(|code| code == 0)),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            // The work can still be done without it.
            Err(error) => {
                tracing::warn!(agent = %agent.id, %error, "what a task starts from could not be laid out");
                Ok(false)
            }
        }
    }
}
