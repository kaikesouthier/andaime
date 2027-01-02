//! New execs: each id names one call, once and for all.

use super::{EXEC_COLS, ExecRow, exec_from_row, packed};
use crate::query::{query_one, query_value};
use crate::{ExecState, Sql, Store, StoreError, now_ms};
use andaime_proto::Sandbox;
use rusqlite::params;
use serde_json::Value;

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

/// An exec id: 1 to 128 characters of `A-Z a-z 0-9 . _ -`. It names files and log lines on the
/// worker, so nothing else is allowed.
#[must_use]
pub fn valid_exec_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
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
        let packed = if row.tool == "shell" { packed::pack(&input) } else { None };
        let sandbox = row
            .sandbox
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| StoreError::Encode("the exec's sandbox"))?;
        let run = self.run;
        self.db
            .write(move |c| {
                // Checked in the same write that inserts it, so a revocation ordered before this
                // one refuses the exec, and one ordered after it fails the row this inserts.
                let revoked: Option<bool> = query_one(
                    c,
                    "SELECT revoked FROM workers WHERE id = ?1",
                    [&row.worker_id],
                    |r| r.get(0),
                    "read a worker's revocation",
                )?;
                match revoked {
                    None => return Err(StoreError::NoSuchWorker(row.worker_id.clone())),
                    Some(true) => return Err(StoreError::WorkerRevoked(row.worker_id.clone())),
                    Some(false) => {}
                }
                let n = c
                    .execute(
                        "INSERT INTO execs (id, worker_id, tool, input, cwd, timeout_secs, state, requested_by, created_at,
                                            sandbox, run_id, sent_at)
                         VALUES (?1, ?2, ?3, coalesce(?13, ?4), ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) ON CONFLICT (id) DO NOTHING",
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
                            row.sent_at,
                            packed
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
}
