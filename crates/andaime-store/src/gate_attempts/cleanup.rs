//! Folders of ended attempts, and which commits on main are the gate's own.

use super::{ATTEMPT_COLS, GateAttemptRow, attempt_from_row};
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError};
use rusqlite::params;

impl Store {
    /// Marks an attempt's checkout directory cleaned.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_mark_dir_clean(&self, attempt_id: i64) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                c.execute("UPDATE gate_attempt SET dir_clean = 1 WHERE id = ?1", [attempt_id])
                    .ctx("mark an attempt directory clean")
                    .map(drop)
            })
            .await
    }

    /// Terminal attempts of `project` whose checkout directory has not been cleaned, whose end is
    /// at least `ended_before_ms` old, whose worker is in `workers` and whose id is not in
    /// `exclude`, oldest first, at most `limit`. Scoped by project (not run) so terminal attempts
    /// of older runs are drained too, and filtered in SQL so rows on offline, removed, excluded
    /// or cleanup-unsupported workers never take the page from cleaner ones.
    ///
    /// # Errors
    /// The data cannot be encoded, or the read failed or a row is corrupt.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempts_to_clean(
        &self,
        project: &str,
        workers: &[String],
        exclude: &[i64],
        ended_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<GateAttemptRow>, StoreError> {
        let project = project.to_owned();
        let workers = serde_json::to_string(workers).map_err(|_| StoreError::Encode("the cleanup workers"))?;
        let exclude = serde_json::to_string(exclude).map_err(|_| StoreError::Encode("the cleanup exclusions"))?;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS} FROM gate_attempt
                         WHERE run_id IN (SELECT id FROM runs WHERE project = ?1)
                           AND state IN ('merged', 'sent_back', 'held', 'superseded') AND dir_clean = 0
                           AND ended_at IS NOT NULL AND ended_at <= ?2
                           AND worker_id IN (SELECT value FROM json_each(?3))
                           AND id NOT IN (SELECT value FROM json_each(?4))
                         ORDER BY ended_at, id LIMIT ?5"
                    ),
                    params![project, ended_before_ms, workers, exclude, limit],
                    attempt_from_row,
                    ("prepare attempts to clean", "list attempts to clean"),
                )
            })
            .await
    }

    /// Whether `commit` is a main commit this run itself moved main to: an attempt's candidate or
    /// a batch's head in `landing`/`merged`, or the commit its research documents landed with
    /// ([`Store::research_landed`]). A sibling landing, not an external move.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_owned_commit(&self, run_id: i64, commit: &str) -> Result<bool, StoreError> {
        let commit = commit.to_owned();
        self.db
            .read(move |c| {
                let found: i64 = query_one(
                    c,
                    "SELECT EXISTS (
                         SELECT 1 FROM gate_attempt
                         WHERE run_id = ?1 AND merged_sha = ?2 AND state IN ('landing', 'merged')
                         UNION ALL
                         SELECT 1 FROM gate_batch
                         WHERE run_id = ?1 AND head_sha = ?2 AND state IN ('landing', 'merged')
                         UNION ALL
                         SELECT 1 FROM tasks
                         WHERE run_id = ?1 AND state = 'merged' AND kind = 'research'
                           AND json_extract(data, '$.result.landed') = ?2)",
                    params![run_id, commit],
                    |r| r.get(0),
                    "check a gate-owned commit",
                )?
                .unwrap_or(0);
                Ok(found != 0)
            })
            .await
    }
}

#[cfg(test)]
#[path = "cleanup_tests.rs"]
mod tests;
