//! Helpers: small tasks that the owner of a task gives away.

mod footprint;
mod place;
mod request;

use super::add::TaskProblem;
use super::halt::answer;
use super::{NewTask, TASK_COLS, TaskRow, task_from_row};
use crate::query::query_all;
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

impl Store {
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
