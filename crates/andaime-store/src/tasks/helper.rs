//! Helpers: small tasks that the owner of a task gives away.

mod footprint;
mod place;
mod request;

use super::add::TaskProblem;
use super::halt::answer;
use super::{NewTask, TASK_COLS, TaskRow, task_from_row};
use crate::query::{query_all, query_value};
use crate::{Store, StoreError};
use request::Request;
use rusqlite::params;

/// Caps and switches for helper tasks, also the `[project]` fields of the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperLimits {
    /// `project.helper_tasks` (default false): no tool offered, store refuses.
    pub enabled: bool,
    /// `project.max_children_per_task` (default 3): helper rows ever created for one parent
    /// (replaced rows count).
    pub max_children_per_task: u32,
    /// `project.max_open_children_per_task` (default 2): children of one parent in a state other
    /// than `merged`/`replaced`.
    pub max_open_children_per_task: u32,
    /// `project.max_helper_depth` (default 0): a task may spawn iff `spawn_depth <= max_helper_depth`.
    /// 0 = only top-level tasks spawn (no helper-of-helper); hard cap [`MAX_HELPER_DEPTH`].
    pub max_helper_depth: u8,
    /// `project.max_helper_tasks_per_run` (default 20): helper rows in the run, any state.
    pub max_helper_tasks_per_run: u32,
}

impl Default for HelperLimits {
    fn default() -> Self {
        Self {
            enabled: false,
            max_children_per_task: 3,
            max_open_children_per_task: 2,
            max_helper_depth: 0,
            max_helper_tasks_per_run: 20,
        }
    }
}

/// The hard cap on `max_helper_depth`.
pub const MAX_HELPER_DEPTH: u8 = 4;

/// The run's helper tasks in numbers: every helper row ever created, and how deep they nested.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HelperTotals {
    pub total: u32,
    pub max_depth: u8,
}

impl Store {
    /// The run's helper tasks in numbers, merged and replaced included, from the helper index.
    ///
    /// # Errors
    /// The read failed.
    pub async fn helper_totals(&self, run_id: i64) -> Result<HelperTotals, StoreError> {
        self.db
            .read(move |c| {
                let (total, depth): (u32, i64) = query_value(
                    c,
                    "SELECT COUNT(*), COALESCE(MAX(CAST(json_extract(data, '$.spawn_depth') AS INTEGER)), 0)
                     FROM tasks
                     WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') IS NOT NULL",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "count helper tasks in the run",
                )?;
                let max_depth = u8::try_from(depth.clamp(0, i64::from(u8::MAX))).unwrap_or(0);
                Ok(HelperTotals { total, max_depth })
            })
            .await
    }

    /// `parent`'s helper tasks, in sequence order. Helpers have no dependencies.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn children(&self, run_id: i64, parent: &str) -> Result<Vec<TaskRow>, StoreError> {
        let parent = parent.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS} FROM tasks
                         WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                         ORDER BY seq"
                    ),
                    params![run_id, parent],
                    task_from_row,
                    ("prepare helper children", "list helper children"),
                )
            })
            .await
    }

    /// Adds one helper task for `parent`, which `owner` runs now, in one write transaction:
    /// id, marker, caps, depth, disjoint lease and cluster capacity are all checked with the
    /// insert. Returns the new id, or the id the marker already recorded (replay).
    ///
    /// # Errors
    /// The write failed, or the stored marker is malformed.
    pub async fn add_helper_task(
        &self,
        run_id: i64,
        parent: &str,
        owner: &str,
        task: NewTask,
        limits: HelperLimits,
        marker: &str,
    ) -> Result<Result<String, TaskProblem>, StoreError> {
        let (parent, owner, marker) = (parent.to_owned(), owner.to_owned(), marker.to_owned());
        let request = Request { run_id, parent, owner, task, limits, marker };
        self.db.write(move |c| answer(request.add(c))).await
    }
}

#[cfg(test)]
#[path = "helper_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "helper_lease_tests.rs"]
mod lease_tests;
