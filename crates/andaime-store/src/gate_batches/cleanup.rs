//! Folders of ended batches.

use super::{BATCH_COLS, GateBatchRow, batch_from_row};
use crate::query::query_all;
use crate::{Sql, Store, StoreError};
use rusqlite::params;

impl Store {
    /// Terminal batches of `project` whose checkout directory has not been cleaned, whose end is
    /// at least `ended_before_ms` old, whose worker is in `workers` and whose id is not in
    /// `exclude`, oldest first, at most `limit`. Active batches are never listed.
    ///
    /// # Errors
    /// The data cannot be encoded, or the read failed or a row is corrupt.
    pub async fn gate_batches_to_clean(
        &self,
        project: &str,
        workers: &[String],
        exclude: &[i64],
        ended_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<GateBatchRow>, StoreError> {
        let project = project.to_owned();
        let workers = serde_json::to_string(workers).map_err(|_| StoreError::Encode("the cleanup workers"))?;
        let exclude = serde_json::to_string(exclude).map_err(|_| StoreError::Encode("the cleanup exclusions"))?;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {BATCH_COLS} FROM gate_batch
                         WHERE run_id IN (SELECT id FROM runs WHERE project = ?1)
                           AND state IN ('merged', 'failed', 'superseded') AND dir_clean = 0
                           AND ended_at IS NOT NULL AND ended_at <= ?2
                           AND worker_id IN (SELECT value FROM json_each(?3))
                           AND id NOT IN (SELECT value FROM json_each(?4))
                         ORDER BY ended_at, id LIMIT ?5"
                    ),
                    params![project, ended_before_ms, workers, exclude, limit],
                    batch_from_row,
                    ("prepare batches to clean", "list batches to clean"),
                )
            })
            .await
    }

    /// Marks a batch's checkout directory cleaned.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_mark_dir_clean(&self, batch_id: i64) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                c.execute("UPDATE gate_batch SET dir_clean = 1 WHERE id = ?1", [batch_id])
                    .ctx("mark a batch directory clean")
                    .map(drop)
            })
            .await
    }
}

#[cfg(test)]
#[path = "cleanup_tests.rs"]
mod tests;
