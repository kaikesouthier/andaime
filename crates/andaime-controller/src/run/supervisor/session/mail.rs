//! What a session is told beside its packet: steers, news of its helpers, what the gate found.

use crate::run::overseer::Told;
use crate::run::supervisor::Supervisor;
use crate::run::supervisor::packet::machine_message;
use crate::run::supervisor::placement::LOST;
use andaime_store::StoreError;

/// The most messages kept for an agent that runs no session.
const MAIL_KEPT: usize = 8;

/// A message to an agent that ran no session, about the task it had then.
#[derive(serde::Serialize, serde::Deserialize)]
struct Mail {
    task: String,
    text: String,
}

fn mail_key(agent: &str) -> String {
    format!("agent_mail.{agent}")
}

impl Supervisor {
    /// Puts a message from the machine in the agent's inbox; it reads it at its next turn
    /// boundary. Returns whether the agent runs a session to read it.
    #[must_use]
    pub fn message(&self, agent: &str, text: &str) -> bool {
        let Some(tx) = self.live().get(agent).map(|l| l.inbox.clone()) else { return false };
        tx.try_send(machine_message(text)).is_ok()
    }

    /// [`Self::message`], kept for the agent's next session on its task when it runs none: a
    /// message to a paused agent used to be lost, and its sender was told it was read.
    pub async fn tell(&self, agent: &str, text: &str) -> Told {
        if self.message(agent, text) {
            return Told::Now;
        }
        let store = &self.inner.ctx.store;
        let kept = async {
            let Some(task) = store.agent(agent).await?.and_then(|a| a.task_id) else { return Ok(Told::NoTask) };
            let mail = Mail { task, text: text.to_owned() };
            let add = move |old: Option<String>| {
                let mut all: Vec<Mail> = old.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
                all.retain(|m| m.task == mail.task && m.text != mail.text);
                all.push(mail);
                all.drain(..all.len().saturating_sub(MAIL_KEPT));
                serde_json::to_string(&all).ok()
            };
            store.edit_meta(&mail_key(agent), add).await?;
            Ok::<_, StoreError>(Told::Later)
        };
        kept.await.unwrap_or_else(|e| {
            tracing::warn!(%agent, error = %e, "could not keep a message for an agent's next session");
            Told::NoTask
        })
    }

    /// Whether `agent` is about to hear, in its next session on `task`, that work of its is lost.
    pub(in crate::run::supervisor) async fn has_lost_work(&self, agent: &str, task: &str) -> Result<bool, StoreError> {
        let mail = self.inner.ctx.store.meta(&mail_key(agent)).await?;
        let mail: Vec<Mail> = mail.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Ok(mail.iter().any(|m| m.task == task && m.text.starts_with(LOST)))
    }

    /// Hands a session what was written to its agent about this task while it ran none.
    pub(in crate::run::supervisor) async fn deliver_mail(&self, agent: &str, task: &str) {
        let mail = match self.inner.ctx.store.take_meta(&mail_key(agent)).await {
            Ok(mail) => mail.and_then(|t| serde_json::from_str::<Vec<Mail>>(&t).ok()).unwrap_or_default(),
            Err(e) => {
                tracing::warn!(%agent, error = %e, "could not read the messages kept for an agent");
                return;
            }
        };
        for m in mail.iter().filter(|m| m.task == task) {
            if !self.message(agent, &m.text) {
                tracing::warn!(%agent, %task, "a message kept for an agent did not fit its new session's inbox");
            }
        }
    }
}
