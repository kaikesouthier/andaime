//! Reading tasks: all of a run, the open ones, the merged ones, a single one.

use super::{TASK_COLS, TaskRow, task_from_row};
use crate::query::{query_all, query_one, query_value};
use crate::{Store, StoreError};
use rusqlite::{Connection, params};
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

    /// The names of the project's tasks whose checkouts are no longer needed: tasks that ended
    /// (merged or replaced) at `before` or earlier in any of its runs, and every task of a run
    /// that was ended or done at `before` or earlier. A run never resumes once ended or done.
    ///
    /// # Errors
    /// The read failed.
    pub async fn project_tasks_over(&self, project: &str, before: i64) -> Result<HashSet<String>, StoreError> {
        let project = project.to_owned();
        let ids: Vec<String> = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT t.id FROM tasks t JOIN runs r ON r.id = t.run_id
                     WHERE r.project = ?1
                       AND ((t.state IN ('merged', 'replaced') AND t.updated_at <= ?2)
                         OR (r.ended_at IS NOT NULL AND r.ended_at <= ?2)
                         OR (r.done_at IS NOT NULL AND r.done_at <= ?2))",
                    params![project, before],
                    |r| r.get(0),
                    ("prepare ended tasks of a project", "list ended tasks of a project"),
                )
            })
            .await?;
        Ok(ids.into_iter().collect())
    }

    /// Every task id the project ever had, in any of its runs.
    ///
    /// # Errors
    /// The read failed.
    pub async fn project_task_ids(&self, project: &str) -> Result<HashSet<String>, StoreError> {
        let project = project.to_owned();
        let ids: Vec<String> = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT t.id FROM tasks t JOIN runs r ON r.id = t.run_id WHERE r.project = ?1",
                    [project],
                    |r| r.get(0),
                    ("prepare task ids of a project", "list task ids of a project"),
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
                attach_deps(c, &mut tasks)?;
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
                attach_deps(c, &mut tasks)?;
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

    /// The titles of the tasks named by `ids`, by id. Ids with no task are absent.
    ///
    /// # Errors
    /// The read failed.
    pub async fn task_titles(&self, ids: &[String]) -> Result<HashMap<String, String>, StoreError> {
        let ids = ids.to_vec();
        self.db
            .read(move |c| {
                if ids.is_empty() {
                    return Ok(HashMap::new());
                }
                let json = serde_json::to_string(&ids).map_err(|_| StoreError::Encode("task ids"))?;
                let rows: Vec<(String, String)> = query_all(
                    c,
                    "SELECT id, title FROM tasks WHERE id IN (SELECT value FROM json_each(?1))",
                    [json],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare task titles", "read task titles"),
                )?;
                Ok(rows.into_iter().collect())
            })
            .await
    }

    /// The run's closed research tasks (merged or replaced) last changed at `since` or after, in
    /// plan order, with their dependencies.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn closed_research_tasks_since(&self, run_id: i64, since: i64) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 AND state IN ('merged', 'replaced')
                         AND kind = 'research' AND updated_at >= ?2"
                    ),
                    params![run_id, since],
                    task_from_row,
                    ("prepare closed research tasks", "list closed research tasks"),
                )?;
                tasks.sort_by_key(|t| t.seq);
                attach_deps(c, &mut tasks)?;
                Ok(tasks)
            })
            .await
    }

    /// The run's merged tasks last changed at `since` or after, latest first and ties in plan order,
    /// with their dependencies.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn merged_tasks_since(&self, run_id: i64, since: i64) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 AND state = 'merged' AND updated_at >= ?2"
                    ),
                    params![run_id, since],
                    task_from_row,
                    ("prepare merged tasks since", "list merged tasks since"),
                )?;
                tasks.sort_by_key(|t| (std::cmp::Reverse(t.updated_at), t.seq));
                attach_deps(c, &mut tasks)?;
                Ok(tasks)
            })
            .await
    }

    /// How many tasks of the run wait for `task_id`, any state.
    ///
    /// # Errors
    /// The read failed.
    pub async fn count_task_dependents(&self, run_id: i64, task_id: &str) -> Result<u32, StoreError> {
        let task_id = task_id.to_owned();
        self.db
            .read(move |c| {
                let n: i64 = query_value(
                    c,
                    "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.task_id
                     WHERE t.run_id = ?1 AND d.depends_on = ?2",
                    params![run_id, task_id],
                    |r| r.get(0),
                    "count a task's dependents",
                )?;
                Ok(u32::try_from(n.max(0)).unwrap_or(u32::MAX))
            })
            .await
    }

    /// Whether the run has an open task other than `except_id` that works on `outcome`.
    ///
    /// Reads the outcome from each open task's data, as the callers do, and only the run's open
    /// tasks from the `tasks_by_run` index.
    ///
    /// # Errors
    /// The read failed.
    pub async fn has_other_open_outcome_task(
        &self,
        run_id: i64,
        outcome: &str,
        except_id: &str,
    ) -> Result<bool, StoreError> {
        let (outcome, except_id) = (outcome.to_owned(), except_id.to_owned());
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM tasks WHERE run_id = ?1
                     AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back')
                     AND id <> ?2 AND json_valid(data) AND json_extract(data, '$.outcome') = ?3)",
                    params![run_id, except_id, outcome],
                    |r| r.get(0),
                    "look for another open task of an outcome",
                )
            })
            .await
    }
}

/// Attaches each task's dependencies in ascending order, with one query for all of `tasks`.
fn attach_deps(c: &Connection, tasks: &mut [TaskRow]) -> Result<(), StoreError> {
    if tasks.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    let json = serde_json::to_string(&ids).map_err(|_| StoreError::Encode("task ids"))?;
    let deps: Vec<(String, String)> = query_all(
        c,
        "SELECT task_id, depends_on FROM task_deps WHERE task_id IN (SELECT value FROM json_each(?1))
         ORDER BY task_id, depends_on",
        [json],
        |r| Ok((r.get(0)?, r.get(1)?)),
        ("prepare dependencies", "list dependencies"),
    )?;
    let mut by_id: HashMap<String, Vec<String>> = HashMap::new();
    for (task_id, depends_on) in deps {
        by_id.entry(task_id).or_default().push(depends_on);
    }
    for t in tasks {
        t.deps = by_id.remove(&t.id).unwrap_or_default();
    }
    Ok(())
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
