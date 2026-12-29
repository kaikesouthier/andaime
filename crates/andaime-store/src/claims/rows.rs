//! The claims as they stand: read, brought in line with the tasks, and let go.

use super::{ClaimRow, ClaimUpsert, deactivate, decode_scopes, encode_scopes, mode_str, parse_mode};
use crate::lease::LeaseClaim;
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::params;

/// A raw active-claim row joined with its task and owner state (for the conflict check).
/// `(task_id, generation, task_state, agent_state, kind, data, data_claims)`.
pub(super) type RawClaim = (String, i64, String, Option<String>, String, String, Option<i64>);

impl Store {
    /// The run's active claims, in task id order.
    ///
    /// # Errors
    /// The read failed or a stored claim is corrupt.
    pub async fn claim_rows(&self, run_id: i64) -> Result<Vec<ClaimRow>, StoreError> {
        self.db
            .read(move |c| {
                type RawRow = (String, i64, i64, String, String, String, String, bool, i64, Option<i64>);
                let rows: Vec<RawRow> = query_all(
                    c,
                    "SELECT task_id, run_id, generation, agent_id, mode, hard, writes, active, claimed_at, released_at
                     FROM task_claims WHERE run_id = ?1 AND active = 1 ORDER BY task_id",
                    [run_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                        ))
                    },
                    ("prepare active claims", "list active claims"),
                )?;
                let mut out = Vec::with_capacity(rows.len());
                for (task_id, run_id, generation, agent_id, mode, hard, writes, active, claimed_at, released_at) in rows
                {
                    let generation = u32::try_from(generation).map_err(|_| StoreError::Encode("claim generation"))?;
                    out.push(ClaimRow {
                        task_id,
                        run_id,
                        generation,
                        agent_id,
                        claim: LeaseClaim {
                            generation,
                            mode: parse_mode(&mode)?,
                            hard: decode_scopes(&hard, "claim hard scopes")?,
                            writes: decode_scopes(&writes, "claim write scopes")?,
                        },
                        active,
                        claimed_at,
                        released_at,
                    });
                }
                Ok(out)
            })
            .await
    }

    /// One transaction: deactivate `release`, then replace the active claims of `upserts` with
    /// their current generation and scopes. An upsert whose active row already matches is left
    /// untouched, so repeating a restart sync is idempotent; a same-generation row is updated in
    /// place rather than colliding with the `(task_id, generation)` primary key.
    ///
    /// # Errors
    /// A claim cannot be encoded, or the write failed.
    pub async fn sync_claims(
        &self,
        run_id: i64,
        upserts: &[ClaimUpsert],
        release: &[String],
    ) -> Result<(), StoreError> {
        let upserts = upserts.to_vec();
        let release = release.to_vec();
        self.db
            .write(move |c| {
                let now = now_ms();
                for task_id in &release {
                    deactivate(c, task_id, now)?;
                }
                for up in &upserts {
                    // A read-only claim (no hard and no write scopes) holds nothing: release any
                    // active row instead of persisting an empty claim.
                    if up.claim.hard.is_empty() && up.claim.writes.is_empty() {
                        deactivate(c, &up.task_id, now)?;
                        continue;
                    }
                    let mode = mode_str(up.claim.mode);
                    let hard = encode_scopes(&up.claim.hard, "claim hard scopes")?;
                    let writes = encode_scopes(&up.claim.writes, "claim write scopes")?;
                    let current: Option<(i64, String, String, String, String)> = query_one(
                        c,
                        "SELECT generation, agent_id, mode, hard, writes FROM task_claims
                         WHERE task_id = ?1 AND active = 1",
                        [&up.task_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                        "read an active claim before syncing",
                    )?;
                    if let Some((generation, agent_id, cur_mode, cur_hard, cur_writes)) = &current
                        && i64::from(up.claim.generation) == *generation
                        && *agent_id == up.agent_id
                        && *cur_mode == mode
                        && *cur_hard == hard
                        && *cur_writes == writes
                    {
                        continue;
                    }
                    deactivate(c, &up.task_id, now)?;
                    c.execute(
                        "INSERT INTO task_claims
                           (task_id, generation, run_id, agent_id, mode, hard, writes, active, claimed_at, released_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, NULL)
                         ON CONFLICT (task_id, generation) DO UPDATE SET
                           run_id = excluded.run_id, agent_id = excluded.agent_id, mode = excluded.mode,
                           hard = excluded.hard, writes = excluded.writes, active = 1, released_at = NULL",
                        params![
                            up.task_id,
                            i64::from(up.claim.generation),
                            run_id,
                            up.agent_id,
                            mode,
                            hard,
                            writes,
                            now
                        ],
                    )
                    .ctx("upsert a task claim")?;
                }
                Ok(())
            })
            .await
    }

    /// Deactivates a task's active claim, if any.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_claim(&self, task_id: &str) -> Result<(), StoreError> {
        let task_id = task_id.to_owned();
        self.db.write(move |c| deactivate(c, &task_id, now_ms())).await
    }
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
