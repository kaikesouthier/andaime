//! Agents, their sessions and messages, and the bad turns they threw away.
//!
//! An agent is a row; its work is a series of sessions (one per task, plan or review), and a
//! session is its messages in order. A session's message is stored before the agent goes on,
//! so an agent resumes from these rows after any stop.

use crate::query::{query_all, query_one, query_value};
use crate::{AgentOrigin, AgentState, FailureClass, FailureInfo, Sql, Store, StoreError, json_column, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// The paused_reason of an extra retired by the dynamic pool. Watch auto-retry only scans
/// `Paused`, and resume_all skips `Stopped`, so this hold is inert until re-activated.
pub const POOL_RETIRED_REASON: &str = "pool: retired";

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

/// One agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentRow {
    pub id: String,
    pub run_id: i64,
    pub cluster: String,
    pub role: String,
    pub state: AgentState,
    pub updated_at: i64,
    pub worker_id: Option<String>,
    pub task_id: Option<String>,
    pub doing: String,
    pub turns: u32,
    /// The latest session number; 0 before the first.
    pub session: u32,
    pub paused_reason: String,
    /// What else the panel shows: the status block, the layer sizes, the last call.
    pub data: Value,
    /// Who may retire this row: the configured floor, the dynamic pool or the owner.
    pub origin: AgentOrigin,
}

impl AgentRow {
    /// Whether the dynamic pool retired this row: an extra stopped with the pool's reason.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.origin == AgentOrigin::Extra
            && self.state == AgentState::Stopped
            && self.paused_reason == POOL_RETIRED_REASON
    }
}

/// An agent to create, or to move into a new run.
#[derive(Clone, Debug)]
pub struct NewAgent {
    pub id: String,
    pub run_id: i64,
    pub cluster: String,
    pub role: String,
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

/// Bad turns of one agent, counted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct BadTurnCount {
    pub kind: String,
    pub resolution: String,
    pub n: u32,
}

const AGENT_COLS: &str = "id, run_id, cluster, role, state, updated_at, worker_id, task_id, doing, turns, session, paused_reason, data, origin";

fn agent_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRow> {
    Ok(AgentRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        cluster: r.get(2)?,
        role: r.get(3)?,
        state: r.get(4)?,
        updated_at: r.get(5)?,
        worker_id: r.get(6)?,
        task_id: r.get(7)?,
        doing: r.get(8)?,
        turns: r.get(9)?,
        session: r.get(10)?,
        paused_reason: r.get(11)?,
        data: json_column(r, 12)?,
        origin: r.get(13)?,
    })
}

/// The next free `{prefix}-NN` id across every run, starting after the highest numeric suffix
/// of that prefix (`instr` prefix match, so no `LIKE` wildcards) and skipping ids held by any run.
fn next_agent_id(c: &Connection, prefix: &str) -> Result<String, StoreError> {
    let pattern = format!("{prefix}-");
    let ids: Vec<String> = query_all(
        c,
        "SELECT id FROM agents WHERE instr(id, ?1) = 1",
        [pattern.as_str()],
        |r| r.get(0),
        ("prepare agent ids", "read agent ids"),
    )?;
    let mut max = 0u32;
    for id in &ids {
        if let Some(n) = id.strip_prefix(&pattern).and_then(|s| s.parse::<u32>().ok()) {
            max = max.max(n);
        }
    }
    let mut n = max.checked_add(1).ok_or(StoreError::Refused("the agent id space is exhausted"))?;
    loop {
        let id = format!("{prefix}-{n:02}");
        let exists: Option<u32> =
            query_one(c, "SELECT 1 FROM agents WHERE id = ?1", [id.as_str()], |r| r.get(0), "check an agent id")?;
        if exists.is_none() {
            return Ok(id);
        }
        n = n.checked_add(1).ok_or(StoreError::Refused("the agent id space is exhausted"))?;
    }
}

/// The agents a worker has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentsOn {
    pub agents: u32,
    /// Those of them that hold a task.
    pub on_a_task: u32,
    /// Those of them that build nothing: the researchers.
    pub light: u32,
    /// Those of the light ones that have something to do: a task, or the pool added them for one.
    pub light_at_work: u32,
}

/// Whether the agent there already, `agents`, is of the same project as run `?2`. An agent of
/// another project is never taken: its work is not this project's to take.
const OF_THE_PROJECT: &str = "(SELECT r.project FROM runs r WHERE r.id = agents.run_id)
                              = (SELECT r.project FROM runs r WHERE r.id = ?2)";

fn set_activity(c: &Connection, id: &str, state: AgentState, doing: &str) -> Result<(), StoreError> {
    c.execute(
        "UPDATE agents SET state = ?2, doing = ?3, updated_at = ?4 WHERE id = ?1 AND state NOT IN (?5, ?6)",
        params![id, state, doing, now_ms(), AgentState::Paused, AgentState::Stopped],
    )
    .ctx("set an agent's activity")
    .map(drop)
}

impl Store {
    /// Creates an agent, or moves an existing one of the project into `run_id` (keeping its
    /// sessions). An agent that was busy comes back idle: whatever it held is handed out again.
    ///
    /// The center's agents hold no work, so one that another project left under this name is taken
    /// over: before names said whose they are, every project's overseer was the same row.
    ///
    /// # Errors
    /// The write failed, or the name is that of another project's agent.
    pub async fn upsert_agent(&self, a: NewAgent) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        &format!(
                            "INSERT INTO agents (id, run_id, cluster, role, state, updated_at)
                             VALUES (?1, ?2, ?3, ?4, 'idle', ?5)
                             ON CONFLICT (id) DO UPDATE SET run_id = ?2, cluster = ?3, role = ?4, updated_at = ?5,
                                 state = CASE WHEN run_id = ?2 THEN state ELSE 'idle' END,
                                 task_id = CASE WHEN run_id = ?2 THEN task_id ELSE NULL END
                             WHERE {OF_THE_PROJECT} OR (agents.cluster = 'center' AND ?3 = 'center')"
                        ),
                        params![a.id, a.run_id, a.cluster, a.role, now_ms()],
                    )
                    .ctx("upsert an agent")?;
                if n == 0 {
                    return Err(StoreError::Refused("an agent of another project has that name"));
                }
                Ok(())
            })
            .await
    }

    /// Creates or updates one row of the configured floor (`origin = configured`). A new row is
    /// idle; on conflict the run, cluster and role are updated and the row is promoted to
    /// configured. Moving in from another run clears its task and comes back idle; a pool-retired
    /// extra becomes an active idle base agent. Any other hold and any held task stay as they are.
    /// Returns whether the row is this run's now: the agent of another project is left alone.
    ///
    /// # Errors
    /// The write failed.
    pub async fn ensure_configured_agent(&self, a: NewAgent) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                c.execute(
                    &format!(
                        "INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin)
                     VALUES (?1, ?2, ?3, ?4, 'idle', ?5, 'configured')
                     ON CONFLICT (id) DO UPDATE SET
                         run_id = ?2, cluster = ?3, role = ?4, updated_at = ?5, origin = 'configured',
                         state = CASE
                             WHEN agents.run_id <> ?2 THEN 'idle'
                             WHEN agents.origin = 'extra' AND agents.state = 'stopped'
                                  AND agents.paused_reason = ?6 THEN 'idle'
                             ELSE agents.state END,
                         paused_reason = CASE
                             WHEN agents.run_id <> ?2 THEN ''
                             WHEN agents.origin = 'extra' AND agents.state = 'stopped' AND agents.paused_reason = ?6
                                 THEN ''
                             ELSE agents.paused_reason END,
                         task_id = CASE WHEN agents.run_id <> ?2 THEN NULL ELSE agents.task_id END
                     WHERE {OF_THE_PROJECT}"
                    ),
                    params![a.id, a.run_id, a.cluster, a.role, now_ms(), POOL_RETIRED_REASON],
                )
                .ctx("ensure a configured agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Creates one extra row of the dynamic pool (`origin = extra`) in `run_id`, unless the run
    /// already has `max_extra` extra rows (active and retired both count). The id comes from
    /// [`next_agent_id`], allocated inside the write so it cannot race another creation.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_extra_agent(
        &self,
        run_id: i64,
        cluster: &str,
        role: &str,
        prefix: &str,
        max_extra: u32,
    ) -> Result<Option<String>, StoreError> {
        let (cluster, role, prefix) = (cluster.to_owned(), role.to_owned(), prefix.to_owned());
        self.db
            .write(move |c| {
                let count: u32 = query_value(
                    c,
                    "SELECT COUNT(*) FROM agents WHERE run_id = ?1 AND origin = 'extra'",
                    [run_id],
                    |r| r.get(0),
                    "count the run's extras",
                )?;
                if count >= max_extra {
                    return Ok(None);
                }
                let id = next_agent_id(c, &prefix)?;
                c.execute(
                    "INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin)
                     VALUES (?1, ?2, ?3, ?4, 'idle', ?5, 'extra')",
                    params![id, run_id, cluster, role, now_ms()],
                )
                .ctx("create an extra agent")?;
                Ok(Some(id))
            })
            .await
    }

    /// Creates one owner-created agent (`origin = owner`) in `run_id`; the dynamic pool never
    /// retires it. The id is allocated inside the write, globally unique across runs.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_owner_agent(
        &self,
        run_id: i64,
        cluster: &str,
        role: &str,
        prefix: &str,
    ) -> Result<String, StoreError> {
        let (cluster, role, prefix) = (cluster.to_owned(), role.to_owned(), prefix.to_owned());
        self.db
            .write(move |c| {
                let id = next_agent_id(c, &prefix)?;
                c.execute(
                    "INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin)
                     VALUES (?1, ?2, ?3, ?4, 'idle', ?5, 'owner')",
                    params![id, run_id, cluster, role, now_ms()],
                )
                .ctx("create an owner agent")?;
                Ok(id)
            })
            .await
    }

    /// Re-activates a retired extra into `cluster` and `role`: idle, no hold, no worker, no task,
    /// stored checkout paths cleared. The row, its session counter and its history stay. Returns
    /// whether it was retired and moved.
    ///
    /// # Errors
    /// The write failed.
    pub async fn reactivate_extra_agent(&self, id: &str, cluster: &str, role: &str) -> Result<bool, StoreError> {
        let (id, cluster, role) = (id.to_owned(), cluster.to_owned(), role.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET
                         state = 'idle', paused_reason = '', cluster = ?2, role = ?3,
                         worker_id = NULL, task_id = NULL, updated_at = ?4,
                         data = CASE WHEN json_valid(data) THEN json_remove(data, '$.workspaces') ELSE data END
                     WHERE id = ?1 AND origin = 'extra' AND state = 'stopped'
                       AND paused_reason = ?5 AND task_id IS NULL",
                    params![id, cluster, role, now_ms(), POOL_RETIRED_REASON],
                )
                .ctx("reactivate an extra agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Makes a configured agent an extra: the owner lowered its cluster's number, so it finishes
    /// what it holds and may then retire. [`Self::ensure_configured_agent`] takes it back.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_configured_agent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET origin = 'extra' WHERE id = ?1 AND origin = 'configured' AND cluster <> 'center'",
                    params![id],
                )
                .ctx("release a configured agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Retires an idle, taskless extra (`origin = extra`) with no open latest session: stopped
    /// with [`POOL_RETIRED_REASON`], off its worker, kept in the table. Refuses configured and
    /// owner rows, held or busy rows, rows naming a task, control-cluster (`center`) rows,
    /// open sessions and rows owning a task that is in the gate or came back from it (pinned
    /// until the task moves on).
    ///
    /// # Errors
    /// The write failed.
    pub async fn retire_extra_agent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET
                         state = 'stopped', paused_reason = ?2, doing = '', worker_id = NULL, updated_at = ?3
                     WHERE id = ?1 AND origin = 'extra' AND cluster <> 'center'
                       AND state = 'idle' AND task_id IS NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM tasks t WHERE t.state IN ('sent_back', 'gate') AND t.owner = agents.id
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM agent_sessions s
                           WHERE s.agent_id = agents.id AND s.session = agents.session AND s.ended = ''
                       )",
                    params![id, POOL_RETIRED_REASON, now_ms()],
                )
                .ctx("retire an extra agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// The run's agents.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn agents(&self, run_id: i64) -> Result<Vec<AgentRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {AGENT_COLS} FROM agents WHERE run_id = ?1 ORDER BY id"),
                    [run_id],
                    agent_from_row,
                    ("prepare agents", "list agents"),
                )
            })
            .await
    }

    /// The run's agents without what they do and their `data`, each with what its task is called
    /// (empty without one): for a drawing of all of them, again and again.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn agents_in_short(&self, run_id: i64) -> Result<Vec<(AgentRow, String)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT a.id, a.run_id, a.cluster, a.role, a.state, a.updated_at, a.worker_id, a.task_id, '',
                            a.turns, a.session, a.paused_reason, 'null', a.origin, coalesce(t.title, '')
                     FROM agents a LEFT JOIN tasks t ON t.id = a.task_id WHERE a.run_id = ?1 ORDER BY a.id",
                    [run_id],
                    |r| Ok((agent_from_row(r)?, r.get(14)?)),
                    ("prepare agents in short", "list agents in short"),
                )
            })
            .await
    }

    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn agent(&self, id: &str) -> Result<Option<AgentRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {AGENT_COLS} FROM agents WHERE id = ?1"),
                    [id],
                    agent_from_row,
                    "read an agent",
                )
            })
            .await
    }

    /// Sets what the agent is doing now. A held agent (paused or stopped) stays held: what its
    /// session does while it winds down does not undo the hold; [`Store::set_agent_hold`] does.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_activity(&self, id: &str, state: AgentState, doing: &str) -> Result<(), StoreError> {
        let (id, doing) = (id.to_owned(), doing.to_owned());
        self.db.write(move |c| set_activity(c, &id, state, &doing)).await
    }

    /// As [`Store::set_agent_activity`], for a session that goes on meanwhile: the write is queued,
    /// before any that is asked for later, and `done` hears on the store's own thread what came of
    /// it. An agent changes what it does three times a turn, and nothing it does next depends on
    /// that being on the disk.
    ///
    /// # Errors
    /// The store is closed.
    pub async fn note_agent_activity(
        &self,
        id: &str,
        state: AgentState,
        doing: &str,
        done: impl FnOnce(Result<(), StoreError>) + Send + 'static,
    ) -> Result<(), StoreError> {
        let (id, doing) = (id.to_owned(), doing.to_owned());
        self.db.post(move |c| set_activity(c, &id, state, &doing), done).await
    }

    /// Pauses (or stops) an agent with a reason, or brings it back to idle.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_hold(&self, id: &str, state: AgentState, reason: &str) -> Result<(), StoreError> {
        let (id, reason) = (id.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET state = ?2, paused_reason = ?3, doing = '', updated_at = ?4 WHERE id = ?1",
                    params![id, state, reason, now_ms()],
                )
                .ctx("hold an agent")
                .map(drop)
            })
            .await
    }

    /// Gives an agent a task (or none) and the worker it works on.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_work(
        &self,
        id: &str,
        task_id: Option<&str>,
        worker_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let (id, task, worker) = (id.to_owned(), task_id.map(str::to_owned), worker_id.map(str::to_owned));
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET task_id = ?2, worker_id = COALESCE(?3, worker_id), updated_at = ?4 WHERE id = ?1",
                    params![id, task, worker, now_ms()],
                )
                .ctx("set an agent's work")
                .map(drop)
            })
            .await
    }

    /// Takes an agent without a task off its worker, so nothing is handed to it there: no
    /// worker can run it now. Returns whether it had a worker and no task.
    ///
    /// # Errors
    /// The write failed.
    pub async fn unplace_agent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET worker_id = NULL, updated_at = ?2
                     WHERE id = ?1 AND task_id IS NULL AND worker_id IS NOT NULL",
                    params![id, now_ms()],
                )
                .ctx("take an agent off its worker")
                .map(|n| n == 1)
            })
            .await
    }

    /// Moves an agent that is idle (no task, no session, not held) to another cluster, updating
    /// its cluster and role and clearing its stored checkout paths. Returns whether it moved.
    /// A held agent, or one whose row still names a task, is never moved.
    ///
    /// # Errors
    /// The write failed.
    pub async fn reassign_idle_agent(&self, id: &str, cluster: &str, role: &str) -> Result<bool, StoreError> {
        let (id, cluster, role) = (id.to_owned(), cluster.to_owned(), role.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET cluster = ?2, role = ?3, updated_at = ?4,
                         data = CASE WHEN json_valid(data) THEN json_remove(data, '$.workspaces') ELSE data END
                     WHERE id = ?1 AND state = ?5 AND task_id IS NULL",
                    params![id, cluster, role, now_ms(), AgentState::Idle],
                )
                .ctx("reassign an idle agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Sets one key of the agent's `data` (the status block, the layer sizes, the last call).
    ///
    /// # Errors
    /// The value cannot be encoded, or the write failed.
    pub async fn set_agent_data(&self, id: &str, key: &str, value: &Value) -> Result<(), StoreError> {
        let path = format!("$.{key}");
        let value = serde_json::to_string(value).map_err(|_| StoreError::Encode("agent data"))?;
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET data = json_set(data, ?2, json(?3)) WHERE id = ?1",
                    params![id, path, value],
                )
                .ctx("set agent data")
                .map(drop)
            })
            .await
    }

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
                         task_id = CASE WHEN task_id = ?2 THEN NULL ELSE task_id END
                     WHERE id = ?1",
                    params![agent, task, AgentState::Paused, reason, now],
                )
                .ctx("park an agent")?;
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

    /// The agents of run `run_id` placed on worker `worker`, by id, each with when its latest
    /// session started (`None` before its first).
    ///
    /// # Errors
    /// The read failed.
    pub async fn agents_on_worker(
        &self,
        run_id: i64,
        worker: &str,
    ) -> Result<Vec<(AgentRow, Option<i64>)>, StoreError> {
        let worker = worker.to_owned();
        self.db
            .read(move |c| {
                let cols = AGENT_COLS.split(", ").map(|col| format!("a.{col}")).collect::<Vec<_>>().join(", ");
                query_all(
                    c,
                    &format!(
                        "SELECT {cols}, s.started_at FROM agents a
                         LEFT JOIN agent_sessions s ON s.agent_id = a.id AND s.session = a.session
                         WHERE a.run_id = ?1 AND a.worker_id = ?2 ORDER BY a.id"
                    ),
                    params![run_id, worker],
                    |r| Ok((agent_from_row(r)?, r.get::<_, Option<i64>>(14)?)),
                    ("prepare a worker's agents", "read a worker's agents"),
                )
            })
            .await
    }

    /// Non-control, non-retired agents of those of `runs` that are not done: the potential stream
    /// users of the controller's worker providers, for the dynamic pool's ceiling. Control rows
    /// (`cluster = 'center'`) are excluded.
    ///
    /// # Errors
    /// The read failed.
    pub async fn active_worker_agents(&self, runs: &[i64]) -> Result<u32, StoreError> {
        let runs = serde_json::to_string(runs).map_err(|_| StoreError::Encode("the runs"))?;
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*) FROM agents a JOIN runs r ON r.id = a.run_id
                     WHERE a.run_id IN (SELECT value FROM json_each(?2)) AND r.done_at IS NULL
                       AND a.cluster <> 'center'
                       AND NOT (a.origin = 'extra' AND a.state = 'stopped' AND a.paused_reason = ?1)",
                    params![POOL_RETIRED_REASON, runs],
                    |r| r.get(0),
                    "count active worker agents",
                )
            })
            .await
    }

    /// Those of [`Self::active_worker_agents`] that have something to do: a task, or the pool added
    /// them for one. An agent without a task asks no model.
    ///
    /// # Errors
    /// The read failed.
    pub async fn agents_at_work(&self, runs: &[i64]) -> Result<u32, StoreError> {
        let runs = serde_json::to_string(runs).map_err(|_| StoreError::Encode("the runs"))?;
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*) FROM agents a JOIN runs r ON r.id = a.run_id
                     WHERE a.run_id IN (SELECT value FROM json_each(?2)) AND r.done_at IS NULL
                       AND a.cluster <> 'center' AND (a.task_id IS NOT NULL OR a.origin = 'extra')
                       AND NOT (a.origin = 'extra' AND a.state = 'stopped' AND a.paused_reason = ?1)",
                    params![POOL_RETIRED_REASON, runs],
                    |r| r.get(0),
                    "count the agents at work",
                )
            })
            .await
    }

    /// Non-retired worker-cluster agents assigned to each worker now, of those of `runs` that are
    /// not done (`None`: of every run): what they add to a worker's load beside its open calls.
    ///
    /// # Errors
    /// The read failed.
    pub async fn agents_on_workers(&self, runs: Option<&[i64]>) -> Result<BTreeMap<String, AgentsOn>, StoreError> {
        let runs = runs.map(serde_json::to_string).transpose().map_err(|_| StoreError::Encode("the runs"))?;
        self.db
            .read(move |c| {
                let rows: Vec<(String, AgentsOn)> = query_all(
                    c,
                    "SELECT a.worker_id, COUNT(*), COUNT(a.task_id),
                            COUNT(CASE WHEN a.role = 'researcher' THEN 1 END),
                            COUNT(CASE WHEN a.role = 'researcher' AND (a.task_id IS NOT NULL OR a.origin = 'extra')
                                       THEN 1 END)
                     FROM agents a JOIN runs r ON r.id = a.run_id
                     WHERE (?2 IS NULL OR a.run_id IN (SELECT value FROM json_each(?2))) AND r.done_at IS NULL
                       AND a.worker_id IS NOT NULL AND a.cluster <> 'center'
                       AND NOT (a.origin = 'extra' AND a.state = 'stopped' AND a.paused_reason = ?1)
                     GROUP BY a.worker_id",
                    params![POOL_RETIRED_REASON, runs],
                    |r| {
                        let (agents, on_a_task) = (r.get(1)?, r.get(2)?);
                        let (light, light_at_work) = (r.get(3)?, r.get(4)?);
                        Ok((r.get(0)?, AgentsOn { agents, on_a_task, light, light_at_work }))
                    },
                    ("prepare agents per worker", "count agents per worker"),
                )?;
                Ok(rows.into_iter().collect())
            })
            .await
    }

    // ---- bad turns ----------------------------------------------------------------------------

    /// Records the bad attempts of one turn and how they ended.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_bad_turns(
        &self,
        agent: &str,
        bad: Vec<(String, String)>,
        resolution: &str,
    ) -> Result<(), StoreError> {
        let (agent, resolution) = (agent.to_owned(), resolution.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let mut st = c
                    .prepare_cached(
                        "INSERT INTO bad_turns (at, agent_id, kind, detail, resolution) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .ctx("prepare bad turns")?;
                for (kind, detail) in bad {
                    st.execute(params![now, agent, kind, detail, resolution]).ctx("record a bad turn")?;
                }
                Ok(())
            })
            .await
    }

    /// An agent's bad turns since `since_ms`, by kind and resolution.
    ///
    /// # Errors
    /// The read failed.
    pub async fn bad_turn_counts(&self, agent: &str, since_ms: i64) -> Result<Vec<BadTurnCount>, StoreError> {
        let agent = agent.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT kind, resolution, COUNT(*) FROM bad_turns WHERE agent_id = ?1 AND at >= ?2
                     GROUP BY kind, resolution ORDER BY COUNT(*) DESC, kind",
                    params![agent, since_ms],
                    |r| Ok(BadTurnCount { kind: r.get(0)?, resolution: r.get(1)?, n: r.get(2)? }),
                    ("prepare bad turn counts", "count bad turns"),
                )
            })
            .await
    }

    /// Bad turns of every agent since `since_ms`, and how many of the turns' runs parked.
    ///
    /// # Errors
    /// The read failed.
    pub async fn bad_turns_since(&self, since_ms: i64) -> Result<(u32, u32), StoreError> {
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*), COALESCE(SUM(resolution = 'parked'), 0) FROM bad_turns WHERE at >= ?1",
                    [since_ms],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "count recent bad turns",
                )
            })
            .await
    }

    /// The bad turns of every agent of run `run_id` since `since_ms`, by kind and resolution.
    ///
    /// # Errors
    /// The read failed.
    pub async fn run_bad_turn_counts(&self, run_id: i64, since_ms: i64) -> Result<Vec<BadTurnCount>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT b.kind, b.resolution, COUNT(*) FROM bad_turns b JOIN agents a ON a.id = b.agent_id
                     WHERE a.run_id = ?1 AND b.at >= ?2
                     GROUP BY b.kind, b.resolution ORDER BY COUNT(*) DESC, b.kind",
                    params![run_id, since_ms],
                    |r| Ok(BadTurnCount { kind: r.get(0)?, resolution: r.get(1)?, n: r.get(2)? }),
                    ("prepare the run's bad turn counts", "count the run's bad turns"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    async fn with_agent() -> (tempfile::TempDir, Store, i64) {
        let (d, s) = store().await;
        let run = s.current_run("p").await.unwrap();
        s.upsert_agent(NewAgent {
            id: "builder-01".into(),
            run_id: run.id,
            cluster: "build".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
        (d, s, run.id)
    }

    /// The agent does not wait for the disk, and who listens hears of it only once it is there.
    #[tokio::test]
    async fn what_an_agent_does_is_told_when_it_is_stored() {
        let (_dir, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let new = NewAgent { id: "builder-01".into(), run_id: run, cluster: "build".into(), role: "builder".into() };
        s.upsert_agent(new).await.unwrap();
        for n in 0..20 {
            let (tell, told) = tokio::sync::oneshot::channel();
            let doing = format!("shell: {n}");
            s.note_agent_activity("builder-01", AgentState::Tool, &doing, move |noted| {
                let _ = tell.send(noted.is_ok());
            })
            .await
            .unwrap();
            assert!(told.await.unwrap());
            let a = s.agent("builder-01").await.unwrap().unwrap();
            assert_eq!((a.state, a.doing), (AgentState::Tool, doing));
        }
    }

    #[tokio::test]
    async fn an_agent_is_created_idle_and_changes_state() {
        let (_d, s, run) = with_agent().await;
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.run_id, a.session, a.origin), (AgentState::Idle, run, 0, AgentOrigin::Configured));
        s.set_agent_activity("builder-01", AgentState::Tool, "shell: pytest").await.unwrap();
        s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
        // Not waited for, but there before what is written next.
        s.add_agent_turn("builder-01").await.unwrap();
        s.set_agent_data("builder-01", "status", &serde_json::json!({"done": "x"})).await.unwrap();
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(
            (a.state, a.doing.as_str(), a.task_id.as_deref(), a.worker_id.as_deref()),
            (AgentState::Tool, "shell: pytest", Some("T-001"), Some("w-02"))
        );
        assert_eq!(a.data["status"]["done"], "x");
        assert_eq!(a.turns, 1);
        assert_eq!(s.agents(run).await.unwrap().len(), 1);
        let short = AgentRow { doing: String::new(), data: Value::Null, ..a };
        assert_eq!(s.agents_in_short(run).await.unwrap(), [(short, String::new())], "its task is not there");
    }

    #[tokio::test]
    async fn only_an_agent_without_a_task_is_taken_off_its_worker() {
        let (_d, s, _) = with_agent().await;
        assert!(!s.unplace_agent("builder-01").await.unwrap(), "it has no worker yet");
        s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
        assert!(!s.unplace_agent("builder-01").await.unwrap(), "its checkout is on that worker");
        s.set_agent_work("builder-01", None, None).await.unwrap();
        assert!(s.unplace_agent("builder-01").await.unwrap());
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().worker_id, None);
    }

    #[tokio::test]
    async fn only_an_idle_agent_without_a_task_moves_to_another_cluster() {
        let (_d, s, _) = with_agent().await;
        s.set_agent_data("builder-01", "workspaces", &serde_json::json!({"T-001": "/w/agents/builder-01/T-001"}))
            .await
            .unwrap();
        assert!(s.reassign_idle_agent("builder-01", "research", "researcher").await.unwrap());
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.cluster.as_str(), a.role.as_str()), ("research", "researcher"));
        assert!(a.data.get("workspaces").is_none(), "stale checkout paths are cleared");

        // A paused agent and one that still names a task never move.
        s.set_agent_hold("builder-01", AgentState::Paused, "owner").await.unwrap();
        assert!(!s.reassign_idle_agent("builder-01", "build", "builder").await.unwrap());
        s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
        s.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        assert!(!s.reassign_idle_agent("builder-01", "build", "builder").await.unwrap());
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().cluster, "research");
    }

    #[tokio::test]
    async fn a_hold_outlasts_the_activity_of_a_session_winding_down() {
        let (_d, s, _) = with_agent().await;
        s.set_agent_hold("builder-01", AgentState::Paused, "Paused by the owner.").await.unwrap();
        s.set_agent_activity("builder-01", AgentState::Tool, "shell: pytest").await.unwrap();
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "Paused by the owner."));
        s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
        s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().state, AgentState::Thinking);
    }

    #[tokio::test]
    async fn a_new_run_takes_the_agent_back_idle_with_its_sessions() {
        let (_d, s, run) = with_agent().await;
        s.start_agent_session("builder-01", "task", Some("T-001"), "\"packet\"").await.unwrap();
        s.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
        let builder =
            |run_id| NewAgent { id: "builder-01".into(), run_id, cluster: "build".into(), role: "builder".into() };
        let other = s.current_run("other").await.unwrap().id;
        assert!(s.upsert_agent(builder(other)).await.is_err(), "it is another project's");
        assert!(!s.ensure_configured_agent(builder(other)).await.unwrap());
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.run_id), (AgentState::Thinking, run), "and its work goes on");

        let next = s.new_run("p").await.unwrap().id;
        assert_ne!(next, run);
        s.upsert_agent(builder(next)).await.unwrap();
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.run_id, a.session), (AgentState::Idle, next, 1));
        assert_eq!(
            s.start_agent_session("builder-01", "task", None, "\"p\"").await.unwrap(),
            2,
            "session numbers never repeat"
        );
    }

    /// Before names said whose they are, every project's overseer was the same row.
    #[tokio::test]
    async fn a_center_agent_left_by_another_project_is_taken_over() {
        let (_d, s) = store().await;
        let overseer =
            |run_id| NewAgent { id: "overseer".into(), run_id, cluster: "center".into(), role: "overseer".into() };
        let one = s.current_run("one").await.unwrap().id;
        let two = s.current_run("two").await.unwrap().id;
        s.upsert_agent(overseer(one)).await.unwrap();
        s.upsert_agent(overseer(two)).await.unwrap();
        assert_eq!(s.agent("overseer").await.unwrap().unwrap().run_id, two);
    }

    #[tokio::test]
    async fn a_session_resumes_from_its_packet_and_checkpoint() {
        let (_d, s, _) = with_agent().await;
        let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
        for seq in 1..=5u64 {
            s.put_message("builder-01", n, seq, &format!("m{seq}"), Some("qwen")).await.unwrap();
        }
        s.put_message("builder-01", n, 5, "m5 again", None).await.unwrap();
        let rows = s.agent_session("builder-01", n).await.unwrap().unwrap();
        assert_eq!(rows.messages.len(), 6);
        assert_eq!(rows.messages[5].1, "m5 again", "a repeat replaces");
        s.put_checkpoint("builder-01", n, 4, "summary").await.unwrap();
        let rows = s.agent_session("builder-01", n).await.unwrap().unwrap();
        let seqs: Vec<u64> = rows.messages.iter().map(|(s, _)| *s).collect();
        assert_eq!(seqs, [0, 4, 5], "the packet and the turns from the checkpoint on");
        assert_eq!(rows.checkpoint, Some((4, "summary".into())));
        assert_eq!((rows.compactions, rows.task_id.as_deref()), (1, Some("T-001")));
        s.end_agent_session("builder-01", n, "finished").await.unwrap();
        assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "finished");
        assert!(s.agent_session("builder-01", 99).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_session_is_read_along_after_a_seq_newest_last() {
        let (_d, s, _) = with_agent().await;
        let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
        let ask = r#"{"role":"assistant","tool_calls":[{"id":"c1","name":"read","arguments":"{}"}]}"#;
        s.put_message("builder-01", n, 1, ask, Some("qwen")).await.unwrap();
        for seq in 2..=6u64 {
            s.put_message("builder-01", n, seq, &format!("m{seq}"), None).await.unwrap();
        }
        let seqs = |t: &SessionTail| t.messages.iter().map(|(seq, _, _)| *seq).collect::<Vec<_>>();
        let all = s.session_tail("builder-01", n, None, 100).await.unwrap().unwrap();
        assert_eq!((seqs(&all), all.skipped, all.asked.as_deref()), (vec![0, 1, 2, 3, 4, 5, 6], 0, None));
        assert_eq!((all.kind.as_str(), all.task_id.as_deref(), all.ended.as_str()), ("task", Some("T-001"), ""));
        assert!(all.started_at > 0 && all.messages[0].1 > 0);

        let newest = s.session_tail("builder-01", n, None, 3).await.unwrap().unwrap();
        assert_eq!((seqs(&newest), newest.skipped), (vec![4, 5, 6], 4), "the newest, oldest first");
        let none = s.session_tail("builder-01", n, None, 0).await.unwrap().unwrap();
        assert_eq!((none.messages.len(), none.skipped), (0, 7), "a zero limit still counts what it left out");
        let after = s.session_tail("builder-01", n, Some(2), 100).await.unwrap().unwrap();
        assert_eq!((seqs(&after), after.asked.as_deref()), (vec![3, 4, 5, 6], Some(ask)));
        assert!(s.session_tail("builder-01", n, Some(6), 100).await.unwrap().unwrap().messages.is_empty());

        s.put_checkpoint("builder-01", n, 5, "summary").await.unwrap();
        let compacted = s.session_tail("builder-01", n, None, 100).await.unwrap().unwrap();
        assert_eq!((seqs(&compacted), compacted.checkpoint), (vec![0, 5, 6], Some((5, "summary".into()))));
        assert_eq!(s.session_tail("builder-01", n, Some(5), 100).await.unwrap().unwrap().asked, None);
        assert!(s.session_tail("builder-01", 99, None, 100).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_workers_agents_come_with_when_their_session_started() {
        let (_d, s, run) = with_agent().await;
        s.upsert_agent(NewAgent {
            id: "builder-02".into(),
            run_id: run,
            cluster: "build".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
        s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
        s.set_agent_work("builder-02", None, Some("w-02")).await.unwrap();
        s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
        let on = s.agents_on_worker(run, "w-02").await.unwrap();
        let got: Vec<(&str, bool)> = on.iter().map(|(a, at)| (a.id.as_str(), at.is_some())).collect();
        assert_eq!(got, [("builder-01", true), ("builder-02", false)]);
        assert_eq!(on[0].0.task_id.as_deref(), Some("T-001"));
        assert!(s.agents_on_worker(run, "w-09").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_ended_session_carries_on_as_the_next_one_with_a_message() {
        let (_d, s, _) = with_agent().await;
        let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
        for seq in 1..=5u64 {
            s.put_message("builder-01", n, seq, &format!("m{seq}"), Some("qwen")).await.unwrap();
        }
        s.put_checkpoint("builder-01", n, 4, "summary").await.unwrap();
        s.end_agent_session("builder-01", n, "finished").await.unwrap();
        let other = s.start_agent_session("builder-01", "task", Some("T-002"), "other").await.unwrap();
        s.end_agent_session("builder-01", other, "finished").await.unwrap();
        assert_eq!(s.last_task_session("builder-01", "task", "T-001").await.unwrap(), Some((n, "finished".into())));

        let next = s.continue_agent_session("builder-01", n, "why").await.unwrap();
        assert_eq!(next, 3, "a new number: the latest session is the one the agent works in");
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().session, next);
        let rows = s.agent_session("builder-01", next).await.unwrap().unwrap();
        let got: Vec<(u64, &str)> = rows.messages.iter().map(|(seq, m)| (*seq, m.as_str())).collect();
        assert_eq!(got, [(0, "packet"), (4, "m4"), (5, "m5"), (6, "why")]);
        assert_eq!((rows.checkpoint, rows.compactions), (Some((4, "summary".into())), 1));
        assert_eq!((rows.task_id.as_deref(), rows.ended.as_str()), (Some("T-001"), ""));
        assert_eq!(s.last_task_session("builder-01", "task", "T-001").await.unwrap(), Some((next, String::new())));
        assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "finished", "the old one stays");
        assert!(s.continue_agent_session("builder-01", 99, "x").await.is_err());
        assert_eq!(s.last_task_session("builder-01", "task", "T-009").await.unwrap(), None);
    }

    /// Seen live: nine of sixteen builders were lost for good within two days, one for each task that
    /// took more turns than a session has. Others finished every one of those tasks.
    #[tokio::test]
    async fn an_agent_out_of_turns_is_free_and_its_task_is_held_when_it_happens_again() {
        let (_d, s, run) = with_agent().await;
        let task = crate::NewTask { key: "a".into(), cluster: "build".into(), ..crate::NewTask::default() };
        s.add_tasks(run, vec![task]).await.unwrap().unwrap();
        for (expected, state) in
            [(OutOfTurns::Queued, crate::TaskState::Ready), (OutOfTurns::Held, crate::TaskState::Paused)]
        {
            assert!(s.claim_task("T-001", "builder-01", crate::TaskData::default()).await.unwrap());
            s.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
            let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
            s.set_agent_activity("builder-01", AgentState::Tool, "shell").await.unwrap();
            assert_eq!(s.out_of_turns("builder-01", "T-001", n, "200 turns", 2).await.unwrap(), expected);
            let t = s.task("T-001").await.unwrap().unwrap();
            assert_eq!((t.state, t.owner), (state, None));
            let a = s.agent("builder-01").await.unwrap().unwrap();
            assert_eq!((a.state, a.task_id, a.doing.as_str()), (AgentState::Idle, None, ""));
            assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "out_of_turns");
            let failure = t.data.last_failure.map(|f| (f.class, f.reason));
            assert_eq!(
                failure,
                (state == crate::TaskState::Paused).then(|| (FailureClass::TaskCode, "200 turns".into()))
            );
        }

        // Whoever paused the agent meanwhile is still obeyed.
        s.set_agent_hold("builder-01", AgentState::Paused, "Paused by the owner.").await.unwrap();
        assert_eq!(s.out_of_turns("builder-01", "T-001", 2, "x", 2).await.unwrap(), OutOfTurns::MovedOn);
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
    }

    #[tokio::test]
    async fn a_park_never_takes_a_task_that_moved_on() {
        let (_d, s, run) = with_agent().await;
        let task = crate::NewTask { key: "a".into(), cluster: "build".into(), ..crate::NewTask::default() };
        s.add_tasks(run, vec![task]).await.unwrap().unwrap();
        assert!(s.claim_task("T-001", "builder-01", crate::TaskData::default()).await.unwrap());
        s.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();

        // The task moved to another agent meanwhile: the park ends the session and pauses the
        // agent, but the task stays with its new owner.
        s.set_task_state("T-001", crate::TaskState::Ready, Some(None)).await.unwrap();
        assert!(s.claim_task("T-001", "builder-02", crate::TaskData::default()).await.unwrap());
        assert!(!s.park_agent("builder-01", "T-001", Some((n, "out_of_turns")), "used 50 turns").await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.owner.as_deref()), (crate::TaskState::Running, Some("builder-02")));
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.task_id, a.paused_reason.as_str()), (AgentState::Paused, None, "used 50 turns"));
        assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "out_of_turns");

        // One that used its turns is free again, and its session's task stays where it is.
        s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
        let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
        assert_eq!(s.out_of_turns("builder-01", "T-001", n, "x", 1).await.unwrap(), OutOfTurns::MovedOn);
        assert_eq!(s.task("T-001").await.unwrap().unwrap().owner.as_deref(), Some("builder-02"));

        // Its own task goes back to the queue.
        s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
        assert!(s.release_task("T-001", "builder-02").await.unwrap());
        assert!(!s.release_task("T-001", "builder-02").await.unwrap(), "only a running task");
        assert!(s.claim_task("T-001", "builder-01", crate::TaskData::default()).await.unwrap());
        s.set_agent_work("builder-01", Some("T-001"), None).await.unwrap();
        assert!(s.park_agent("builder-01", "T-001", None, "the checkout failed").await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.owner), (crate::TaskState::Ready, None));
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().task_id, None);
    }

    #[tokio::test]
    async fn ensure_configured_agent_promotes_an_extra_and_clears_only_a_pool_retired_hold() {
        let (_d, s, run) = with_agent().await;
        let retired = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
        assert_eq!(retired, "builder-02");
        assert!(s.retire_extra_agent(&retired).await.unwrap());
        let ensure =
            |id: &str| NewAgent { id: id.into(), run_id: run, cluster: "build".into(), role: "builder".into() };
        s.ensure_configured_agent(ensure(&retired)).await.unwrap();
        let row = s.agent(&retired).await.unwrap().unwrap();
        assert_eq!(
            (row.origin, row.state, row.paused_reason.as_str()),
            (AgentOrigin::Configured, AgentState::Idle, ""),
            "a pool-retired extra promoted into the floor becomes active idle"
        );
        assert!(!row.is_retired());

        let held = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
        s.set_agent_hold(&held, AgentState::Stopped, "Stopped by the owner.").await.unwrap();
        s.ensure_configured_agent(ensure(&held)).await.unwrap();
        let row = s.agent(&held).await.unwrap().unwrap();
        assert_eq!(
            (row.origin, row.state, row.paused_reason.as_str()),
            (AgentOrigin::Configured, AgentState::Stopped, "Stopped by the owner."),
            "another hold stays as it is"
        );

        // Moving the row into another run clears a stale hold reason with its task.
        s.set_agent_hold(&held, AgentState::Paused, "Paused for a reason of the last run.").await.unwrap();
        let next = s.new_run("p").await.unwrap();
        s.ensure_configured_agent(NewAgent {
            id: held.clone(),
            run_id: next.id,
            cluster: "build".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
        let row = s.agent(&held).await.unwrap().unwrap();
        assert_eq!(
            (row.run_id, row.state, row.task_id, row.paused_reason.as_str()),
            (next.id, AgentState::Idle, None, ""),
            "a cross-run move clears the stale paused reason"
        );
    }

    #[tokio::test]
    async fn create_extra_agent_counts_active_and_retired_rows_and_skips_ids_of_other_runs() {
        let (_d, s, run) = with_agent().await;
        assert_eq!(
            s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap().as_deref(),
            Some("builder-02")
        );
        assert_eq!(
            s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap().as_deref(),
            Some("builder-03")
        );
        assert_eq!(s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap(), None);
        assert!(s.retire_extra_agent("builder-02").await.unwrap());
        assert_eq!(
            s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap(),
            None,
            "retired extra rows still count against max_extra"
        );

        let other = s.current_run("other").await.unwrap().id;
        assert_ne!(other, run);
        assert_eq!(
            s.create_owner_agent(other, "build", "builder", "builder").await.unwrap(),
            "builder-04",
            "an owner agent skips the ids another run holds"
        );
        assert_eq!(
            s.create_extra_agent(other, "build", "builder", "builder", 5).await.unwrap().as_deref(),
            Some("builder-05")
        );
        assert_eq!(s.agent("builder-02").await.unwrap().unwrap().origin, AgentOrigin::Extra);
        assert_eq!(s.agent("builder-03").await.unwrap().unwrap().origin, AgentOrigin::Extra);
        assert_eq!(s.agent("builder-04").await.unwrap().unwrap().origin, AgentOrigin::Owner);
        assert_eq!(s.agent("builder-05").await.unwrap().unwrap().origin, AgentOrigin::Extra);
        let rows: Vec<String> = s.agents(run).await.unwrap().into_iter().map(|a| a.id).collect();
        assert_eq!(rows, ["builder-01", "builder-02", "builder-03"], "the old run's rows stay untouched");
    }

    #[tokio::test]
    async fn retire_extra_agent_refuses_base_owner_held_busy_and_open_session_rows_and_keeps_history() {
        let (_d, s, run) = with_agent().await;
        assert!(!s.retire_extra_agent("builder-01").await.unwrap(), "configured rows never retire");
        let owner = s.create_owner_agent(run, "build", "builder", "builder").await.unwrap();
        assert_eq!(owner, "builder-02");
        assert!(!s.retire_extra_agent(&owner).await.unwrap(), "owner rows never retire");
        let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
        assert_eq!(extra, "builder-03");

        s.set_agent_hold(&extra, AgentState::Paused, "owner").await.unwrap();
        assert!(!s.retire_extra_agent(&extra).await.unwrap(), "a paused row never retires");
        s.set_agent_hold(&extra, AgentState::Idle, "").await.unwrap();
        s.set_agent_work(&extra, Some("T-001"), Some("w-1")).await.unwrap();
        assert!(!s.retire_extra_agent(&extra).await.unwrap(), "a row naming a task never retires");
        s.set_agent_work(&extra, None, None).await.unwrap();

        // An idle extra that owns a sent-back task is pinned: retirement would leave that task's
        // owner stopped. Once the task moves on, retirement is allowed again.
        let task = crate::NewTask {
            key: "t".into(),
            cluster: "build".into(),
            title: "Sent back".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: crate::TaskData { done_test: "t".into(), files: vec!["src/**".into()], ..crate::TaskData::default() },
        };
        s.add_tasks(run, vec![task]).await.unwrap().unwrap();
        s.set_task_state("T-001", crate::TaskState::SentBack, Some(Some(extra.as_str()))).await.unwrap();
        assert!(!s.retire_extra_agent(&extra).await.unwrap(), "the owner of a sent-back task never retires");
        s.set_task_state("T-001", crate::TaskState::Gate, None).await.unwrap();
        assert!(!s.retire_extra_agent(&extra).await.unwrap(), "nor the owner of a task the gate may still send back");
        s.set_task_state("T-001", crate::TaskState::Merged, None).await.unwrap();
        assert!(s.retire_extra_agent(&extra).await.unwrap(), "a merged task no longer pins its former owner");
        // Put the row back where a later session would find it: retire again is refused, and the
        // open-session guard below is tested on a fresh extra.
        let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();

        let session = s.start_agent_session(&extra, "task", Some("T-001"), "packet").await.unwrap();
        assert!(!s.retire_extra_agent(&extra).await.unwrap(), "an open latest session blocks retirement");
        s.put_message(&extra, session, 1, "m1", Some("qwen")).await.unwrap();
        s.put_checkpoint(&extra, session, 1, "summary").await.unwrap();
        s.end_agent_session(&extra, session, "finished").await.unwrap();

        assert!(s.retire_extra_agent(&extra).await.unwrap());
        let row = s.agent(&extra).await.unwrap().unwrap();
        assert_eq!(
            (row.state, row.paused_reason.as_str(), row.worker_id.as_deref(), row.origin),
            (AgentState::Stopped, POOL_RETIRED_REASON, None, AgentOrigin::Extra)
        );
        assert!(row.is_retired());
        assert_eq!(row.session, 1);
        let kept = s.agent_session(&extra, session).await.unwrap().unwrap();
        assert_eq!(
            (kept.messages.len(), kept.checkpoint, kept.ended.as_str()),
            (2, Some((1, "summary".into())), "finished"),
            "sessions, messages and checkpoints stay on the retired row"
        );
        assert!(!s.retire_extra_agent(&extra).await.unwrap(), "a retired row refuses a second retirement");
    }

    #[tokio::test]
    async fn reactivate_extra_agent_clears_the_retired_hold_and_workspaces_and_can_change_cluster() {
        let (_d, s, run) = with_agent().await;
        let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
        s.set_agent_data(&extra, "workspaces", &serde_json::json!({"T-001": "/w/agents/builder-02/T-001"}))
            .await
            .unwrap();
        s.add_agent_turn(&extra).await.unwrap();
        s.add_agent_turn(&extra).await.unwrap();
        let session = s.start_agent_session(&extra, "task", None, "packet").await.unwrap();
        s.end_agent_session(&extra, session, "finished").await.unwrap();
        assert!(s.retire_extra_agent(&extra).await.unwrap());

        assert!(s.reactivate_extra_agent(&extra, "research", "researcher").await.unwrap());
        let row = s.agent(&extra).await.unwrap().unwrap();
        assert_eq!(
            (row.cluster.as_str(), row.role.as_str(), row.state, row.paused_reason.as_str()),
            ("research", "researcher", AgentState::Idle, "")
        );
        assert_eq!((row.worker_id.as_deref(), row.task_id.as_deref(), row.session, row.turns), (None, None, 1, 2));
        assert!(row.data.get("workspaces").is_none(), "stale checkout paths are cleared");
        assert!(!row.is_retired());

        assert!(
            !s.reactivate_extra_agent(&extra, "build", "builder").await.unwrap(),
            "an active extra is not re-activated"
        );
        assert!(
            !s.reactivate_extra_agent("builder-01", "build", "builder").await.unwrap(),
            "configured rows are not re-activated"
        );
        let owner = s.create_owner_agent(run, "build", "builder", "builder").await.unwrap();
        assert!(
            !s.reactivate_extra_agent(&owner, "build", "builder").await.unwrap(),
            "owner rows are not re-activated"
        );
    }

    #[tokio::test]
    async fn active_worker_counts_span_runs_and_skip_retired_and_control_rows() {
        let (_d, s, run) = with_agent().await;
        s.upsert_agent(NewAgent {
            id: "overseer".into(),
            run_id: run,
            cluster: "center".into(),
            role: "overseer".into(),
        })
        .await
        .unwrap();
        let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
        let owner = s.create_owner_agent(run, "build", "builder", "builder").await.unwrap();
        s.set_agent_work(&extra, None, Some("w-1")).await.unwrap();
        s.set_agent_work(&owner, None, Some("w-1")).await.unwrap();
        assert_eq!(s.active_worker_agents(&[run]).await.unwrap(), 3, "builder-01, the extra and the owner");
        let on = async |runs: Option<&[i64]>, worker: &str| {
            s.agents_on_workers(runs).await.unwrap().get(worker).copied().unwrap_or_default().agents
        };
        assert_eq!(on(None, "w-1").await, 2);
        assert!(s.retire_extra_agent(&extra).await.unwrap());
        assert_eq!(s.active_worker_agents(&[run]).await.unwrap(), 2, "a retired extra is not a stream user");
        let other = s.current_run("other").await.unwrap().id;
        let second = s.create_extra_agent(other, "build", "builder", "builder", 5).await.unwrap().unwrap();
        s.set_agent_work(&second, None, Some("w-2")).await.unwrap();
        assert_eq!(s.active_worker_agents(&[run, other]).await.unwrap(), 3, "another run's worker agent counts too");
        assert_eq!(s.active_worker_agents(&[run]).await.unwrap(), 2, "unless that run is not at work");
        assert_eq!((on(None, "w-2").await, on(Some(&[run, other]), "w-2").await), (1, 1));
        assert_eq!(on(Some(&[run]), "w-2").await, 0);
        let task = crate::NewTask { key: "a".into(), cluster: "build".into(), ..crate::NewTask::default() };
        let id = s.add_tasks(other, vec![task]).await.unwrap().unwrap().remove(0);
        s.set_agent_work(&second, Some(&id), Some("w-2")).await.unwrap();
        let on_w2 = async || s.agents_on_workers(None).await.unwrap()["w-2"];
        let builder = AgentsOn { agents: 1, on_a_task: 1, light: 0, light_at_work: 0 };
        assert_eq!(on_w2().await, builder);

        // One that only reads and writes counts apart, and only when it has something to do.
        assert_eq!(s.agents_at_work(&[run, other]).await.unwrap(), 1, "the others have no task");
        let reader = s.create_owner_agent(other, "study", "researcher", "researcher").await.unwrap();
        s.set_agent_work(&reader, None, Some("w-2")).await.unwrap();
        assert_eq!(on_w2().await, AgentsOn { agents: 2, light: 1, ..builder });
        let added = s.create_extra_agent(other, "study", "researcher", "researcher", 5).await.unwrap().unwrap();
        s.set_agent_work(&added, None, Some("w-2")).await.unwrap();
        assert_eq!(on_w2().await, AgentsOn { agents: 3, light: 2, light_at_work: 1, ..builder });
        assert_eq!(s.agents_at_work(&[run, other]).await.unwrap(), 2, "one that was just added is about to have one");
        assert_eq!(s.agents_at_work(&[run]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn bad_turns_are_counted_by_kind_and_resolution() {
        let (_d, s, _) = with_agent().await;
        s.add_bad_turns("builder-01", vec![("lazy".into(), String::new()), ("lazy".into(), String::new())], "retry")
            .await
            .unwrap();
        s.add_bad_turns("builder-01", vec![("dropped".into(), "reset".into())], "parked").await.unwrap();
        let counts = s.bad_turn_counts("builder-01", 0).await.unwrap();
        assert_eq!(counts[0], BadTurnCount { kind: "lazy".into(), resolution: "retry".into(), n: 2 });
        assert_eq!(s.bad_turns_since(0).await.unwrap(), (3, 1));
        assert!(s.bad_turn_counts("builder-01", now_ms() + 1000).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_runs_bad_turns_add_up_its_agents_only() {
        let (_d, s, run) = with_agent().await;
        let other = NewAgent { id: "builder-02".into(), run_id: run, cluster: "build".into(), role: "builder".into() };
        s.upsert_agent(other).await.unwrap();
        s.add_bad_turns("builder-01", vec![("lazy".into(), String::new())], "retry").await.unwrap();
        s.add_bad_turns("builder-02", vec![("lazy".into(), String::new())], "parked").await.unwrap();
        s.add_bad_turns("builder-02", vec![("lazy".into(), String::new())], "retry").await.unwrap();
        s.add_bad_turns("ghost", vec![("lazy".into(), String::new())], "retry").await.unwrap();
        let counts = s.run_bad_turn_counts(run, 0).await.unwrap();
        assert_eq!(
            counts,
            [
                BadTurnCount { kind: "lazy".into(), resolution: "retry".into(), n: 2 },
                BadTurnCount { kind: "lazy".into(), resolution: "parked".into(), n: 1 },
            ],
            "an agent of no run of this project is left out"
        );
        assert!(s.run_bad_turn_counts(run + 1, 0).await.unwrap().is_empty());
        assert!(s.run_bad_turn_counts(run, now_ms() + 1000).await.unwrap().is_empty());
    }
}
