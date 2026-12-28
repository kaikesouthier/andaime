//! Execs: tool calls sent to workers. The id is the idempotency key: a worker runs it at most
//! once, and the controller stores at most one result for it.

use crate::query::{query_all, query_one, query_value};
use crate::{ExecState, Sql, Store, StoreError, json_column, now_ms};
use andaime_core::{Picture, ToolOutput};
use andaime_proto::Sandbox;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecRow {
    pub id: String,
    pub worker_id: String,
    pub tool: String,
    pub input: Value,
    pub cwd: Option<String>,
    pub timeout_secs: u32,
    pub state: ExecState,
    pub requested_by: String,
    pub created_at: i64,
    pub sent_at: Option<i64>,
    pub done_at: Option<i64>,
    pub duration_ms: Option<u64>,
    pub output: Option<ToolOutput>,
    /// The agent's sandbox it runs in, sent with it every time it goes out. `None`: it runs
    /// as the worker (the owner's and the merge gate's calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
}

impl ExecRow {
    /// Queued or sent: no result yet.
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self.state, ExecState::Queued | ExecState::Sent)
    }

    /// Whether it is a call of that worker, tool and folder.
    #[must_use]
    pub fn is_of(&self, (worker, tool, cwd): (&str, &str, Option<&str>)) -> bool {
        self.worker_id == worker && self.tool == tool && self.cwd.as_deref() == cwd
    }
}

/// How [`Store::abandon_exec`] gave up an exec.
#[derive(Clone, Debug, PartialEq)]
pub enum Abandoned {
    /// It was never sent, and now never will be: it did not run.
    NotSent,
    /// It was sent to this worker, which may have run it, or may still.
    Sent { worker_id: String },
    /// Its result had come in first: here it is.
    Done(Box<ExecRow>),
}

/// An exec to create.
#[derive(Clone, Debug)]
pub struct NewExec {
    /// The caller's id for it, which makes creating it idempotent: an agent names each tool
    /// call `agent.session.seq.n`, so a call re-run after a restart finds its exec (and its
    /// result) instead of running twice. `None` gets a fresh `x_<ulid>`.
    pub id: Option<String>,
    pub worker_id: String,
    pub tool: String,
    pub input: Value,
    pub cwd: Option<String>,
    pub timeout_secs: u32,
    /// Who asked: `owner`, or later an agent's id.
    pub requested_by: String,
}

/// A finished call of an agent's session, without what it printed.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionCall {
    pub tool: String,
    pub input: Value,
    /// It did what it was asked.
    pub ok: bool,
    /// The output's metadata; null when it has none.
    pub metadata: Value,
}

/// A look that showed pages of a project.
#[derive(Clone, Debug, PartialEq)]
pub struct ShownLook {
    /// What it was called with.
    pub input: Value,
    /// The checkout it was made in.
    pub cwd: Option<String>,
    /// The pages that the project had; `None` if the look did not say.
    pub opened: Option<Vec<String>>,
}

/// A look at the project's pages: who took it, in which checkout, and what it showed.
#[derive(Clone, Debug, PartialEq)]
pub struct LookRow {
    pub agent: String,
    pub cwd: Option<String>,
    pub at: i64,
    pub pictures: Vec<Picture>,
}

const EXEC_COLS: &str = "id, worker_id, tool, input, cwd, timeout_secs, state, requested_by, created_at, sent_at, \
                         done_at, duration_ms, output, sandbox";

/// A nullable JSON column, decoded.
fn optional_json<T: serde::de::DeserializeOwned>(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = r.get(i)?;
    text.map(|text| {
        serde_json::from_str(&text)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e)))
    })
    .transpose()
}

fn exec_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ExecRow> {
    let output = optional_json(r, 12)?;
    Ok(ExecRow {
        id: r.get(0)?,
        worker_id: r.get(1)?,
        tool: r.get(2)?,
        input: json_column(r, 3)?,
        cwd: r.get(4)?,
        timeout_secs: r.get(5)?,
        state: r.get(6)?,
        requested_by: r.get(7)?,
        created_at: r.get(8)?,
        sent_at: r.get(9)?,
        done_at: r.get(10)?,
        duration_ms: r.get::<_, Option<i64>>(11)?.map(|d| u64::try_from(d).unwrap_or(0)),
        output,
        // A sandbox that cannot be read fails the read: the exec must never go out without it.
        sandbox: optional_json(r, 13)?,
    })
}

/// An exec id: 1 to 128 characters of `A-Z a-z 0-9 . _ -`. It names files and log lines on the
/// worker, so nothing else is allowed.
#[must_use]
pub fn valid_exec_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

// The `+` keeps the index of the states out: with it SQLite reads every finished call of the file, which
// took seconds each time, instead of the few whose ids are in the range.
const SESSION_CALLS: &str = "SELECT tool, input, state = 'done', json_extract(output, '$.metadata') FROM execs
     WHERE id >= ?1 AND id < ?2 AND +state IN ('done', 'failed') AND tool IN (SELECT value FROM json_each(?3))
     ORDER BY created_at, rowid";
const FILES_READ: &str = "SELECT DISTINCT json_extract(input, '$.path') AS file FROM execs
     WHERE id > ?1 AND id < ?2 AND tool = 'read' AND +state = 'done' AND file IS NOT NULL ORDER BY file";

const LAST_LOOK_OF: &str = "SELECT input FROM execs INDEXED BY execs_looks
     WHERE created_at >= ?1 AND tool = 'look' AND state = 'done'
       AND cwd LIKE ?2 AND json_extract(output, '$.metadata.looked') = 1
     ORDER BY created_at DESC, rowid DESC LIMIT 1";
const LOOKS_THAT_SHOWED: &str =
    "SELECT input, cwd, json_extract(output, '$.metadata.opened') FROM execs INDEXED BY execs_looks_by
     WHERE created_at >= ?1 AND tool = 'look' AND state = 'done'
       AND json_extract(output, '$.metadata.looked') = 1
       AND requested_by IN (SELECT id FROM agents WHERE run_id = ?2)
     ORDER BY created_at DESC, rowid DESC LIMIT ?3";

/// Which looks are the latest comes from the index alone; only their rows are read, which are long.
const NEWEST_LOOKS: &str = "SELECT requested_by, cwd, created_at, json_extract(output, '$.images') FROM execs
     WHERE rowid IN (SELECT rowid FROM execs INDEXED BY execs_looks_by
                     WHERE tool = 'look' AND state = 'done'
                       AND requested_by IN (SELECT id FROM agents WHERE run_id = ?1)
                     ORDER BY created_at DESC LIMIT ?2)
       AND json_array_length(output, '$.images') > 0
     ORDER BY created_at DESC, rowid DESC LIMIT ?3";

/// One caller's looks in the checkouts of one folder, likewise.
const LOOKS_IN: &str = "SELECT requested_by, cwd, created_at, json_extract(output, '$.images') FROM execs
     WHERE rowid IN (SELECT rowid FROM execs INDEXED BY execs_looks_by
                     WHERE tool = 'look' AND state = 'done' AND requested_by = ?1 AND created_at >= ?3
                       AND substr(cwd, 1, length(?2)) = ?2
                     ORDER BY created_at DESC LIMIT ?4)
       AND json_array_length(output, '$.images') > 0
     ORDER BY created_at DESC, rowid DESC LIMIT ?5";

fn look_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LookRow> {
    let pictures = json_column::<Vec<Picture>>(r, 3)?;
    Ok(LookRow { agent: r.get(0)?, cwd: r.get(1)?, at: r.get(2)?, pictures })
}

/// Why an exec is refused whose id another call had: on another worker, or with another payload.
pub const OTHER_CALL: &str = "an exec id cannot name another worker or payload";

impl Store {
    /// Stores a new exec, queued, or returns the one that already has the caller's id
    /// (`created` is then false). An exec without an id gets a fresh `x_<ulid>`. It runs as the
    /// worker: see [`Store::create_exec_in`] for an agent's calls.
    ///
    /// # Errors
    /// The id is not a valid exec id, the worker does not exist, or the write failed.
    pub async fn create_exec(&self, new: NewExec) -> Result<(ExecRow, bool), StoreError> {
        self.create_exec_in(new, None).await
    }

    /// As [`Store::create_exec`], for a call that runs in `sandbox` (or as the worker, with
    /// `None`). Asked again for an exec that is still open, the sandbox becomes this one: the
    /// worker runs each id once, so it matters only if the exec has not run yet, and then the
    /// latest settings apply.
    ///
    /// # Errors
    /// As [`Store::create_exec`], or the sandbox cannot be encoded.
    pub async fn create_exec_in(&self, new: NewExec, sandbox: Option<Sandbox>) -> Result<(ExecRow, bool), StoreError> {
        self.new_exec(new, sandbox, ExecState::Queued).await
    }

    /// As [`Store::create_exec_in`], for a call that goes out right after: a new one is stored as
    /// sent, in one write instead of two. One that was there stays as it is.
    ///
    /// # Errors
    /// As [`Store::create_exec_in`].
    pub async fn create_sent_exec(
        &self,
        new: NewExec,
        sandbox: Option<Sandbox>,
    ) -> Result<(ExecRow, bool), StoreError> {
        self.new_exec(new, sandbox, ExecState::Sent).await
    }

    async fn new_exec(
        &self,
        new: NewExec,
        sandbox: Option<Sandbox>,
        state: ExecState,
    ) -> Result<(ExecRow, bool), StoreError> {
        let id = match new.id {
            Some(id) if valid_exec_id(&id) => id,
            Some(_) => return Err(StoreError::Encode("an exec id (1 to 128 of A-Z a-z 0-9 . _ -)")),
            None => format!("x_{}", ulid::Ulid::new().to_string().to_ascii_lowercase()),
        };
        let now = now_ms();
        let row = ExecRow {
            id,
            worker_id: new.worker_id,
            tool: new.tool,
            input: new.input,
            cwd: new.cwd,
            timeout_secs: new.timeout_secs,
            state,
            requested_by: new.requested_by,
            created_at: now,
            sent_at: (state == ExecState::Sent).then_some(now),
            done_at: None,
            duration_ms: None,
            output: None,
            sandbox,
        };
        let input = serde_json::to_string(&row.input).map_err(|_| StoreError::Encode("the exec's input"))?;
        let sandbox = row
            .sandbox
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| StoreError::Encode("the exec's sandbox"))?;
        let run = self.run;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "INSERT INTO execs (id, worker_id, tool, input, cwd, timeout_secs, state, requested_by, created_at,
                                            sandbox, run_id, sent_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) ON CONFLICT (id) DO NOTHING",
                        params![
                            row.id,
                            row.worker_id,
                            row.tool,
                            input,
                            row.cwd,
                            row.timeout_secs,
                            row.state,
                            row.requested_by,
                            row.created_at,
                            sandbox,
                            run,
                            row.sent_at
                        ],
                    )
                    .ctx("insert an exec")?;
                if n == 1 {
                    return Ok((row, true));
                }
                let mut found = query_value(
                    c,
                    &format!("SELECT {EXEC_COLS} FROM execs WHERE id = ?1"),
                    [&row.id],
                    exec_from_row,
                    "read an existing exec",
                )?;
                // The id names one call: another worker or another payload must never be
                // answered with the first call's row (or, once finished, its result).
                if found.worker_id != row.worker_id
                    || found.tool != row.tool
                    || found.input != row.input
                    || found.cwd != row.cwd
                {
                    return Err(StoreError::Refused(OTHER_CALL));
                }
                if found.is_open() {
                    c.execute(
                        "UPDATE execs SET sandbox = ?2 WHERE id = ?1 AND state IN ('queued', 'sent')",
                        params![row.id, sandbox],
                    )
                    .ctx("update an open exec's sandbox")?;
                    found.sandbox = row.sandbox;
                }
                Ok((found, false))
            })
            .await
    }

    /// Records that an exec goes out (again). A finished exec is left alone. Returns whether it
    /// is still open, so may go out: one given up ([`Store::abandon_exec`]) must not.
    ///
    /// # Errors
    /// The write failed.
    pub async fn mark_exec_sent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE execs SET state = ?2, sent_at = ?3 WHERE id = ?1 AND state IN ('queued', 'sent')",
                    params![id, ExecState::Sent, now_ms()],
                )
                .ctx("mark an exec sent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Records that the worker `worker_id` starts an exec it was sent only in `delay_ms` from now,
    /// so its time counts from then ([`Store::expire_execs`]). Returns whether that worker has it.
    ///
    /// # Errors
    /// The write failed.
    pub async fn delay_exec(&self, id: &str, worker_id: &str, delay_ms: i64) -> Result<bool, StoreError> {
        let (id, worker_id) = (id.to_owned(), worker_id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE execs SET sent_at = ?4 WHERE id = ?1 AND worker_id = ?2 AND state = ?3",
                    params![id, worker_id, ExecState::Sent, now_ms().saturating_add(delay_ms)],
                )
                .ctx("record when an exec starts")
                .map(|n| n == 1)
            })
            .await
    }

    /// Gives up an open exec whose caller waited long enough: it is failed, with a result that
    /// says whether it can have run. A queued one was never sent and now never will be
    /// ([`Store::mark_exec_sent`] refuses it); a sent one may have run on its worker. Returns
    /// how it was given up, or `None` if there is no such exec.
    ///
    /// # Errors
    /// The write failed, or the row is corrupt.
    pub async fn abandon_exec(&self, id: &str) -> Result<Option<Abandoned>, StoreError> {
        let id = id.to_owned();
        let output =
            |text: &str| serde_json::to_string(&ToolOutput::error(text)).map_err(|_| StoreError::Encode("an output"));
        let not_sent = output(
            "Error: the worker did not answer in time, so this call was withdrawn before it was sent: it did not run.",
        )?;
        let sent = output(
            "Error: the worker did not answer this call in time, and it was cancelled. It may have run, in part or in \
             full; check its effects before retrying.",
        )?;
        self.db
            .write(move |c| {
                let row = query_one(
                    c,
                    &format!("SELECT {EXEC_COLS} FROM execs WHERE id = ?1"),
                    [&id],
                    exec_from_row,
                    "read an exec",
                )?;
                let Some(row) = row else { return Ok(None) };
                if !row.is_open() {
                    return Ok(Some(Abandoned::Done(Box::new(row))));
                }
                let was_sent = row.state == ExecState::Sent;
                c.execute(
                    "UPDATE execs SET state = 'failed', output = ?2, done_at = ?3 WHERE id = ?1",
                    params![id, if was_sent { &sent } else { &not_sent }, now_ms()],
                )
                .ctx("give up an exec")?;
                Ok(Some(if was_sent { Abandoned::Sent { worker_id: row.worker_id } } else { Abandoned::NotSent }))
            })
            .await
    }

    /// Stores an exec's result, `Done` or (for an error output) `Failed`. A second result for
    /// the same exec, as when a worker re-sends after a reconnect, changes nothing. Returns
    /// whether this call stored it.
    ///
    /// # Errors
    /// The write failed.
    pub async fn finish_exec(&self, id: &str, output: &ToolOutput, duration_ms: u64) -> Result<bool, StoreError> {
        let id = id.to_owned();
        let state = if output.is_error { ExecState::Failed } else { ExecState::Done };
        let output = serde_json::to_string(output).map_err(|_| StoreError::Encode("the exec's output"))?;
        let duration_ms = i64::try_from(duration_ms).unwrap_or(i64::MAX);
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE execs SET state = ?2, output = ?3, duration_ms = ?4, done_at = ?5
                     WHERE id = ?1 AND state IN ('queued', 'sent')",
                    params![id, state, output, duration_ms, now_ms()],
                )
                .ctx("finish an exec")
                .map(|n| n > 0)
            })
            .await
    }

    /// Puts an exec the worker refused (it was not run) back in the queue. Only an open exec of
    /// that worker changes. Returns whether it did.
    ///
    /// # Errors
    /// The write failed.
    pub async fn requeue_exec(&self, id: &str, worker_id: &str) -> Result<bool, StoreError> {
        let (id, worker) = (id.to_owned(), worker_id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE execs SET state = 'queued', sent_at = NULL
                     WHERE id = ?1 AND worker_id = ?2 AND state IN ('queued', 'sent')",
                    params![id, worker],
                )
                .ctx("requeue an exec")
                .map(|n| n > 0)
            })
            .await
    }

    /// Fails every open exec of a worker with `reason` (it was revoked). Returns their ids.
    ///
    /// # Errors
    /// The write failed.
    pub async fn fail_open_execs(&self, worker_id: &str, reason: &str) -> Result<Vec<String>, StoreError> {
        let worker = worker_id.to_owned();
        let output = serde_json::to_string(&ToolOutput::error(reason)).map_err(|_| StoreError::Encode("an output"))?;
        self.db
            .write(move |c| {
                query_all(
                    c,
                    "UPDATE execs SET state = 'failed', output = ?2, done_at = ?3
                     WHERE worker_id = ?1 AND state IN ('queued', 'sent') RETURNING id",
                    params![worker, output, now_ms()],
                    |r| r.get(0),
                    ("prepare failing execs", "fail open execs"),
                )
            })
            .await
    }

    /// Fails open execs that will not get a result:
    /// - sent to a connected worker (one of `connected`) longer ago than twice their timeout
    ///   plus `grace_ms`: the worker enforces the timeout once a slot is free, so it should have
    ///   answered (the caller cancels it on the worker, so it does not run later);
    /// - never sent (`queued`), for a worker that is not connected, created longer ago than
    ///   `offline_ms`. A sent exec waits for its worker: the worker's journal answers it.
    ///
    /// Returns their ids and workers.
    ///
    /// # Errors
    /// The write failed.
    pub async fn expire_execs(
        &self,
        connected: &[String],
        grace_ms: i64,
        offline_ms: i64,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let connected = serde_json::to_string(connected).map_err(|_| StoreError::Encode("the connected workers"))?;
        let late = serde_json::to_string(&ToolOutput::error(
            "Error: the worker did not answer this call in time, and it was cancelled. It may have run in part; \
             check its effects before retrying.",
        ))
        .map_err(|_| StoreError::Encode("an output"))?;
        let offline =
            serde_json::to_string(&ToolOutput::error("Error: the worker was offline too long; this call was not run."))
                .map_err(|_| StoreError::Encode("an output"))?;
        self.db
            .write(move |c| {
                let now = now_ms();
                query_all(
                    c,
                    "UPDATE execs SET state = 'failed', done_at = ?4,
                         output = CASE WHEN worker_id IN (SELECT value FROM json_each(?1)) THEN ?5 ELSE ?6 END
                     WHERE state IN ('queued', 'sent') AND (
                         (worker_id IN (SELECT value FROM json_each(?1))
                             AND sent_at IS NOT NULL AND sent_at + timeout_secs * 2000 + ?2 < ?4)
                         OR (worker_id NOT IN (SELECT value FROM json_each(?1))
                             AND state = 'queued' AND created_at + ?3 < ?4))
                     RETURNING id, worker_id",
                    params![connected, grace_ms, offline_ms, now, late, offline],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare expiring execs", "expire execs"),
                )
            })
            .await
    }

    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn exec(&self, id: &str) -> Result<Option<ExecRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {EXEC_COLS} FROM execs WHERE id = ?1"),
                    [id],
                    exec_from_row,
                    "read an exec",
                )
            })
            .await
    }

    /// A worker's open execs (queued or sent), oldest first: what to re-send after it reconnects.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn open_execs(&self, worker_id: &str) -> Result<Vec<ExecRow>, StoreError> {
        let w = worker_id.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {EXEC_COLS} FROM execs WHERE worker_id = ?1 AND state IN ('queued', 'sent')
                         ORDER BY created_at, rowid"
                    ),
                    [w],
                    exec_from_row,
                    ("prepare open execs", "list open execs"),
                )
            })
            .await
    }

    /// How many open execs (queued or sent) each worker has.
    ///
    /// # Errors
    /// The read failed.
    pub async fn open_exec_counts(&self) -> Result<HashMap<String, u32>, StoreError> {
        let counts = self
            .db
            .read(|c| {
                query_all(
                    c,
                    "SELECT worker_id, COUNT(*) FROM execs WHERE state IN ('queued', 'sent') GROUP BY worker_id",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare the open execs", "count the open execs"),
                )
            })
            .await?;
        Ok(counts.into_iter().collect())
    }

    /// Who has a call that is open (queued or sent): an agent, or a part of the machine.
    ///
    /// # Errors
    /// The read failed.
    pub async fn askers_of_open_execs(&self) -> Result<HashSet<String>, StoreError> {
        let askers = self
            .db
            .read(|c| {
                query_all(
                    c,
                    "SELECT DISTINCT requested_by FROM execs WHERE state IN ('queued', 'sent')",
                    [],
                    |r| r.get(0),
                    ("prepare who has open execs", "read who has open execs"),
                )
            })
            .await?;
        Ok(askers.into_iter().collect())
    }

    /// The finished calls one session of `agent` made with any of `tools`, oldest first. An
    /// agent's calls are named `<agent>.<session>.<turn>.<n>`, so this reads only that session.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn session_calls(
        &self,
        agent: &str,
        session: u32,
        tools: &'static [&'static str],
    ) -> Result<Vec<SessionCall>, StoreError> {
        // `/` is the character after `.`: every id that starts with the prefix is in between.
        let (from, to) = (format!("{agent}.{session}."), format!("{agent}.{session}/"));
        let tools = serde_json::to_string(tools).map_err(|_| StoreError::Encode("tool names"))?;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    SESSION_CALLS,
                    [from, to, tools],
                    |r| {
                        Ok(SessionCall {
                            tool: r.get(0)?,
                            input: json_column(r, 1)?,
                            ok: r.get(2)?,
                            metadata: optional_json(r, 3)?.unwrap_or_default(),
                        })
                    },
                    ("prepare a session's calls", "list a session's calls"),
                )
            })
            .await
    }

    /// The input of the last `look` since `since_ms` that showed pages to someone who worked on
    /// `task`: how to build and serve the project, and to get where the pages are.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn last_look_of(&self, task: &str, since_ms: i64) -> Result<Option<Value>, StoreError> {
        // An agent's checkout is `agents/<agent>/<task>`; the gate's are not named after tasks.
        let checkout = format!("agents/%/{task}");
        self.db
            .read(move |c| {
                query_one(
                    c,
                    LAST_LOOK_OF,
                    params![since_ms, checkout],
                    |r| json_column(r, 0),
                    "find a task's last look",
                )
            })
            .await
    }

    /// The looks since `since_ms` that showed pages to agents of the run, the latest first and at
    /// most `limit`.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn looks_that_showed(
        &self,
        run_id: i64,
        since_ms: i64,
        limit: u32,
    ) -> Result<Vec<ShownLook>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    LOOKS_THAT_SHOWED,
                    params![since_ms, run_id, limit],
                    |r| {
                        let opened: Option<String> = r.get(2)?;
                        let opened = opened.and_then(|o| serde_json::from_str(&o).ok());
                        Ok(ShownLook { input: json_column(r, 0)?, cwd: r.get(1)?, opened })
                    },
                    ("prepare the looks", "list the looks that showed pages"),
                )
            })
            .await
    }

    /// The files that the calls whose ids begin with `ids` and a dot read, by name.
    ///
    /// # Errors
    /// The read failed.
    pub async fn files_read(&self, ids: &str) -> Result<Vec<String>, StoreError> {
        // The dot and the character after it: the whole range is read from the index of the ids.
        let (from, to) = (format!("{ids}."), format!("{ids}/"));
        self.db
            .read(move |c| {
                query_all(
                    c,
                    FILES_READ,
                    params![from, to],
                    |r| r.get(0),
                    ("prepare the files read", "list the files read"),
                )
            })
            .await
    }

    /// The latest looks of the run's agents that showed something, the newest first and at most
    /// `limit`, among its `among` latest looks: those that showed nothing do not make it read on.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn newest_looks(&self, run_id: i64, among: u32, limit: u32) -> Result<Vec<LookRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    NEWEST_LOOKS,
                    params![run_id, among, limit],
                    look_from_row,
                    ("prepare the newest looks", "list the newest looks"),
                )
            })
            .await
    }

    /// The looks with pictures since `since_ms` that `by` took in checkouts whose path begins with
    /// `folder`, the newest first and at most `limit`, among its `among` latest looks there.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn looks_in(
        &self,
        (by, folder): (&str, &str),
        since_ms: i64,
        among: u32,
        limit: u32,
    ) -> Result<Vec<LookRow>, StoreError> {
        let (by, folder) = (by.to_owned(), folder.to_owned());
        self.db
            .read(move |c| {
                query_all(
                    c,
                    LOOKS_IN,
                    params![by, folder, since_ms, among, limit],
                    look_from_row,
                    ("prepare the looks in a folder", "list the looks in a folder"),
                )
            })
            .await
    }

    /// The run a call is of: the one that asked for it, else that of the agent it is of.
    ///
    /// # Errors
    /// The read failed.
    pub async fn run_of_exec(&self, id: &str) -> Result<Option<i64>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT COALESCE(run_id, (SELECT a.run_id FROM agents a WHERE a.id = execs.requested_by))
                     FROM execs WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                    "read whose a call is",
                )
                .map(Option::flatten)
            })
            .await
    }

    /// How many calls were made since `since_ms`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn exec_count(&self, since_ms: i64) -> Result<u32, StoreError> {
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_value(
                    c,
                    &format!("SELECT COUNT(*) FROM execs WHERE created_at >= ?1{whose}"),
                    [since_ms],
                    |r| r.get(0),
                    "count the calls since a moment",
                )
            })
            .await
    }

    /// The latest execs, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn recent_execs(&self, limit: u32) -> Result<Vec<ExecRow>, StoreError> {
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {EXEC_COLS} FROM execs INDEXED BY execs_by_created WHERE TRUE{whose} ORDER BY created_at DESC, rowid DESC LIMIT ?1"
                    ),
                    [limit],
                    exec_from_row,
                    ("prepare recent execs", "list recent execs"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::workers::tests::enrolled;
    use serde_json::json;

    fn new_exec(worker_id: &str) -> NewExec {
        NewExec {
            id: None,
            worker_id: worker_id.into(),
            tool: "shell".into(),
            input: json!({"command": "uname"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "owner".into(),
        }
    }

    /// With the index of the states, each of these read every finished call of the file: seconds on a
    /// file with some hundred thousand, and every agent that finished a page asked.
    #[tokio::test]
    async fn no_search_of_calls_reads_them_all() {
        let (_d, s) = store().await;
        enrolled(&s, "a").await;
        s.db.write(|c| {
            c.execute_batch(
                "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 9999)
                 INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at)
                 SELECT 'b-' || (i % 40) || '.' || (i / 400) || '.' || i || '.0', (SELECT id FROM workers),
                        CASE WHEN i % 100 = 0 THEN 'look' ELSE 'read' END, '{}', 60, 'done', 'b-' || (i % 40), i, i FROM n;",
            )
            .ctx("fill")
        })
        .await
        .unwrap();
        s.optimize().await.unwrap();
        let ids = "INDEX sqlite_autoindex_execs_1 (id>? AND id<?)";
        let looks = "INDEX execs_looks (created_at>?)";
        let by = "INDEX execs_looks_by (requested_by=? AND created_at>?)";
        // From the index alone: the rows of calls are long.
        let agents = "COVERING INDEX execs_looks_by (requested_by=?)";
        let gate = "COVERING INDEX execs_looks_by (requested_by=? AND created_at>?)";
        for (sql, want) in [
            (SESSION_CALLS, ids),
            (FILES_READ, ids),
            (LAST_LOOK_OF, looks),
            (LOOKS_THAT_SHOWED, by),
            (NEWEST_LOOKS, agents),
            (LOOKS_IN, gate),
        ] {
            let plan =
                s.db.read(move |c| {
                    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).ctx("prepare")?;
                    let mut rows = st.raw_query();
                    let mut plan = Vec::new();
                    while let Some(r) = rows.next().ctx("explain")? {
                        plan.push(r.get::<_, String>(3).ctx("read a step")?);
                    }
                    Ok(plan.join("\n"))
                })
                .await
                .unwrap();
            assert!(plan.contains(want), "{sql}\n{plan}");
        }
    }

    /// A call that goes out at once is stored as sent in one write, and is then like any other.
    #[tokio::test]
    async fn a_call_that_goes_out_at_once_is_stored_as_sent() {
        let (_d, s) = store().await;
        let (a, b) = (enrolled(&s, "a").await, enrolled(&s, "b").await);
        let named = |id: &str| NewExec { id: Some(id.into()), ..new_exec(&a) };
        let (row, new) = s.create_sent_exec(named("b-1.1.1.0"), None).await.unwrap();
        assert!(new && row.state == ExecState::Sent && row.sent_at.is_some());
        assert_eq!(s.exec("b-1.1.1.0").await.unwrap().unwrap(), row);
        assert!(s.mark_exec_sent(&row.id).await.unwrap(), "it goes out again when its worker comes back");
        s.create_exec(named("b-1.1.2.0")).await.unwrap();
        let (kept, new) = s.create_sent_exec(named("b-1.1.2.0"), None).await.unwrap();
        assert!(!new && kept.state == ExecState::Queued, "one that was there stays as it is");
        s.create_exec(new_exec(&b)).await.unwrap();
        assert_eq!(s.open_exec_counts().await.unwrap(), HashMap::from([(a.clone(), 2), (b.clone(), 1)]));
        let asker = new_exec(&a).requested_by;
        assert_eq!(s.askers_of_open_execs().await.unwrap(), HashSet::from([asker]));
        assert!(s.finish_exec("b-1.1.1.0", &ToolOutput::ok("hi"), 1).await.unwrap());
        assert_eq!(s.open_exec_counts().await.unwrap()[&a], 1);
    }

    #[tokio::test]
    async fn a_sessions_calls_are_its_own_and_in_order() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let calls = [("b-1.2.4.0", "look"), ("b-1.2.3.0", "write"), ("b-1.2.5.0", "shell"), ("b-1.21.1.0", "look")];
        for (id, tool) in calls {
            let new = NewExec { id: Some(id.into()), tool: tool.into(), ..new_exec(&w) };
            s.create_exec(new).await.unwrap();
        }
        let looked = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
        s.finish_exec("b-1.2.4.0", &looked, 1).await.unwrap();
        s.finish_exec("b-1.2.3.0", &ToolOutput::error("no"), 1).await.unwrap();
        s.finish_exec("b-1.2.5.0", &ToolOutput::ok("hi"), 1).await.unwrap();
        let calls = s.session_calls("b-1", 2, &["look", "write"]).await.unwrap();
        let brief: Vec<_> = calls.iter().map(|c| (c.tool.as_str(), c.ok)).collect();
        assert_eq!(brief, [("look", true), ("write", false)], "the shell and session 21 are not asked for");
        assert_eq!(calls[0].metadata["looked"], true);
        assert!(s.session_calls("b-1", 21, &["look"]).await.unwrap().is_empty(), "it is not finished");
    }

    #[tokio::test]
    async fn the_last_look_of_a_task_is_the_last_that_showed_its_pages() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let seen = || ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
        for (id, cwd, port, out) in [
            ("b-1.1.1.0", "agents/b-1/T-7", 1, Some(seen())),
            ("b-1.1.2.0", "agents/b-1/T-7", 2, Some(seen())),
            ("b-1.1.3.0", "agents/b-1/T-7", 3, Some(ToolOutput::ok("no page came"))),
            ("b-1.1.4.0", "agents/b-1/T-7", 4, Some(ToolOutput::error("the build failed"))),
            ("b-1.1.5.0", "agents/b-1/T-7", 5, None),
            ("b-2.1.1.0", "agents/b-2/T-77", 6, Some(seen())),
            ("gate.1.0", "gate-audit/shop/1.0", 7, Some(seen())),
        ] {
            let (input, cwd) = (json!({"port": port}), Some(cwd.into()));
            let new = NewExec { id: Some(id.into()), tool: "look".into(), input, cwd, ..new_exec(&w) };
            s.create_exec(new).await.unwrap();
            if let Some(out) = out {
                s.finish_exec(id, &out, 1).await.unwrap();
            }
        }
        assert_eq!(s.last_look_of("T-7", 0).await.unwrap(), Some(json!({"port": 2})));
        assert_eq!(s.last_look_of("T-77", 0).await.unwrap(), Some(json!({"port": 6})));
        assert_eq!(s.last_look_of("T-8", 0).await.unwrap(), None);
        assert_eq!(s.last_look_of("T-7", now_ms() + 1000).await.unwrap(), None, "too old to go by");

        let run = s.current_run("demo").await.unwrap().id;
        assert!(s.looks_that_showed(run, 0, 9).await.unwrap().is_empty(), "nobody of this run looked");
        let agent = new_exec(&w).requested_by;
        let new = crate::NewAgent { id: agent, run_id: run, cluster: "c".into(), role: "builder".into() };
        s.upsert_agent(new).await.unwrap();
        let ports = |looks: Vec<ShownLook>| -> Vec<i64> {
            looks.iter().map(|look| look.input["port"].as_i64().unwrap()).collect()
        };
        assert_eq!(ports(s.looks_that_showed(run, 0, 9).await.unwrap()), [7, 6, 2, 1]);
        assert_eq!(ports(s.looks_that_showed(run, 0, 2).await.unwrap()), [7, 6]);
        assert!(s.looks_that_showed(run, now_ms() + 1000, 9).await.unwrap().is_empty());

        let new =
            NewExec { id: Some("b-3.1.1.0".into()), tool: "look".into(), input: json!({"port": 8}), ..new_exec(&w) };
        s.create_exec(new).await.unwrap();
        let out = seen().with_metadata(json!({"looked": true, "pages": ["/a", "/b"], "opened": ["/b"]}));
        s.finish_exec("b-3.1.1.0", &out, 1).await.unwrap();
        let looks = s.looks_that_showed(run, 0, 2).await.unwrap();
        assert_eq!(looks[0].opened, Some(vec!["/b".to_owned()]));
        assert_eq!(looks[1].opened, None, "that one did not say");
    }

    #[tokio::test]
    async fn the_newest_looks_are_those_of_the_run_with_pictures() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let run = s.current_run("demo").await.unwrap().id;
        let agent = new_exec(&w).requested_by;
        let new = crate::NewAgent { id: agent.clone(), run_id: run, cluster: "c".into(), role: "builder".into() };
        s.upsert_agent(new).await.unwrap();
        for (id, tool, by, label) in [
            ("b.1.1.0", "look", agent.as_str(), Some("/a")),
            ("b.1.2.0", "look", agent.as_str(), None),
            ("b.1.3.0", "browse", agent.as_str(), Some("/x")),
            ("b.1.4.0", "look", "another-run", Some("/y")),
            ("b.1.5.0", "look", agent.as_str(), Some("/b")),
            ("b.1.6.0", "bash", agent.as_str(), None),
        ] {
            let cwd = Some("agents/b/T-7".to_owned());
            let new = NewExec { id: Some(id.into()), tool: tool.into(), requested_by: by.into(), cwd, ..new_exec(&w) };
            s.create_exec(new).await.unwrap();
            let picture = |l: &str| Picture { label: l.into(), file: Some("f.jpg".into()), ..Picture::default() };
            let out = ToolOutput { images: label.map(picture).into_iter().collect(), ..ToolOutput::ok("seen") };
            s.finish_exec(id, &out, 1).await.unwrap();
        }
        let of = |rows: Vec<LookRow>| rows.iter().map(|r| r.pictures[0].label.clone()).collect::<Vec<_>>();
        let newest = s.newest_looks(run, 99, 9).await.unwrap();
        assert_eq!((newest[0].agent.as_str(), newest[0].cwd.as_deref()), (agent.as_str(), Some("agents/b/T-7")));
        assert_eq!(of(newest), ["/b", "/a"]);
        assert_eq!(of(s.newest_looks(run, 99, 1).await.unwrap()), ["/b"]);
        assert_eq!(of(s.newest_looks(run, 2, 9).await.unwrap()), ["/b"], "the older calls are not searched");
        assert!(s.newest_looks(run + 1, 99, 9).await.unwrap().is_empty());
        // Another project is busy meanwhile: its calls take nothing from what this one is searched for.
        let other = s.current_run("other").await.unwrap().id;
        for n in 0..9 {
            let new = NewExec { id: Some(format!("c.1.{n}.0")), requested_by: "c".into(), ..new_exec(&w) };
            s.for_run(other).create_exec(new).await.unwrap();
            s.finish_exec(&format!("c.1.{n}.0"), &ToolOutput::ok("seen"), 1).await.unwrap();
        }
        assert_eq!(of(s.newest_looks(run, 2, 9).await.unwrap()), ["/b"]);
    }

    #[tokio::test]
    async fn the_files_read_are_those_of_one_caller() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        for (id, tool, path, fine) in [
            ("critic.1.a.1.0", "read", "src/b.rs", true),
            ("critic.1.a.2.0", "read", "src/b.rs", true),
            ("critic.1.a.2.1", "read", "src/a.rs", true),
            ("critic.1.a.3.0", "read", "src/gone.rs", false),
            ("critic.1.a.4.0", "list", "src", true),
            ("critic.1.ab.1.0", "read", "src/other.rs", true),
        ] {
            let new = NewExec { id: Some(id.into()), tool: tool.into(), input: json!({"path": path}), ..new_exec(&w) };
            s.create_exec(new).await.unwrap();
            let out = if fine { ToolOutput::ok("x") } else { ToolOutput::error("there is no such file") };
            s.finish_exec(id, &out, 1).await.unwrap();
        }
        assert_eq!(s.files_read("critic.1.a").await.unwrap(), ["src/a.rs", "src/b.rs"]);
    }

    #[tokio::test]
    async fn the_looks_in_a_folder_are_those_of_one_caller_and_of_no_other_run() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        for (id, by, cwd) in [
            ("g.1", "gate", "gate-main/demo/7.0.a"),
            ("g.2", "gate", "gate-main/demo/71.0.a"),
            ("g.3", "gate", "gate/demo/7.0.a"),
            ("g.4", "builder-01", "gate-main/demo/7.0.a"),
            ("g.5", "gate", "gate-main/demo/7.2.b"),
        ] {
            let (tool, by) = ("look".to_owned(), by.to_owned());
            let new = NewExec { id: Some(id.into()), tool, requested_by: by, cwd: Some(cwd.into()), ..new_exec(&w) };
            s.create_exec(new).await.unwrap();
            let picture = Picture { label: id.into(), file: Some("f.jpg".into()), ..Picture::default() };
            let out = ToolOutput { images: vec![picture], ..ToolOutput::ok("seen") };
            s.finish_exec(id, &out, 1).await.unwrap();
        }
        let seen = async |since, limit| {
            let rows = s.looks_in(("gate", "gate-main/demo/7."), since, 99, limit).await.unwrap();
            rows.iter().map(|r| r.pictures[0].label.clone()).collect::<Vec<_>>()
        };
        assert_eq!(seen(0, 9).await, ["g.5", "g.1"]);
        assert_eq!(seen(0, 1).await, ["g.5"]);
        assert!(seen(now_ms() + 1000, 9).await.is_empty());
    }

    #[tokio::test]
    async fn an_exec_finishes_once() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let (x, _) = s.create_exec(new_exec(&w)).await.unwrap();
        assert!(x.is_open());
        assert_eq!(s.open_execs(&w).await.unwrap().len(), 1);
        s.mark_exec_sent(&x.id).await.unwrap();
        assert_eq!(s.exec(&x.id).await.unwrap().unwrap().state, ExecState::Sent);
        assert!(s.finish_exec(&x.id, &ToolOutput::ok("Linux"), 12).await.unwrap());
        assert!(!s.finish_exec(&x.id, &ToolOutput::error("again"), 99).await.unwrap());
        s.mark_exec_sent(&x.id).await.unwrap();
        let got = s.exec(&x.id).await.unwrap().unwrap();
        assert_eq!((got.state, got.duration_ms), (ExecState::Done, Some(12)));
        assert_eq!(got.output, Some(ToolOutput::ok("Linux")));
        assert!(s.open_execs(&w).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_error_output_fails_the_exec() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let (x, _) = s.create_exec(new_exec(&w)).await.unwrap();
        s.finish_exec(&x.id, &ToolOutput::error("no such file"), 1).await.unwrap();
        assert_eq!(s.exec(&x.id).await.unwrap().unwrap().state, ExecState::Failed);
    }

    #[tokio::test]
    async fn a_named_exec_is_created_once_and_found_again() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let named = NewExec { id: Some("builder-01.3.12.0".into()), ..new_exec(&w) };
        let (x, created) = s.create_exec(named.clone()).await.unwrap();
        assert!(created);
        assert_eq!(x.id, "builder-01.3.12.0");
        s.finish_exec(&x.id, &ToolOutput::ok("done"), 5).await.unwrap();
        let same = NewExec { input: json!({"command": "uname"}), ..named.clone() };
        let (y, created) = s.create_exec(same).await.unwrap();
        assert!(!created, "the same id with the same call finds the first exec");
        assert_eq!((y.state, y.input), (ExecState::Done, json!({"command": "uname"})));
        let changed = NewExec { input: json!({"command": "other"}), ..named.clone() };
        assert!(
            matches!(s.create_exec(changed).await, Err(StoreError::Refused(_))),
            "the same id with another payload is refused, never answered with the old row"
        );
        let other_worker = NewExec { worker_id: enrolled(&s, "b").await, ..named.clone() };
        assert!(
            matches!(s.create_exec(other_worker).await, Err(StoreError::Refused(_))),
            "the same id sent to another worker is refused"
        );
        let other_cwd = NewExec { cwd: Some("elsewhere".into()), ..named };
        assert!(
            matches!(s.create_exec(other_cwd).await, Err(StoreError::Refused(_))),
            "the same id with another cwd is refused"
        );
    }

    fn sandbox(network: &str) -> Sandbox {
        serde_json::from_value(json!({
            "name": "builder-01",
            "dir": "agents/builder-01",
            "image": "andaime-sandbox:0.1.0",
            "cpus": 2.0,
            "memory_mb": 4096,
            "pids": 512,
            "network": network,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn an_exec_keeps_its_sandbox_and_an_open_one_takes_the_latest() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let named = NewExec { id: Some("builder-01.1.1.0".into()), ..new_exec(&w) };
        let (x, created) = s.create_exec_in(named.clone(), Some(sandbox("none"))).await.unwrap();
        assert!(created);
        assert_eq!(x.sandbox, Some(sandbox("none")));
        assert_eq!(s.open_execs(&w).await.unwrap()[0].sandbox, Some(sandbox("none")), "it goes out again with it");
        // Asked again while open: the latest sandbox goes out with it.
        let (y, created) = s.create_exec_in(named.clone(), Some(sandbox("default"))).await.unwrap();
        assert!(!created);
        assert_eq!(s.exec(&y.id).await.unwrap().unwrap().sandbox, Some(sandbox("default")));
        // Once it ended, it stays as it ran.
        s.finish_exec(&y.id, &ToolOutput::ok("done"), 1).await.unwrap();
        let (z, _) = s.create_exec_in(named, None).await.unwrap();
        assert_eq!(z.sandbox, Some(sandbox("default")));
        // The worker's own calls have none, and their rows say nothing about it.
        let (plain, _) = s.create_exec(new_exec(&w)).await.unwrap();
        assert_eq!(s.exec(&plain.id).await.unwrap().unwrap().sandbox, None);
        assert!(serde_json::to_value(&plain).unwrap().get("sandbox").is_none());
    }

    #[tokio::test]
    async fn exec_ids_are_checked() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        for bad in ["", "a/b", "../x", "a b", &"x".repeat(129)] {
            assert!(!valid_exec_id(bad), "{bad:?}");
            assert!(s.create_exec(NewExec { id: Some(bad.to_owned()), ..new_exec(&w) }).await.is_err());
        }
        assert!(valid_exec_id("x_01jabc"));
    }

    #[tokio::test]
    async fn refused_execs_requeue_and_stale_ones_expire() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let (x, _) = s.create_exec(new_exec(&w)).await.unwrap();
        s.mark_exec_sent(&x.id).await.unwrap();
        assert!(!s.requeue_exec(&x.id, "w-99").await.unwrap(), "only by the worker it went to");
        assert!(s.requeue_exec(&x.id, &w).await.unwrap());
        let row = s.exec(&x.id).await.unwrap().unwrap();
        assert_eq!((row.state, row.sent_at), (ExecState::Queued, None));

        // Nothing is stale yet.
        assert!(s.expire_execs(std::slice::from_ref(&w), 60_000, 3_600_000).await.unwrap().is_empty());
        // Connected and sent long ago (a negative grace puts the deadline in the past), unless
        // the worker said it starts later.
        s.mark_exec_sent(&x.id).await.unwrap();
        assert!(!s.delay_exec(&x.id, "w-99", 600_000).await.unwrap(), "only by the worker it went to");
        assert!(s.delay_exec(&x.id, &w, 600_000).await.unwrap());
        assert!(s.expire_execs(std::slice::from_ref(&w), -2 * 61_000 - 60_000, 3_600_000).await.unwrap().is_empty());
        s.mark_exec_sent(&x.id).await.unwrap();
        let gone = s.expire_execs(std::slice::from_ref(&w), -2 * 61_000 - 60_000, 3_600_000).await.unwrap();
        assert_eq!(gone, [(x.id.clone(), w.clone())]);
        let row = s.exec(&x.id).await.unwrap().unwrap();
        assert!(row.state == ExecState::Failed && row.output.unwrap().content.contains("did not answer"));
        // Sent to a worker that is away: it waits for the worker's journal, however old.
        let (v, _) = s.create_exec(new_exec(&w)).await.unwrap();
        s.mark_exec_sent(&v.id).await.unwrap();
        assert!(s.expire_execs(&[], 60_000, -1).await.unwrap().iter().all(|(id, _)| id != &v.id));
        // Not connected: created long ago.
        let (y, _) = s.create_exec(new_exec(&w)).await.unwrap();
        assert!(s.expire_execs(&[], 60_000, 3_600_000).await.unwrap().is_empty());
        let gone = s.expire_execs(&[], 60_000, -1).await.unwrap();
        assert!(gone.contains(&(y.id.clone(), w.clone())), "{gone:?}");
        assert!(s.exec(&y.id).await.unwrap().unwrap().output.unwrap().content.contains("offline"));
        // Revoked: every open exec fails at once, the sent one that waited too.
        let (z, _) = s.create_exec(new_exec(&w)).await.unwrap();
        let mut failed = s.fail_open_execs(&w, "revoked").await.unwrap();
        failed.sort();
        let mut want = vec![v.id, z.id];
        want.sort();
        assert_eq!(failed, want);
    }

    #[tokio::test]
    async fn an_exec_given_up_says_whether_it_can_have_run_and_is_never_sent() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let (queued, _) = s.create_exec(new_exec(&w)).await.unwrap();
        assert_eq!(s.abandon_exec(&queued.id).await.unwrap(), Some(Abandoned::NotSent));
        assert!(!s.mark_exec_sent(&queued.id).await.unwrap(), "a given-up exec never goes out");
        let row = s.exec(&queued.id).await.unwrap().unwrap();
        assert!(row.state == ExecState::Failed && row.output.unwrap().content.contains("did not run"));
        assert!(s.open_execs(&w).await.unwrap().is_empty(), "nothing to re-send on reconnect");

        let (sent, _) = s.create_exec(new_exec(&w)).await.unwrap();
        assert!(s.mark_exec_sent(&sent.id).await.unwrap());
        assert_eq!(s.abandon_exec(&sent.id).await.unwrap(), Some(Abandoned::Sent { worker_id: w.clone() }));
        let row = s.exec(&sent.id).await.unwrap().unwrap();
        assert!(row.output.unwrap().content.contains("may have run"));
        assert!(!s.finish_exec(&sent.id, &ToolOutput::ok("late"), 1).await.unwrap(), "a late result changes nothing");

        let (done, _) = s.create_exec(new_exec(&w)).await.unwrap();
        s.finish_exec(&done.id, &ToolOutput::ok("Linux"), 1).await.unwrap();
        let Some(Abandoned::Done(row)) = s.abandon_exec(&done.id).await.unwrap() else { panic!("not done") };
        assert_eq!(row.output, Some(ToolOutput::ok("Linux")));
        assert_eq!(s.abandon_exec("x_none").await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_exec_needs_a_real_worker() {
        let (_d, s) = store().await;
        assert!(s.create_exec(new_exec("w-99")).await.is_err());
    }

    #[tokio::test]
    async fn open_and_recent_execs_are_ordered() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "a").await;
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(s.create_exec(new_exec(&w)).await.unwrap().0.id);
        }
        let open: Vec<_> = s.open_execs(&w).await.unwrap().into_iter().map(|x| x.id).collect();
        assert_eq!(open, ids);
        let recent: Vec<_> = s.recent_execs(2).await.unwrap().into_iter().map(|x| x.id).collect();
        assert_eq!(recent, [ids[2].clone(), ids[1].clone()]);
        assert_eq!(s.exec_count(0).await.unwrap(), 3);
        assert_eq!(s.exec_count(now_ms() + 1000).await.unwrap(), 0);
    }
}
