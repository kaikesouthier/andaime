//! The store-backed [`Journal`] of one agent session, and loading a session back.
//!
//! Every message goes to `agent_messages` before the session goes on; a compaction moves the
//! session's `checkpoint_seq`. Bad turns, usage and activity are recorded on the side: losing
//! one of those is logged, never fatal. The answer streaming in goes to the agent's slot in
//! [`LiveTurns`](super::live::LiveTurns), until it is stored, thrown away, or the session ends.

use super::live::{self, LiveSlot};
use super::{RunCtx, RunEvent};
use andaime_agent::{Activity, Bad, Journal, JournalError, Resolution, Saved, Streaming};
use andaime_core::{ChatMessage, Usage, UsageRole};
use andaime_store::{AgentState, SessionRows, Store, StoreError};
use async_trait::async_trait;

/// The journal of one session of one agent.
pub struct StoreJournal {
    ctx: RunCtx,
    agent: String,
    session: u32,
    /// The agent's turn in flight; `None` past the slots' cap.
    live: Option<LiveSlot>,
}

impl StoreJournal {
    #[must_use]
    pub fn new(ctx: RunCtx, agent: impl Into<String>, session: u32) -> Self {
        let agent = agent.into();
        let live = ctx.live.slot(&agent);
        Self { ctx, agent, session, live }
    }
}

impl Drop for StoreJournal {
    /// A session that ends mid-answer (an abort, a stop) leaves no turn in flight behind.
    fn drop(&mut self) {
        if let Some(slot) = &self.live {
            live::clear(slot, self.session);
        }
    }
}

fn encode(message: &ChatMessage) -> Result<String, JournalError> {
    serde_json::to_string(message).map_err(|e| JournalError(format!("a message could not be encoded: {e}")))
}

/// How a run of bad attempts ended, as the store keeps it.
fn resolution_label(r: Resolution) -> &'static str {
    match r {
        Resolution::Retry => "retry",
        Resolution::Fallback => "fallback",
        Resolution::Compaction => "compaction",
        Resolution::Rescue => "rescue",
        Resolution::Parked => "parked",
    }
}

/// The text the store keeps for a bad turn's kind: its snake_case name.
fn kind_label(bad: &Bad) -> String {
    match serde_json::to_value(bad.kind) {
        Ok(serde_json::Value::String(s)) => s,
        _ => bad.kind.label().to_owned(),
    }
}

/// The panel's state and line for an activity.
fn activity_row(activity: Activity<'_>) -> (AgentState, String) {
    match activity {
        Activity::Queued => (AgentState::Queued, String::new()),
        Activity::Thinking { model } => (AgentState::Thinking, model.to_owned()),
        Activity::Tool { name, detail } => {
            (AgentState::Tool, if detail.is_empty() { name.to_owned() } else { detail.to_owned() })
        }
    }
}

#[async_trait]
impl Journal for StoreJournal {
    async fn message(&self, seq: u64, message: &ChatMessage, model: Option<&str>) -> Result<(), JournalError> {
        let text = encode(message)?;
        self.ctx
            .store
            .put_message(&self.agent, self.session, seq, &text, model)
            .await
            .map_err(|e| JournalError(e.to_string()))?;
        if matches!(message, ChatMessage::Assistant { .. }) {
            // Stored: the transcript has the turn now, so it is no longer in flight.
            if let Some(slot) = &self.live {
                live::clear(slot, self.session);
            }
            if let Err(e) = self.ctx.store.add_agent_turn(&self.agent).await {
                tracing::warn!(agent = %self.agent, error = %e, "could not count a turn");
            }
        }
        Ok(())
    }

    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError> {
        self.ctx
            .store
            .put_checkpoint(&self.agent, self.session, first_kept, text)
            .await
            .map_err(|e| JournalError(e.to_string()))
    }

    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution) {
        let rows = bad.iter().map(|b| (kind_label(b), b.detail.chars().take(500).collect())).collect();
        if let Err(e) = self.ctx.store.add_bad_turns(&self.agent, rows, resolution_label(resolution)).await {
            tracing::warn!(agent = %self.agent, error = %e, "could not record bad turns");
        }
    }

    async fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.ctx.models.usage(role, provider, model, key, usage);
    }

    async fn activity(&self, activity: Activity<'_>) {
        let (state, doing) = activity_row(activity);
        // The agent goes on at once; the panel hears of it when the store has it.
        let (events, agent) = (self.ctx.events.clone(), self.agent.clone());
        let done = move |noted: Result<(), StoreError>| match noted {
            Ok(()) => drop(events.send(RunEvent::Agent { id: agent })),
            Err(e) => tracing::warn!(%agent, error = %e, "could not record an activity"),
        };
        if let Err(e) = self.ctx.store.note_agent_activity(&self.agent, state, &doing, done).await {
            tracing::warn!(agent = %self.agent, error = %e, "could not record an activity");
        }
    }

    fn streaming(&self, streaming: Streaming<'_>) {
        let Some(slot) = &self.live else { return };
        match streaming {
            Streaming::Started => live::start(slot, self.session, andaime_store::now_ms()),
            Streaming::Event(event) => live::apply(slot, self.session, event),
            Streaming::Dropped => live::clear(slot, self.session),
        }
    }
}

/// The packet as stored at seq 0: a user message, JSON.
///
/// # Errors
/// It cannot be encoded.
pub fn encode_packet(packet: &str) -> Result<String, JournalError> {
    encode(&ChatMessage::user_text(packet))
}

/// A stored session as the session loop resumes it.
///
/// # Errors
/// A stored message (other than the packet) is not a message.
pub fn saved_from_rows(rows: &SessionRows) -> Result<Saved, JournalError> {
    let mut messages = Vec::with_capacity(rows.messages.len());
    for (seq, text) in &rows.messages {
        let message = match serde_json::from_str::<ChatMessage>(text) {
            Ok(m) => m,
            // A packet stored as plain text is still the packet.
            Err(_) if *seq == 0 => ChatMessage::user_text(text.clone()),
            Err(e) => return Err(JournalError(format!("message {seq} is corrupt: {e}"))),
        };
        messages.push((*seq, message));
    }
    Ok(Saved { messages, checkpoint: rows.checkpoint.clone(), compactions: rows.compactions })
}

/// Session `session` of `agent` from the store, with its rows (kind, task, how it ended).
///
/// # Errors
/// The store failed (`Err(Ok)`), or a message is corrupt.
pub async fn load_session(store: &Store, agent: &str, session: u32) -> Result<Option<(SessionRows, Saved)>, LoadError> {
    let Some(rows) = store.agent_session(agent, session).await? else { return Ok(None) };
    let saved = saved_from_rows(&rows)?;
    Ok(Some((rows, saved)))
}

/// Why a session could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Corrupt(#[from] JournalError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_agent::BadKind;

    #[test]
    fn activities_map_to_the_panel_state() {
        assert_eq!(activity_row(Activity::Queued), (AgentState::Queued, String::new()));
        assert_eq!(activity_row(Activity::Thinking { model: "qwen" }), (AgentState::Thinking, "qwen".into()));
        assert_eq!(
            activity_row(Activity::Tool { name: "shell", detail: "shell: pytest" }),
            (AgentState::Tool, "shell: pytest".into())
        );
        assert_eq!(activity_row(Activity::Tool { name: "note", detail: "" }).1, "note");
    }

    #[test]
    fn bad_turn_kinds_are_stored_as_their_names() {
        let bad = Bad { kind: BadKind::Lazy, detail: String::new(), retry_after: None, usage: None };
        assert_eq!(kind_label(&bad), "lazy");
        assert_eq!(resolution_label(Resolution::Parked), "parked");
    }

    #[test]
    fn a_plain_text_packet_still_loads() {
        let rows = SessionRows {
            kind: "task".into(),
            task_id: Some("T-001".into()),
            ended: String::new(),
            messages: vec![(0, "do it".into()), (1, encode(&ChatMessage::assistant_text("ok")).unwrap())],
            checkpoint: None,
            compactions: 0,
        };
        let saved = saved_from_rows(&rows).unwrap();
        assert_eq!(saved.messages[0].1, ChatMessage::user_text("do it"));
        let bad = SessionRows { messages: vec![(0, "p".into()), (1, "{".into())], ..rows };
        assert!(saved_from_rows(&bad).is_err());
    }
}
