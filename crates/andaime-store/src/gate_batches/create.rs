//! A new batch: its members are bound to what each of them passed.

mod member;

pub(super) use member::new_member;

use super::{
    BATCH_COLS, BatchBinding, BatchMemberBinding, GateBatchRow, NewGateBatchEntry, batch_from_row, encode, refused_none,
};
use crate::query::query_one;
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::params;

/// Adds a member with the rank and the branch head `(rank, head)` to a batch on `base_sha`.
pub(super) fn insert_member(
    c: &rusqlite::Connection,
    batch_id: i64,
    base_sha: &str,
    (rank, head): &(u32, String),
    bound: &BatchMemberBinding,
) -> Result<(), StoreError> {
    c.execute(
        "INSERT INTO gate_batch_entry
           (batch_id, gate_id, attempt_id, task_id, rank, base_sha, task_head_sha,
            attempt_merged_sha, attempt_tree_sha, task_tests, audits)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            batch_id,
            bound.gate_id,
            bound.attempt_id,
            bound.task_id,
            rank,
            base_sha,
            head,
            bound.attempt_merged_sha,
            bound.attempt_tree_sha,
            bound.task_tests.map(|c| encode(&c, "test counts")).transpose()?,
            bound.audits
        ],
    )
    .ctx("insert a gate batch entry")?;
    Ok(())
}

pub(super) fn progress_key(gate_id: i64) -> String {
    format!("gate_progress.{gate_id}")
}

impl Store {
    /// Creates one batch of ready member attempts in a single transaction. Every member must be a
    /// `ready`, active attempt of an open gate entry whose task is in the gate, and carry its
    /// recorded candidate commit/tree. The main it was checked on may be older than `base_sha`, the
    /// one the batch is built on: the batch checks them together. The batch checkout
    /// directory is `{dir_prefix}{batch_id}.{ulid}`. A refused batch is `Ok(None)`.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_gate_batch(
        &self,
        run_id: i64,
        base_sha: &str,
        plan_fp: &str,
        worker: &str,
        dir_prefix: &str,
        ulid: &str,
        entries: &[NewGateBatchEntry],
    ) -> Result<Option<GateBatchRow>, StoreError> {
        if entries.is_empty() {
            return Ok(None);
        }
        let base_sha = base_sha.to_owned();
        let plan_fp = plan_fp.to_owned();
        let worker = worker.to_owned();
        let dir_prefix = dir_prefix.to_owned();
        let ulid = ulid.to_owned();
        let entries = entries.to_vec();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let mut seen_gates = std::collections::HashSet::new();
                let mut seen_attempts = std::collections::HashSet::new();
                let mut seen_tasks = std::collections::HashSet::new();
                let mut members = Vec::with_capacity(entries.len());
                let mut bound = Vec::with_capacity(entries.len());
                for entry in &entries {
                    if !seen_gates.insert(entry.gate_id)
                        || !seen_attempts.insert(entry.attempt_id)
                        || !seen_tasks.insert(entry.task_id.clone())
                    {
                        return Err(StoreError::Refused("a batch member is repeated"));
                    }
                    let (task_head, member) = new_member(c, run_id, entry)?;
                    members.push((entry.rank, task_head));
                    bound.push(member);
                }
                let binding = BatchBinding {
                    mode: "separate".into(),
                    base_sha: base_sha.clone(),
                    plan_fp: plan_fp.clone(),
                    members: bound.clone(),
                    ..BatchBinding::default()
                };
                let binding = encode(&binding, "batch binding")?;
                c.execute(
                    "INSERT INTO gate_batch
                       (run_id, state, base_sha, plan_fp, worker_id, checkout_dir, branch, prev_branch,
                        branch_pending, step, checks, timings, binding, reason, created_at, started_at)
                     VALUES (?1, 'constructing', ?2, ?3, ?4, '', '', '', 0, 0, '[]', '{}', ?5, '', ?6, ?6)",
                    params![run_id, base_sha, plan_fp, worker, binding, now],
                )
                .ctx("insert a gate batch")?;
                let batch_id = c.last_insert_rowid();
                let checkout_dir = format!("{dir_prefix}{batch_id}.{ulid}");
                c.execute("UPDATE gate_batch SET checkout_dir = ?2 WHERE id = ?1", params![batch_id, checkout_dir])
                    .ctx("name a gate batch checkout")?;
                for (member, bound) in members.iter().zip(&bound) {
                    insert_member(c, batch_id, &base_sha, member, bound)?;
                }
                query_one(
                    c,
                    &format!("SELECT {BATCH_COLS} FROM gate_batch WHERE id = ?1"),
                    [batch_id],
                    batch_from_row,
                    "read a created gate batch",
                )?
                .ok_or(StoreError::Refused("the gate batch was not inserted"))
            })
            .await;
        refused_none(result)
    }
}

#[cfg(test)]
#[path = "create_tests.rs"]
mod tests;
