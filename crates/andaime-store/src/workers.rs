//! Enrolled workers and what the controller last saw of them.

mod meta;

use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, WorkerState, json_column, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An enrolled worker. `capabilities` and `load` are kept as the worker last sent them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerRow {
    pub id: String,
    pub name: String,
    pub cert_fingerprint: String,
    pub token_id: String,
    pub enrolled_at: i64,
    pub last_seen_at: Option<i64>,
    pub state: WorkerState,
    pub address: Option<String>,
    pub capabilities: Value,
    pub load: Value,
    /// Revoked by the owner: its certificate is refused.
    pub revoked: bool,
    /// The owner asked it to drain: it takes no new work, across reconnects.
    pub draining: bool,
    /// When its certificate was last renewed, if ever.
    pub renewed_at: Option<i64>,
}

const WORKER_COLS: &str = "id, name, cert_fingerprint, token_id, enrolled_at, last_seen_at, state, address, capabilities, load, revoked, draining, renewed_at";

/// What an open exec's result says when its worker is revoked before it answered.
pub const REVOKED_EXEC_REASON: &str =
    "Error: the worker was revoked before it answered this call; if it had started, it may have run in part.";

/// Why a renewed certificate was not recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenewProblem {
    Unknown,
    Revoked,
    /// The session's certificate is no longer the worker's current one.
    NotCurrent,
}

impl RenewProblem {
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Unknown => "there is no such worker",
            Self::Revoked => "this worker was revoked",
            Self::NotCurrent => "this connection's certificate is no longer the worker's current one",
        }
    }
}

fn worker_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkerRow> {
    Ok(WorkerRow {
        id: r.get(0)?,
        name: r.get(1)?,
        cert_fingerprint: r.get(2)?,
        token_id: r.get(3)?,
        enrolled_at: r.get(4)?,
        last_seen_at: r.get(5)?,
        state: r.get(6)?,
        address: r.get(7)?,
        capabilities: json_column(r, 8)?,
        load: json_column(r, 9)?,
        revoked: r.get(10)?,
        draining: r.get(11)?,
        renewed_at: r.get(12)?,
    })
}

impl Store {
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn worker(&self, id: &str) -> Result<Option<WorkerRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {WORKER_COLS} FROM workers WHERE id = ?1"),
                    [id],
                    worker_from_row,
                    "read a worker",
                )
            })
            .await
    }

    /// The worker a client certificate belongs to: its current certificate, or a renewed one it
    /// has not connected with yet.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn worker_by_fingerprint(&self, fingerprint: &str) -> Result<Option<WorkerRow>, StoreError> {
        let fp = fingerprint.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {WORKER_COLS} FROM workers WHERE cert_fingerprint = ?1 OR next_fingerprint = ?1"),
                    [fp],
                    worker_from_row,
                    "find a worker by fingerprint",
                )
            })
            .await
    }

    /// Every enrolled worker, in enrollment order.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn list_workers(&self) -> Result<Vec<WorkerRow>, StoreError> {
        self.db
            .read(|c| {
                query_all(
                    c,
                    &format!("SELECT {WORKER_COLS} FROM workers ORDER BY seq"),
                    [],
                    worker_from_row,
                    ("prepare workers", "list workers"),
                )
            })
            .await
    }

    /// A worker opened a session from `address`.
    ///
    /// # Errors
    /// The write failed.
    pub async fn worker_connected(&self, id: &str, address: &str, capabilities: &Value) -> Result<(), StoreError> {
        let (id, address) = (id.to_owned(), address.to_owned());
        let caps = serde_json::to_string(capabilities).map_err(|_| StoreError::Encode("capabilities"))?;
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE workers SET state = ?2, last_seen_at = ?3, address = ?4, capabilities = ?5 WHERE id = ?1",
                    params![id, WorkerState::Online, now_ms(), address, caps],
                )
                .ctx("record a connection")
                .map(drop)
            })
            .await
    }

    /// What a connected worker can do has changed.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_worker_capabilities(&self, id: &str, capabilities: &Value) -> Result<(), StoreError> {
        let id = id.to_owned();
        let caps = serde_json::to_string(capabilities).map_err(|_| StoreError::Encode("capabilities"))?;
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE workers SET last_seen_at = ?2, capabilities = ?3 WHERE id = ?1",
                    params![id, now_ms(), caps],
                )
                .ctx("record what a worker can do")
                .map(drop)
            })
            .await
    }

    /// A worker sent a heartbeat.
    ///
    /// # Errors
    /// The write failed.
    pub async fn worker_heartbeat(&self, id: &str, load: &Value) -> Result<(), StoreError> {
        let id = id.to_owned();
        let load = serde_json::to_string(load).map_err(|_| StoreError::Encode("load"))?;
        self.db
            .write(move |c| {
                c.execute("UPDATE workers SET last_seen_at = ?2, load = ?3 WHERE id = ?1", params![id, now_ms(), load])
                    .ctx("record a heartbeat")
                    .map(drop)
            })
            .await
    }

    /// Records a worker's new state. One that says it drains or has drained counts only while the
    /// owner's drain is on: a worker's word that it is done can arrive after it was put back to work.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_worker_state(&self, id: &str, state: WorkerState) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE workers SET state = ?2, last_seen_at = ?3
                     WHERE id = ?1 AND (draining OR ?2 NOT IN (?4, ?5))",
                    params![id, state, now_ms(), WorkerState::Draining, WorkerState::Drained],
                )
                .ctx("set a worker's state")
                .map(drop)
            })
            .await
    }

    /// Records the owner's drain (`on`) or its end. Returns whether the worker exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_worker_drain(&self, id: &str, on: bool) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE workers SET draining = ?2 WHERE id = ?1", params![id, on])
                    .ctx("set a worker's drain")
                    .map(|n| n > 0)
            })
            .await
    }

    /// Revokes a worker and fails every open exec of it, in one write: an exec stored before the
    /// revocation is failed, and one asked for after it is refused ([`Store::create_exec`]).
    /// Returns the failed exec ids, or `None` when there is no such worker.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_worker_and_fail_execs(
        &self,
        id: &str,
        reason: &str,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let (id, reason) = (id.to_owned(), reason.to_owned());
        let output = serde_json::to_string(&andaime_core::ToolOutput::error(reason))
            .map_err(|_| StoreError::Encode("an output"))?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE workers SET revoked = 1, state = ?2 WHERE id = ?1",
                        params![id, WorkerState::Offline],
                    )
                    .ctx("revoke a worker")?;
                if n == 0 {
                    return Ok(None);
                }
                let failed = query_all(
                    c,
                    "UPDATE execs SET state = 'failed', output = ?2, done_at = ?3
                     WHERE worker_id = ?1 AND state IN ('queued', 'sent') RETURNING id",
                    params![id, output, now_ms()],
                    |r| r.get(0),
                    ("prepare failing execs", "fail open execs"),
                )?;
                Ok(Some(failed))
            })
            .await
    }

    /// Revokes a worker: its certificate is refused from now on and its open execs fail.
    /// Returns whether it exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_worker(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.revoke_worker_and_fail_execs(id, REVOKED_EXEC_REASON).await?.is_some())
    }

    /// Records a renewed certificate (`next`) for a worker whose session uses `current`: from now
    /// on both are accepted, until the worker connects with the new one ([`Store::switch_to_renewed`]).
    /// A renewed certificate it never used is replaced. Returns `None` once recorded, or why it
    /// was not: a revoked worker, or `current` is no longer the worker's certificate.
    ///
    /// # Errors
    /// The write failed.
    pub async fn record_renewal(
        &self,
        id: &str,
        current: &str,
        next: &str,
    ) -> Result<Option<RenewProblem>, StoreError> {
        let (id, current, next) = (id.to_owned(), current.to_owned(), next.to_owned());
        self.db
            .write(move |c| {
                let row: Option<(String, bool)> = query_one(
                    c,
                    "SELECT cert_fingerprint, revoked FROM workers WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read a worker's certificate",
                )?;
                let problem = match row {
                    None => Some(RenewProblem::Unknown),
                    Some((_, true)) => Some(RenewProblem::Revoked),
                    Some((fp, false)) if fp != current => Some(RenewProblem::NotCurrent),
                    Some(_) => None,
                };
                if problem.is_none() {
                    c.execute(
                        "UPDATE workers SET next_fingerprint = ?2, renewed_at = ?3 WHERE id = ?1",
                        params![id, next, now_ms()],
                    )
                    .ctx("record a renewed certificate")?;
                }
                Ok(problem)
            })
            .await
    }

    /// A worker connected with its renewed certificate `fingerprint`: it becomes the current one,
    /// and the old one is refused from now on. Returns whether it switched (`false` when
    /// `fingerprint` is not the worker's renewed certificate, or the worker was revoked).
    ///
    /// # Errors
    /// The write failed.
    pub async fn switch_to_renewed(&self, id: &str, fingerprint: &str) -> Result<bool, StoreError> {
        let (id, fp) = (id.to_owned(), fingerprint.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE workers SET cert_fingerprint = next_fingerprint, next_fingerprint = NULL
                     WHERE id = ?1 AND next_fingerprint = ?2 AND revoked = 0",
                    params![id, fp],
                )
                .ctx("switch to a renewed certificate")
                .map(|n| n > 0)
            })
            .await
    }

    /// At controller start nobody is connected yet.
    ///
    /// # Errors
    /// The write failed.
    pub async fn mark_all_workers_offline(&self) -> Result<(), StoreError> {
        self.db
            .write(|c| {
                c.execute("UPDATE workers SET state = ?1 WHERE state <> ?1", [WorkerState::Offline])
                    .ctx("mark workers offline")
                    .map(drop)
            })
            .await
    }

    /// Moves an agent to `worker`, or off any worker with `None`, keeping its task and lease.
    /// Returns whether the agent row exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_worker(&self, id: &str, worker: Option<&str>) -> Result<bool, StoreError> {
        let (id, worker) = (id.to_owned(), worker.map(str::to_owned));
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET worker_id = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, worker, now_ms()],
                )
                .ctx("move an agent to a worker")
                .map(|n| n > 0)
            })
            .await
    }
}

#[cfg(test)]
#[path = "workers_tests.rs"]
pub(crate) mod tests;
