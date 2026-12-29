//! Reading tasks: all of a run, the open ones, the merged ones, a single one.

use super::{TASK_COLS, TaskRow, task_from_row};
use crate::query::{query_all, query_one};
use crate::{Store, StoreError};
use rusqlite::params;
use std::collections::{HashMap, HashSet};

/// [`Store::merged_tasks`]. The page is picked by id first: a sort over the rows themselves would
/// read every merged task's `data`, megabytes in a long run, to keep a few of them.
const MERGED_TASKS: &str = "SELECT id, run_id, seq, cluster, title, kind, priority, state, owner, updated_at, data
     FROM tasks WHERE id IN (SELECT id FROM tasks WHERE run_id = ?1 AND state = 'merged'
                             ORDER BY updated_at DESC, seq DESC LIMIT ?2 OFFSET ?3)
     ORDER BY updated_at DESC, seq DESC";

impl Store {
    /// The run's tasks with their dependencies, in id order.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn tasks(&self, run_id: i64) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 ORDER BY seq"),
                    [run_id],
                    task_from_row,
                    ("prepare tasks", "list tasks"),
                )?;
                let deps: Vec<(String, String)> = query_all(
                    c,
                    "SELECT d.task_id, d.depends_on FROM task_deps d JOIN tasks t ON t.id = d.task_id WHERE t.run_id = ?1
                     ORDER BY d.depends_on",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare dependencies", "list dependencies"),
                )?;
                let mut by_id: HashMap<String, Vec<String>> = HashMap::new();
                for (t, d) in deps {
                    by_id.entry(t).or_default().push(d);
                }
                for t in &mut tasks {
                    t.deps = by_id.remove(&t.id).unwrap_or_default();
                }
                Ok(tasks)
            })
            .await
    }

    /// The names of the run's tasks that ended (merged or replaced) at `before` or earlier.
    ///
    /// # Errors
    /// The read failed.
    pub async fn tasks_over(&self, run_id: i64, before: i64) -> Result<HashSet<String>, StoreError> {
        let ids: Vec<String> = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT id FROM tasks WHERE run_id = ?1 AND state IN ('merged', 'replaced') AND updated_at <= ?2",
                    params![run_id, before],
                    |r| r.get(0),
                    ("prepare ended tasks", "list ended tasks"),
                )
            })
            .await?;
        Ok(ids.into_iter().collect())
    }

    /// The run's tasks that are still open (neither merged nor replaced), in plan order, with
    /// their dependencies. A long run is nearly all closed tasks, so what runs on a timer or on
    /// each event reads these rather than [`Self::tasks`].
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn open_tasks(&self, run_id: i64) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                // The states named one by one, and `+seq`: SQLite then uses the index on (run_id, state),
                // which skips the closed tasks, and not the one in plan order, which walks them all.
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1
                         AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back') ORDER BY +seq"
                    ),
                    [run_id],
                    task_from_row,
                    ("prepare open tasks", "list open tasks"),
                )?;
                for t in &mut tasks {
                    t.deps = query_all(
                        c,
                        "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                        [&t.id],
                        |r| r.get(0),
                        ("prepare dependencies", "list dependencies"),
                    )?;
                }
                Ok(tasks)
            })
            .await
    }

    /// The run's merged tasks, the last merged first, with their dependencies: `limit` of them
    /// after the first `offset`.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn merged_tasks(&self, run_id: i64, offset: u32, limit: u32) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    MERGED_TASKS,
                    params![run_id, limit, offset],
                    task_from_row,
                    ("prepare merged tasks", "list merged tasks"),
                )?;
                for t in &mut tasks {
                    t.deps = query_all(
                        c,
                        "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                        [&t.id],
                        |r| r.get(0),
                        ("prepare dependencies", "list dependencies"),
                    )?;
                }
                Ok(tasks)
            })
            .await
    }

    /// One task with its dependencies.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn task(&self, id: &str) -> Result<Option<TaskRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                let Some(mut t) = query_one(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1"),
                    [&id],
                    task_from_row,
                    "read a task",
                )?
                else {
                    return Ok(None);
                };
                t.deps = query_all(
                    c,
                    "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                    [&id],
                    |r| r.get(0),
                    ("prepare deps", "read deps"),
                )?;
                Ok(Some(t))
            })
            .await
    }
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
