//! Research that is done and waits to land with others.

use super::{deactivate, held_task};
use crate::lease::{Lease, LeasePolicy};
use crate::query::query_all;
use crate::tasks::refresh_ready;
use crate::{FinishOutcome, LeaseMode, Sql, Store, StoreError, now_ms};
use rusqlite::params;
use serde_json::Value;

impl Store {
    /// Ends `owner`'s work on a research task whose files wait to be landed on main: the task is
    /// in state `gate`, so what depends on it waits for the files, but has no gate entry, which
    /// is what [`Store::research_waiting`] knows it by. `files` are the files it changed. The
    /// same guards as [`Store::finish_task`]: under a policy that makes the task serial, its
    /// changed files are checked against the stored lease inside this transaction, so a
    /// concurrent narrow or release cannot let them land outside it (`StoreError::LeaseOutside`).
    ///
    /// # Errors
    /// The data cannot be encoded, the commit files are outside a serial task's stored lease, or
    /// the write failed.
    pub async fn hold_research(
        &self,
        run_id: i64,
        id: &str,
        owner: &str,
        result: &Value,
        files: &[String],
        policy: LeasePolicy,
    ) -> Result<FinishOutcome, StoreError> {
        let (id, owner, result, files) = (id.to_owned(), owner.to_owned(), result.clone(), files.to_vec());
        self.db
            .write(move |c| {
                let (kind, mut data) = match held_task(c, run_id, &id, &owner)? {
                    Ok(held) => held,
                    Err(refused) => return Ok(refused),
                };
                let now = now_ms();
                data.result = Some(result);
                data.actual_files = files;
                // The same check as `finish_task`, on the stored lease read inside this write.
                let lease = Lease::of_data(&data, &kind, policy);
                if lease.mode == LeaseMode::Serial {
                    let outside: Vec<&str> = data
                        .actual_files
                        .iter()
                        .filter(|file| !Lease::declares_file(&data, &kind, policy, file))
                        .map(String::as_str)
                        .collect();
                    if !outside.is_empty() {
                        return Err(StoreError::LeaseOutside { files: outside.join(", ") });
                    }
                }
                let encoded = serde_json::to_string(&data).map_err(|_| StoreError::Encode("task data"))?;
                c.execute(
                    "UPDATE tasks SET state = 'gate', data = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, encoded, now],
                )
                .ctx("hold a research task for its landing")?;
                Ok(FinishOutcome::Done(Vec::new()))
            })
            .await
    }

    /// The run's research tasks whose files wait to be landed, the longest waiting first, with
    /// when each began to wait.
    ///
    /// # Errors
    /// The read failed.
    pub async fn research_waiting(&self, run_id: i64) -> Result<Vec<(String, i64)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT id, updated_at FROM tasks
                     WHERE run_id = ?1 AND state = 'gate' AND kind = 'research'
                       AND NOT EXISTS (SELECT 1 FROM gate g
                                       WHERE g.task_id = tasks.id AND g.state IN ('queued', 'checking'))
                     ORDER BY updated_at, id",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare waiting research", "list waiting research"),
                )
            })
            .await
    }

    /// Closes a waiting research task whose files are on main now, with `commit` in its result.
    /// Returns the tasks that became ready, or `None` when it no longer waits.
    ///
    /// # Errors
    /// The write failed.
    pub async fn research_landed(
        &self,
        run_id: i64,
        id: &str,
        commit: &str,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let (id, commit) = (id.to_owned(), commit.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'merged', updated_at = ?4,
                             data = json_set(data, '$.result.landed', ?3)
                         WHERE id = ?1 AND run_id = ?2 AND state = 'gate' AND kind = 'research'
                           AND NOT EXISTS (SELECT 1 FROM gate g
                                           WHERE g.task_id = tasks.id AND g.state IN ('queued', 'checking'))",
                        params![id, run_id, commit, now],
                    )
                    .ctx("close a landed research task")?;
                if n == 0 {
                    return Ok(None);
                }
                deactivate(c, &id, now)?;
                refresh_ready(c, run_id).map(Some)
            })
            .await
    }
}

#[cfg(test)]
#[path = "research_tests.rs"]
mod tests;
