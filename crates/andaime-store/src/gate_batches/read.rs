//! Reading batches and their members.

use super::{
    BATCH_COLS, BatchBinding, Constructing, ENTRY_COLS, GateBatchEntryRow, GateBatchRow, NewGateBatchEntry,
    batch_from_row, encode, entry_from_row, refused_none,
};
use crate::query::{query_all, query_one};
use crate::{GateCheck, Sql, Store, StoreError};
use rusqlite::params;

impl Store {
    /// The run's active batches (`constructing`, `checking`, `ready` or `landing`), the oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn active_gate_batches(&self, run_id: i64) -> Result<Vec<GateBatchRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {BATCH_COLS} FROM gate_batch
                         WHERE run_id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')
                         ORDER BY id"
                    ),
                    [run_id],
                    batch_from_row,
                    ("prepare the active gate batches", "read the active gate batches"),
                )
            })
            .await
    }

    /// The first of [`Store::active_gate_batches`].
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn active_gate_batch(&self, run_id: i64) -> Result<Option<GateBatchRow>, StoreError> {
        Ok(self.active_gate_batches(run_id).await?.into_iter().next())
    }

    /// Whom the run's batches since `since` found at fault, and how many tasks they brought to main. A
    /// batch that fails with one member blames that one; with more, others follow that tell.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_batch_faults(&self, run_id: i64, since: i64) -> Result<(u32, u32), StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT COALESCE(SUM(b.state = 'failed' AND (SELECT COUNT(*) FROM gate_batch_entry e
                                                                 WHERE e.batch_id = b.id) = 1), 0),
                            COALESCE(SUM(CASE WHEN b.state = 'merged' THEN b.step ELSE 0 END), 0)
                     FROM gate_batch b
                     WHERE b.run_id = ?1 AND b.state IN ('merged', 'failed') AND b.created_at >= ?2",
                    params![run_id, since],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read whom the last gate batches blamed",
                )
            })
            .await
            .map(Option::unwrap_or_default)
    }

    /// When the run last landed anything after `since`, and why its batches failed after that, the newest
    /// first. Without a landing the first is `None`, and all since `since` count.
    ///
    /// # Errors
    /// The read failed.
    pub async fn failed_since_landing(
        &self,
        run_id: i64,
        since: i64,
    ) -> Result<(Option<i64>, Vec<(i64, String)>), StoreError> {
        self.db
            .read(move |c| {
                let landed: Option<i64> = query_one(
                    c,
                    "SELECT MAX(ended_at) FROM gate_attempt WHERE run_id = ?1 AND state = 'merged' AND ended_at >= ?2",
                    params![run_id, since],
                    |r| r.get(0),
                    "read when a run last landed",
                )?
                .flatten();
                let failed = query_all(
                    c,
                    "SELECT ended_at, reason FROM gate_batch
                     WHERE run_id = ?1 AND state = 'failed' AND ended_at > ?2 ORDER BY id DESC LIMIT 60",
                    params![run_id, landed.unwrap_or(since)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare the read of failed batches", "read why the last batches failed"),
                )?;
                Ok((landed, failed))
            })
            .await
    }

    /// One batch by id.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_batch(&self, id: i64) -> Result<Option<GateBatchRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {BATCH_COLS} FROM gate_batch WHERE id = ?1"),
                    [id],
                    batch_from_row,
                    "read a gate batch",
                )
            })
            .await
    }

    /// Every batch of the run, oldest first (for history and metrics).
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_batches_for_run(&self, run_id: i64) -> Result<Vec<GateBatchRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {BATCH_COLS} FROM gate_batch WHERE run_id = ?1 ORDER BY id"),
                    [run_id],
                    batch_from_row,
                    ("prepare a run's gate batches", "list a run's gate batches"),
                )
            })
            .await
    }

    /// One batch's member entries, in batch rank order.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_batch_entries(&self, batch_id: i64) -> Result<Vec<GateBatchEntryRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {ENTRY_COLS} FROM gate_batch_entry WHERE batch_id = ?1 ORDER BY rank, gate_id"),
                    [batch_id],
                    entry_from_row,
                    ("prepare batch entries", "list batch entries"),
                )
            })
            .await
    }

    /// Stores who may take the place of a member of a constructing batch that is left out.
    ///
    /// # Errors
    /// The binding record cannot be read or encoded, or the write failed.
    pub async fn gate_batch_spares(&self, batch_id: i64, spares: &[NewGateBatchEntry]) -> Result<bool, StoreError> {
        let spares = spares.to_vec();
        let write = self.db.write(move |c| {
            let batch = Constructing::read(c, batch_id)?;
            let binding = BatchBinding { spares, ..batch.binding };
            let binding = encode(&binding, "batch binding")?;
            c.execute("UPDATE gate_batch SET binding = ?2 WHERE id = ?1", params![batch_id, binding])
                .ctx("store the spares of a batch")?;
            Ok(())
        });
        Ok(refused_none(write.await)?.is_some())
    }

    /// Updates the batch's integration checks while it is `checking`.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn gate_batch_checks(&self, batch_id: i64, checks: &[GateCheck]) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET checks = ?2 WHERE id = ?1 AND state = 'checking'",
                        params![batch_id, checks],
                    )
                    .ctx("store batch checks")?;
                Ok(n == 1)
            })
            .await
    }
}
