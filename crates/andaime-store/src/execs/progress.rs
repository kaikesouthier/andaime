//! An exec on its way: sent, put off, given up, finished, failed or past its time.

use super::{EXEC_COLS, ExecRow, exec_from_row, packed};
use crate::query::{query_all, query_one};
use crate::{ExecState, Sql, Store, StoreError, now_ms};
use andaime_core::ToolOutput;
use rusqlite::params;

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

impl Store {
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
        let packed = packed::pack(&output);
        let duration_ms = i64::try_from(duration_ms).unwrap_or(i64::MAX);
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE execs SET state = ?2, output = iif(tool = 'look', ?3, coalesce(?6, ?3)), duration_ms = ?4,
                                      done_at = ?5
                     WHERE id = ?1 AND state IN ('queued', 'sent')",
                    params![id, state, output, duration_ms, now_ms(), packed],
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
}
