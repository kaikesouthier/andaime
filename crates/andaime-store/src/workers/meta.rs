//! What the controller keeps of a worker beside its row.
//!
//! Diagnostics, faults, quarantine, version and lifecycle operations are kept as JSON in the
//! `meta` table, keyed by worker. They are additive controller-side records: no schema change
//! is needed and older controller/worker pairs are unaffected.

use crate::query::query_one;
use crate::{Sql, Store, StoreError};
use rusqlite::params;
use serde_json::Value;

impl Store {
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

    /// Removes a worker's fault ledger, so the faults of before a verified repair or an owner
    /// undrain no longer count toward a new quarantine.
    ///
    /// # Errors
    /// The write failed.
    pub async fn clear_worker_faults(&self, worker_id: &str) -> Result<(), StoreError> {
        self.set_worker_meta(worker_id, "faults", None).await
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
}

fn parse_worker_operation(raw: &str) -> Result<Option<(String, Value)>, StoreError> {
    let value: Value = serde_json::from_str(raw).map_err(|_| StoreError::Encode("worker operation"))?;
    let worker = value.get("worker").and_then(Value::as_str).map(str::to_owned);
    let op = value.get("op").cloned();
    Ok(worker.zip(op))
}
