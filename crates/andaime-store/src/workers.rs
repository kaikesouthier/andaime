//! Enrolled workers and what the controller last saw of them.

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

    /// Revokes a worker: its certificate is refused from now on. Returns whether it exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_worker(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE workers SET revoked = 1, state = ?2 WHERE id = ?1", params![id, WorkerState::Offline])
                    .ctx("revoke a worker")
                    .map(|n| n > 0)
            })
            .await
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

    // ---- worker metadata ------------------------------------------------------------------------
    //
    // Diagnostics, faults, quarantine, version and lifecycle operations are kept as JSON in the
    // `meta` table, keyed by worker. They are additive controller-side records: no schema change
    // is needed and older controller/worker pairs are unaffected.

    fn worker_meta_key(worker_id: &str, field: &str) -> String {
        format!("worker.{field}.{worker_id}")
    }

    /// A worker's JSON metadata `field` (for example `faults`, `quarantine`, `doctor`, `version`).
    ///
    /// # Errors
    /// The read failed or the stored value is not JSON.
    pub async fn worker_meta(&self, worker_id: &str, field: &str) -> Result<Option<Value>, StoreError> {
        let key = Self::worker_meta_key(worker_id, field);
        let Some(raw) = self.meta(&key).await? else { return Ok(None) };
        serde_json::from_str(&raw).map(Some).map_err(|_| StoreError::Encode("worker metadata"))
    }

    /// Stores (or with `None` removes) a worker's JSON metadata `field`.
    ///
    /// # Errors
    /// The value cannot be encoded or the write failed.
    pub async fn set_worker_meta(&self, worker_id: &str, field: &str, value: Option<&Value>) -> Result<(), StoreError> {
        let key = Self::worker_meta_key(worker_id, field);
        match value {
            Some(value) => {
                let text = serde_json::to_string(value).map_err(|_| StoreError::Encode("worker metadata"))?;
                self.set_meta(&key, &text).await
            }
            None => {
                self.db
                    .write(move |c| {
                        c.execute("DELETE FROM meta WHERE key = ?1", [key]).ctx("delete worker metadata").map(drop)
                    })
                    .await
            }
        }
    }

    /// Appends one typed fault to a worker's bounded ledger, newest last, and returns the kept
    /// ledger. Read-modify-write runs in one writer transaction so concurrent faults never
    /// overwrite each other.
    ///
    /// # Errors
    /// The read or write failed, or the stored ledger is not a JSON array.
    pub async fn record_worker_fault(
        &self,
        worker_id: &str,
        fault: &Value,
        keep: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let key = Self::worker_meta_key(worker_id, "faults");
        let fault = fault.clone();
        self.db
            .write(move |c| {
                let raw: Option<String> = query_one(
                    c,
                    "SELECT value FROM meta WHERE key = ?1",
                    [&key],
                    |r| r.get(0),
                    "read a worker's faults",
                )?;
                let mut list: Vec<Value> = match raw {
                    Some(raw) => serde_json::from_str(&raw).map_err(|_| StoreError::Encode("worker faults"))?,
                    None => Vec::new(),
                };
                list.push(fault);
                let len = list.len();
                if keep > 0 && len > keep {
                    list.drain(..len - keep);
                }
                let text = serde_json::to_string(&list).map_err(|_| StoreError::Encode("worker faults"))?;
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    params![key, text],
                )
                .ctx("write a worker's faults")?;
                Ok(list)
            })
            .await
    }

    /// A worker's bounded fault ledger, oldest first.
    ///
    /// # Errors
    /// The read failed or the ledger is corrupt.
    pub async fn worker_faults(&self, worker_id: &str) -> Result<Vec<Value>, StoreError> {
        match self.worker_meta(worker_id, "faults").await? {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(list)) => Ok(list),
            Some(_) => Err(StoreError::Encode("worker faults")),
        }
    }

    /// A worker's quarantine record, if any.
    ///
    /// # Errors
    /// The read failed.
    pub async fn worker_quarantine(&self, worker_id: &str) -> Result<Option<Value>, StoreError> {
        self.worker_meta(worker_id, "quarantine").await
    }

    /// Stores or clears a worker's quarantine record.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_worker_quarantine(&self, worker_id: &str, value: Option<&Value>) -> Result<(), StoreError> {
        self.set_worker_meta(worker_id, "quarantine", value).await
    }

    /// Stores the latest doctor report and when it ran.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_worker_doctor(&self, worker_id: &str, at_ms: i64, report: &Value) -> Result<(), StoreError> {
        let stored = serde_json::json!({"at": at_ms, "report": report});
        self.set_worker_meta(worker_id, "doctor", Some(&stored)).await
    }

    /// The latest stored doctor result (`{"at": ..., "report": ...}`), if any.
    ///
    /// # Errors
    /// The read failed.
    pub async fn worker_doctor(&self, worker_id: &str) -> Result<Option<Value>, StoreError> {
        self.worker_meta(worker_id, "doctor").await
    }

    /// Records the version a worker announced when it connected.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_worker_version(&self, worker_id: &str, version: &str) -> Result<(), StoreError> {
        self.set_worker_meta(worker_id, "version", Some(&Value::String(version.to_owned()))).await
    }

    /// The last version a worker announced, if known.
    ///
    /// # Errors
    /// The read failed.
    pub async fn worker_version(&self, worker_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self.worker_meta(worker_id, "version").await?.and_then(|v| v.as_str().map(str::to_owned)))
    }

    /// Stores (inserts or replaces) one durable worker lifecycle operation, keyed by `op.id`.
    ///
    /// # Errors
    /// The operation has no id, or the write failed.
    pub async fn put_worker_operation(&self, worker_id: &str, op: &Value) -> Result<(), StoreError> {
        let id = op
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or(StoreError::Encode("worker operation"))?;
        let key = format!("worker.op.{id}");
        let value = serde_json::json!({"worker": worker_id, "op": op});
        let text = serde_json::to_string(&value).map_err(|_| StoreError::Encode("worker operation"))?;
        self.set_meta(&key, &text).await
    }

    /// Reads one durable worker operation by id with its worker id.
    ///
    /// # Errors
    /// The read failed or the stored value is corrupt.
    pub async fn worker_operation(&self, op_id: &str) -> Result<Option<(String, Value)>, StoreError> {
        let key = format!("worker.op.{op_id}");
        let Some(raw) = self.meta(&key).await? else { return Ok(None) };
        parse_worker_operation(&raw)
    }

    fn worker_operations_from(entries: Vec<(String, String)>) -> Result<Vec<(String, Value)>, StoreError> {
        let mut out = Vec::new();
        for (_, raw) in entries {
            if let Some(entry) = parse_worker_operation(&raw)? {
                out.push(entry);
            }
        }
        out.sort_by_key(|(_, op)| op.get("started_at").and_then(Value::as_i64).unwrap_or(0));
        Ok(out)
    }

    /// Every lifecycle operation of one worker, oldest first.
    ///
    /// # Errors
    /// The read failed or a stored operation is corrupt.
    pub async fn worker_operations(&self, worker_id: &str) -> Result<Vec<(String, Value)>, StoreError> {
        let entries = self.meta_with_prefix("worker.op.").await?;
        let all = Self::worker_operations_from(entries)?;
        Ok(all.into_iter().filter(|(worker, _)| worker == worker_id).collect())
    }

    /// Every pending or running lifecycle operation across workers, oldest first.
    ///
    /// # Errors
    /// The read failed or a stored operation is corrupt.
    pub async fn active_worker_operations(&self) -> Result<Vec<(String, Value)>, StoreError> {
        let entries = self.meta_with_prefix("worker.op.").await?;
        let all = Self::worker_operations_from(entries)?;
        Ok(all
            .into_iter()
            .filter(|(_, op)| matches!(op.get("state").and_then(Value::as_str), Some("pending" | "running")))
            .collect())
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

fn parse_worker_operation(raw: &str) -> Result<Option<(String, Value)>, StoreError> {
    let value: Value = serde_json::from_str(raw).map_err(|_| StoreError::Encode("worker operation"))?;
    let worker = value.get("worker").and_then(Value::as_str).map(str::to_owned);
    let op = value.get("op").cloned();
    Ok(worker.zip(op))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{EnrollOutcome, Enrollment, NewToken, RenewProblem};
    use serde_json::json;
    use std::time::Duration;

    /// Enrolls a worker with fingerprint `fp-<id>` and returns its id.
    pub(crate) async fn enrolled(s: &Store, name: &str) -> String {
        let token = format!("t-{name}");
        let new = NewToken { id: &token, secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
        s.create_token(new).await.unwrap();
        let req =
            Enrollment { token_id: token, secret: "s".into(), name: name.into(), capabilities: json!({"cpus": 4}) };
        match s.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap() {
            EnrollOutcome::Enrolled { worker_id, .. } => worker_id,
            EnrollOutcome::Refused(p) => panic!("refused: {p:?}"),
        }
    }

    #[tokio::test]
    async fn a_worker_session_is_recorded() {
        let (_d, s) = store().await;
        let a = enrolled(&s, "vm-a").await;
        assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Offline);
        s.worker_connected(&a, "10.0.0.5:4000", &json!({"cpus": 8})).await.unwrap();
        s.worker_heartbeat(&a, &json!({"running": 1})).await.unwrap();
        let w = s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap();
        assert_eq!(w.state, WorkerState::Online);
        assert_eq!(w.address.as_deref(), Some("10.0.0.5:4000"));
        assert_eq!((w.capabilities["cpus"].as_i64(), w.load["running"].as_i64()), (Some(8), Some(1)));
        s.set_worker_drain(&a, true).await.unwrap();
        s.set_worker_state(&a, WorkerState::Draining).await.unwrap();
        assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Draining);
        s.set_worker_drain(&a, false).await.unwrap();
        s.set_worker_state(&a, WorkerState::Online).await.unwrap();
        // It finished its last call for the drain, and says so after it was put back to work.
        s.set_worker_state(&a, WorkerState::Drained).await.unwrap();
        assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Online);
        s.mark_all_workers_offline().await.unwrap();
        assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Offline);
        assert!(s.worker("w-99").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_revoked_worker_stays_revoked() {
        let (_d, s) = store().await;
        let a = enrolled(&s, "a").await;
        assert!(!s.worker(&a).await.unwrap().unwrap().revoked);
        assert!(s.revoke_worker(&a).await.unwrap());
        assert!(!s.revoke_worker("w-99").await.unwrap());
        s.worker_connected(&a, "10.0.0.5:4000", &json!({})).await.unwrap();
        assert!(s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap().revoked);
    }

    #[tokio::test]
    async fn a_renewed_certificate_is_accepted_beside_the_old_until_it_is_used() {
        let (_d, s) = store().await;
        let a = enrolled(&s, "a").await;
        let b = enrolled(&s, "b").await;
        assert_eq!(s.worker(&a).await.unwrap().unwrap().renewed_at, None);

        // Only from the current certificate, for the worker it belongs to.
        assert_eq!(s.record_renewal(&a, "fp-w-02", "fp-new").await.unwrap(), Some(RenewProblem::NotCurrent));
        assert_eq!(s.record_renewal("w-99", "fp-w-01", "fp-new").await.unwrap(), Some(RenewProblem::Unknown));
        assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-new").await.unwrap(), None);
        assert!(s.worker(&a).await.unwrap().unwrap().renewed_at.is_some());
        assert_eq!(s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap().id, a);
        assert_eq!(s.worker_by_fingerprint("fp-new").await.unwrap().unwrap().id, a);
        assert_eq!(s.worker_by_fingerprint("fp-w-02").await.unwrap().unwrap().id, b);

        // A renewal it never used is replaced by the next one.
        assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-newer").await.unwrap(), None);
        assert!(s.worker_by_fingerprint("fp-new").await.unwrap().is_none());
        assert!(!s.switch_to_renewed(&a, "fp-new").await.unwrap());

        // Used: it is the current one, and the old one belongs to nobody.
        assert!(s.switch_to_renewed(&a, "fp-newer").await.unwrap());
        assert!(!s.switch_to_renewed(&a, "fp-newer").await.unwrap(), "once");
        assert_eq!(s.worker(&a).await.unwrap().unwrap().cert_fingerprint, "fp-newer");
        assert!(s.worker_by_fingerprint("fp-w-01").await.unwrap().is_none());
        assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-x").await.unwrap(), Some(RenewProblem::NotCurrent));
    }

    #[tokio::test]
    async fn a_revoked_worker_cannot_renew_or_switch() {
        let (_d, s) = store().await;
        let a = enrolled(&s, "a").await;
        assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-new").await.unwrap(), None);
        assert!(s.revoke_worker(&a).await.unwrap());
        assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-newer").await.unwrap(), Some(RenewProblem::Revoked));
        assert!(!s.switch_to_renewed(&a, "fp-new").await.unwrap());
        // Both certificates still lead to the worker, which the hub refuses as revoked.
        assert!(s.worker_by_fingerprint("fp-new").await.unwrap().unwrap().revoked);
        assert!(s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap().revoked);
    }

    #[tokio::test]
    async fn workers_are_listed_in_enrollment_order() {
        let (_d, s) = store().await;
        enrolled(&s, "a").await;
        enrolled(&s, "b").await;
        let ids: Vec<_> = s.list_workers().await.unwrap().into_iter().map(|w| w.id).collect();
        assert_eq!(ids, ["w-01", "w-02"]);
    }

    #[tokio::test]
    async fn a_corrupt_json_column_is_an_error_not_a_null() {
        let (_d, s) = store().await;
        let a = enrolled(&s, "a").await;
        s.db.write(move |c| {
            c.execute("UPDATE workers SET load = 'not json' WHERE id = ?1", [a]).ctx("corrupt").map(drop)
        })
        .await
        .unwrap();
        assert!(s.list_workers().await.is_err());
    }

    #[tokio::test]
    async fn worker_metadata_round_trips_faults_quarantine_doctor_version_and_operations() {
        let (_d, s) = store().await;
        let a = enrolled(&s, "a").await;
        // Faults are appended atomically and bounded, newest kept.
        for i in 0..5 {
            s.record_worker_fault(&a, &json!({"at": i, "code": "git_unreadable", "worker_fault": true}), 3)
                .await
                .unwrap();
        }
        let faults = s.worker_faults(&a).await.unwrap();
        assert_eq!(faults.iter().map(|f| f["at"].as_i64().unwrap()).collect::<Vec<_>>(), [2, 3, 4]);
        assert!(s.worker_faults("w-99").await.unwrap().is_empty());

        s.set_worker_quarantine(&a, Some(&json!({"until_ms": 123, "reason": "two faults"}))).await.unwrap();
        assert_eq!(s.worker_quarantine(&a).await.unwrap().unwrap()["reason"], "two faults");
        s.set_worker_quarantine(&a, None).await.unwrap();
        assert!(s.worker_quarantine(&a).await.unwrap().is_none());

        s.set_worker_doctor(&a, 456, &json!({"problems": ["agents/a/T-1: no usable git directory"]})).await.unwrap();
        let doctor = s.worker_doctor(&a).await.unwrap().unwrap();
        assert_eq!(
            (doctor["at"].as_i64(), doctor["report"]["problems"][0].as_str()),
            (Some(456), Some("agents/a/T-1: no usable git directory"))
        );

        assert!(s.worker_version(&a).await.unwrap().is_none());
        s.set_worker_version(&a, "0.1.0").await.unwrap();
        assert_eq!(s.worker_version(&a).await.unwrap().as_deref(), Some("0.1.0"));

        // Operations persist independently, are listed by worker and only active ones are selectable.
        let op = |id: &str, state: &str, started: i64| json!({"id": id, "state": state, "started_at": started, "kind": "repair"});
        s.put_worker_operation(&a, &op("op_1", "pending", 1)).await.unwrap();
        s.put_worker_operation(&a, &op("op_2", "done", 2)).await.unwrap();
        s.put_worker_operation(&a, &op("op_3", "running", 3)).await.unwrap();
        assert_eq!(s.worker_operations(&a).await.unwrap().len(), 3);
        assert_eq!(s.worker_operation("op_2").await.unwrap().unwrap().1["state"], "done");
        let active: Vec<String> = s
            .active_worker_operations()
            .await
            .unwrap()
            .into_iter()
            .map(|(_, op)| op["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(active, ["op_1", "op_3"]);
        // Replacing an operation keeps one row.
        s.put_worker_operation(&a, &op("op_1", "done", 1)).await.unwrap();
        assert_eq!(s.worker_operations(&a).await.unwrap().len(), 3);
        assert!(s.put_worker_operation(&a, &json!({"state": "done"})).await.is_err());
        s.close().await;
    }

    #[tokio::test]
    async fn moving_an_agent_off_a_worker_keeps_its_task() {
        let (_d, s) = store().await;
        let run_id = s.current_run("demo").await.unwrap().id;
        s.ensure_configured_agent(crate::NewAgent {
            id: "builder-01".into(),
            run_id,
            cluster: "build".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
        // No task row is needed for this metadata update; the row starts with no worker.
        assert!(!s.set_agent_worker("nobody", Some("w-01")).await.unwrap());
        assert!(s.set_agent_worker("builder-01", Some("w-01")).await.unwrap());
        let row = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(row.worker_id.as_deref(), Some("w-01"));
        assert!(s.set_agent_worker("builder-01", None).await.unwrap());
        let row = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(row.worker_id, None);
        assert!(s.set_agent_worker("builder-01", Some("w-02")).await.unwrap());
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-02"));
    }
}
