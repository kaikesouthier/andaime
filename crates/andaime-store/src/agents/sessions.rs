//! The sessions of an agent: messages kept as they come, and the way back into them.

use crate::query::{query_all, query_one, query_value};
use crate::{AgentState, FailureClass, FailureInfo, Sql, Store, StoreError, now_ms};
use rusqlite::params;

/// How a session that used all its turns ended, and the cause of the failure of a task that has
/// too many of them.
const OUT_OF_TURNS: &str = "out_of_turns";

/// What became of the task of a session that used all its turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutOfTurns {
    /// It was not the agent's any more, and stays where it is.
    MovedOn,
    /// Another session goes on with it.
    Queued,
    /// It happened too often, so the task is held.
    Held,
}

/// A stored session, for resuming it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRows {
    pub kind: String,
    pub task_id: Option<String>,
    pub ended: String,
    /// Messages from seq 0 and from the checkpoint on, as stored (JSON).
    pub messages: Vec<(u64, String)>,
    pub checkpoint: Option<(u64, String)>,
    pub compactions: u32,
}

/// A session's newest messages, for the panel to read along.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionTail {
    pub kind: String,
    pub task_id: Option<String>,
    pub started_at: i64,
    /// How it ended; empty while it is open.
    pub ended: String,
    /// The compaction summary and the seq the live turns start at.
    pub checkpoint: Option<(u64, String)>,
    /// `(seq, at, message)`, oldest first, the message as stored (JSON).
    pub messages: Vec<(u64, i64, String)>,
    /// Messages after `after` that the limit left out: the oldest of them.
    pub skipped: u64,
    /// The last assistant message at or before `after`, when `after` was given: the request
    /// that tool results after it answer.
    pub asked: Option<String>,
}

impl Store {
    /// Counts one more good turn, beside what the agent does next.
    ///
    /// # Errors
    /// The store is closed.
    pub async fn add_agent_turn(&self, id: &str) -> Result<(), StoreError> {
        let (id, agent) = (id.to_owned(), id.to_owned());
        self.db
            .post(
                move |c| c.execute("UPDATE agents SET turns = turns + 1 WHERE id = ?1", [id]).ctx("count a turn"),
                move |counted| {
                    if let Err(e) = counted {
                        tracing::warn!(%agent, error = %e, "could not count a turn");
                    }
                },
            )
            .await
    }

    // ---- sessions -----------------------------------------------------------------------------

    /// Starts the agent's next session with its packet (seq 0) and returns its number.
    ///
    /// # Errors
    /// The agent does not exist, or the write failed.
    pub async fn start_agent_session(
        &self,
        agent: &str,
        kind: &str,
        task_id: Option<&str>,
        packet: &str,
    ) -> Result<u32, StoreError> {
        let (agent, kind, task, packet) =
            (agent.to_owned(), kind.to_owned(), task_id.map(str::to_owned), packet.to_owned());
        self.db
            .write(move |c| {
                let session: u32 = query_value(
                    c,
                    "UPDATE agents SET session = session + 1 WHERE id = ?1 RETURNING session",
                    [&agent],
                    |r| r.get(0),
                    "number a session",
                )?;
                let now = now_ms();
                c.execute(
                    "INSERT INTO agent_sessions (agent_id, session, kind, task_id, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![agent, session, kind, task, now],
                )
                .ctx("start a session")?;
                c.execute(
                    "INSERT INTO agent_messages (agent_id, session, seq, at, message) VALUES (?1, ?2, 0, ?3, ?4)",
                    params![agent, session, now, packet],
                )
                .ctx("store a task packet")?;
                Ok(session)
            })
            .await
    }

    /// Stores one message of a session (JSON). Storing the same seq again replaces it.
    ///
    /// # Errors
    /// The write failed.
    pub async fn put_message(
        &self,
        agent: &str,
        session: u32,
        seq: u64,
        message: &str,
        model: Option<&str>,
    ) -> Result<(), StoreError> {
        let (agent, message, model) = (agent.to_owned(), message.to_owned(), model.map(str::to_owned));
        let seq = i64::try_from(seq).map_err(|_| StoreError::Encode("a message seq"))?;
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT OR REPLACE INTO agent_messages (agent_id, session, seq, at, message, model) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![agent, session, seq, now_ms(), message, model],
                )
                .ctx("store a message")
                .map(drop)
            })
            .await
    }

    /// Stores a compaction: the session's live turns start at `first_kept` from now on.
    ///
    /// # Errors
    /// The write failed.
    pub async fn put_checkpoint(
        &self,
        agent: &str,
        session: u32,
        first_kept: u64,
        text: &str,
    ) -> Result<(), StoreError> {
        let (agent, text) = (agent.to_owned(), text.to_owned());
        let seq = i64::try_from(first_kept).map_err(|_| StoreError::Encode("a checkpoint seq"))?;
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agent_sessions SET checkpoint_seq = ?3, checkpoint = ?4, compactions = compactions + 1
                     WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session, seq, text],
                )
                .ctx("store a checkpoint")
                .map(drop)
            })
            .await
    }

    /// Marks a session over, with how it ended.
    ///
    /// # Errors
    /// The write failed.
    pub async fn end_agent_session(&self, agent: &str, session: u32, ended: &str) -> Result<(), StoreError> {
        let (agent, ended) = (agent.to_owned(), ended.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agent_sessions SET ended_at = ?3, ended = ?4 WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session, now_ms(), ended],
                )
                .ctx("end a session")
                .map(drop)
            })
            .await
    }

    /// The agent's latest session of `kind` on `task`, and how it ended (`""` while open).
    ///
    /// # Errors
    /// The read failed.
    pub async fn last_task_session(
        &self,
        agent: &str,
        kind: &str,
        task: &str,
    ) -> Result<Option<(u32, String)>, StoreError> {
        let (agent, kind, task) = (agent.to_owned(), kind.to_owned(), task.to_owned());
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT session, ended FROM agent_sessions WHERE agent_id = ?1 AND kind = ?2 AND task_id = ?3
                     ORDER BY session DESC LIMIT 1",
                    params![agent, kind, task],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read a task's last session",
                )
            })
            .await
    }

    /// Carries an ended session on as the agent's next session, in one transaction: the new
    /// session has the old one's kind, task, packet, checkpoint and the messages from the
    /// checkpoint on, then `message` (JSON) after them. The old session stays as it ended.
    /// Returns the new session's number. A task sent back goes on in the same conversation,
    /// while the agent's latest session stays the one it works in.
    ///
    /// # Errors
    /// There is no such session, or the write failed.
    pub async fn continue_agent_session(&self, agent: &str, from: u32, message: &str) -> Result<u32, StoreError> {
        let (agent, message) = (agent.to_owned(), message.to_owned());
        self.db
            .write(move |c| {
                let checkpoint_seq: i64 = query_value(
                    c,
                    "SELECT checkpoint_seq FROM agent_sessions WHERE agent_id = ?1 AND session = ?2",
                    params![agent, from],
                    |r| r.get(0),
                    "read the session to carry on",
                )?;
                let session: u32 = query_value(
                    c,
                    "UPDATE agents SET session = session + 1 WHERE id = ?1 RETURNING session",
                    [&agent],
                    |r| r.get(0),
                    "number a session",
                )?;
                let now = now_ms();
                c.execute(
                    "INSERT INTO agent_sessions (agent_id, session, kind, task_id, started_at, checkpoint_seq, checkpoint, compactions)
                     SELECT agent_id, ?3, kind, task_id, ?4, checkpoint_seq, checkpoint, compactions FROM agent_sessions
                     WHERE agent_id = ?1 AND session = ?2",
                    params![agent, from, session, now],
                )
                .ctx("carry a session on")?;
                c.execute(
                    "INSERT INTO agent_messages (agent_id, session, seq, at, message, model)
                     SELECT agent_id, ?3, seq, at, message, model FROM agent_messages
                     WHERE agent_id = ?1 AND session = ?2 AND (seq = 0 OR seq >= ?4)",
                    params![agent, from, session, checkpoint_seq],
                )
                .ctx("carry a session's messages on")?;
                let last: i64 = query_value(
                    c,
                    "SELECT COALESCE(MAX(seq), 0) FROM agent_messages WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session],
                    |r| r.get(0),
                    "read the last seq",
                )?;
                c.execute(
                    "INSERT INTO agent_messages (agent_id, session, seq, at, message) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![agent, session, last.saturating_add(1).max(checkpoint_seq).max(1), now, message],
                )
                .ctx("store a message")?;
                Ok(session)
            })
            .await
    }

    /// Takes a task back from `agent` and pauses the agent with `reason`, in one transaction:
    /// the session `ended` (number and label), if given, is ended; the task goes back to the
    /// queue only if `agent` still has it running (an agent never takes back a task that moved
    /// on); the agent lets go of it. Returns whether the task went back.
    ///
    /// # Errors
    /// The write failed.
    pub async fn park_agent(
        &self,
        agent: &str,
        task: &str,
        ended: Option<(u32, &str)>,
        reason: &str,
    ) -> Result<bool, StoreError> {
        let (agent, task, reason) = (agent.to_owned(), task.to_owned(), reason.to_owned());
        let ended = ended.map(|(n, how)| (n, how.to_owned()));
        self.db
            .write(move |c| {
                let now = now_ms();
                if let Some((session, how)) = &ended {
                    c.execute(
                        "UPDATE agent_sessions SET ended_at = ?3, ended = ?4 WHERE agent_id = ?1 AND session = ?2",
                        params![agent, session, now, how],
                    )
                    .ctx("end a session")?;
                }
                let released = crate::tasks::release(c, &task, &agent)?;
                c.execute(
                    "UPDATE agents SET state = ?3, paused_reason = ?4, doing = '', updated_at = ?5,
                         data = json_set(data, '$.paused_at', ?5),
                         task_id = CASE WHEN task_id = ?2 THEN NULL ELSE task_id END
                     WHERE id = ?1",
                    params![agent, task, AgentState::Paused, reason, now],
                )
                .ctx("park an agent")?;
                Ok(released)
            })
            .await
    }

    /// Lets `agent` go of `task` without holding it for a failure: the task goes back to the
    /// queue only if `agent` still has it running, the agent's task clears, and a free agent
    /// becomes idle (a pause or stop it already has stays). Used when a session could not start
    /// because its worker was full or quarantined, so the task is simply tried again later.
    /// Returns whether the task went back.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_agent_task(&self, agent: &str, task: &str) -> Result<bool, StoreError> {
        let (agent, task) = (agent.to_owned(), task.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let released = crate::tasks::release(c, &task, &agent)?;
                c.execute(
                    "UPDATE agents SET doing = '', updated_at = ?3,
                         state = CASE WHEN state IN ('paused', 'stopped') THEN state ELSE 'idle' END,
                         paused_reason = CASE WHEN state IN ('paused', 'stopped') THEN paused_reason ELSE '' END,
                         task_id = CASE WHEN task_id = ?2 THEN NULL ELSE task_id END
                     WHERE id = ?1",
                    params![agent, task, now],
                )
                .ctx("release an agent's task")?;
                Ok(released)
            })
            .await
    }

    /// Ends a session that used all its turns, in one transaction. The agent lets go of the task and is
    /// free: nothing is wrong with it. The task goes back to the queue, if the agent still has it
    /// running; the `limit`th time that happens to it, it is held instead, with `reason` as its failure.
    ///
    /// # Errors
    /// The write failed.
    pub async fn out_of_turns(
        &self,
        agent: &str,
        task: &str,
        session: u32,
        reason: &str,
        limit: u32,
    ) -> Result<OutOfTurns, StoreError> {
        let (agent, task, reason) = (agent.to_owned(), task.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE agent_sessions SET ended_at = ?3, ended = ?4 WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session, now, OUT_OF_TURNS],
                )
                .ctx("end a session out of turns")?;
                let released = crate::tasks::release(c, &task, &agent)?;
                c.execute(
                    "UPDATE agents SET doing = '', updated_at = ?3,
                         state = CASE WHEN state IN ('paused', 'stopped') THEN state ELSE 'idle' END,
                         task_id = CASE WHEN task_id = ?2 THEN NULL ELSE task_id END
                     WHERE id = ?1",
                    params![agent, task, now],
                )
                .ctx("free an agent out of turns")?;
                if !released {
                    return Ok(OutOfTurns::MovedOn);
                }
                let times: u32 = query_value(
                    c,
                    "SELECT COUNT(*) FROM agent_sessions WHERE task_id = ?1 AND ended = ?2",
                    params![task, OUT_OF_TURNS],
                    |r| r.get(0),
                    "count a task's sessions out of turns",
                )?;
                if times < limit {
                    return Ok(OutOfTurns::Queued);
                }
                let failure = FailureInfo::now(OUT_OF_TURNS, &reason, now, None, Some(FailureClass::TaskCode));
                crate::tasks::record_failure(c, &task, &failure, true)?;
                Ok(OutOfTurns::Held)
            })
            .await
    }

    /// A session as stored: what resuming it needs.
    ///
    /// # Errors
    /// The read failed.
    pub async fn agent_session(&self, agent: &str, session: u32) -> Result<Option<SessionRows>, StoreError> {
        let agent = agent.to_owned();
        self.db
            .read(move |c| {
                let head = query_one(
                    c,
                    "SELECT kind, task_id, ended, checkpoint_seq, checkpoint, compactions FROM agent_sessions
                     WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, u32>(5)?,
                        ))
                    },
                    "read a session",
                )?;
                let Some((kind, task_id, ended, cp_seq, cp, compactions)) = head else { return Ok(None) };
                let messages = query_all(
                    c,
                    "SELECT seq, message FROM agent_messages WHERE agent_id = ?1 AND session = ?2
                     AND (seq = 0 OR seq >= ?3) ORDER BY seq",
                    params![agent, session, cp_seq],
                    |r| Ok((u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0), r.get::<_, String>(1)?)),
                    ("prepare messages", "read messages"),
                )?;
                let checkpoint = cp.map(|text| (u64::try_from(cp_seq).unwrap_or(0), text));
                Ok(Some(SessionRows { kind, task_id, ended, messages, checkpoint, compactions }))
            })
            .await
    }

    /// A session's newest messages, for reading along: the packet (seq 0) and the messages from
    /// the checkpoint on, as [`Store::agent_session`] gives them, but only those after `after`
    /// and at most the newest `limit` of them.
    ///
    /// # Errors
    /// The read failed.
    pub async fn session_tail(
        &self,
        agent: &str,
        session: u32,
        after: Option<u64>,
        limit: u32,
    ) -> Result<Option<SessionTail>, StoreError> {
        let agent = agent.to_owned();
        let after = after.map_or(-1, |a| i64::try_from(a).unwrap_or(i64::MAX));
        self.db
            .read(move |c| {
                let head = query_one(
                    c,
                    "SELECT kind, task_id, started_at, ended, checkpoint_seq, checkpoint FROM agent_sessions
                     WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                    "read a session",
                )?;
                let Some((kind, task_id, started_at, ended, cp_seq, cp)) = head else { return Ok(None) };
                // One index pass: the window count is the number of newer messages before LIMIT,
                // so the total no longer needs a second scan of the same range.
                let rows: Vec<(u64, i64, String, i64)> = query_all(
                    c,
                    "SELECT seq, at, message, COUNT(*) OVER () FROM agent_messages
                     WHERE agent_id = ?1 AND session = ?2
                       AND (seq = 0 OR seq >= ?3) AND seq > ?4 ORDER BY seq DESC LIMIT ?5",
                    params![agent, session, cp_seq, after, limit],
                    |r| Ok((u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0), r.get(1)?, r.get(2)?, r.get(3)?)),
                    ("prepare new messages", "read new messages"),
                )?;
                let newer = match rows.first() {
                    Some(&(_, _, _, total)) => total,
                    // A zero limit leaves no row to carry the window count.
                    None if limit == 0 => query_value(
                        c,
                        "SELECT COUNT(*) FROM agent_messages WHERE agent_id = ?1 AND session = ?2
                         AND (seq = 0 OR seq >= ?3) AND seq > ?4",
                        params![agent, session, cp_seq, after],
                        |r| r.get(0),
                        "count new messages",
                    )?,
                    None => 0,
                };
                let mut messages: Vec<(u64, i64, String)> =
                    rows.into_iter().map(|(seq, at, message, _)| (seq, at, message)).collect();
                messages.reverse();
                // The assistant message that tool results right after `after` answer: a reader
                // that has it already still learns the names of the tools.
                let asked = if after >= 0 {
                    query_one(
                        c,
                        "SELECT message FROM agent_messages WHERE agent_id = ?1 AND session = ?2 AND seq <= ?3
                         AND (seq = 0 OR seq >= ?4)
                         AND CASE WHEN json_valid(message) THEN json_extract(message, '$.role') END = 'assistant'
                         ORDER BY seq DESC LIMIT 1",
                        params![agent, session, after, cp_seq],
                        |r| r.get::<_, String>(0),
                        "read the last request",
                    )?
                } else {
                    None
                };
                let kept = u64::try_from(messages.len()).unwrap_or(u64::MAX);
                let skipped = u64::try_from(newer).unwrap_or(0).saturating_sub(kept);
                let checkpoint = cp.map(|text| (u64::try_from(cp_seq).unwrap_or(0), text));
                Ok(Some(SessionTail { kind, task_id, started_at, ended, checkpoint, messages, skipped, asked }))
            })
            .await
    }
}

#[cfg(test)]
#[path = "sessions_tests.rs"]
mod tests;
