//! One request for a helper: what is checked before it is added, and the write itself.

use super::{HelperLimits, MAX_HELPER_DEPTH};
use crate::query::{query_all, query_one, query_value};
use crate::tasks::add::TaskProblem;
use crate::tasks::halt::Halt;
use crate::tasks::{NewTask, TaskData, encode};
use crate::{Sql, StoreError, TaskState, now_ms};
use rusqlite::{Connection, params};

/// The refusal of a helper, in words for the agent that asked for it.
pub(super) fn refused(why: impl Into<String>) -> Halt<TaskProblem> {
    Halt::Refused(TaskProblem::Helper(why.into()))
}

/// A helper that an agent asks for.
pub(super) struct Request {
    pub(super) run_id: i64,
    /// The task it is to help with.
    pub(super) parent: String,
    /// The agent that asks.
    pub(super) owner: String,
    pub(super) task: NewTask,
    pub(super) limits: HelperLimits,
    /// The `meta` key that keeps the new id, for a repeat of the same request.
    pub(super) marker: String,
}

/// The task a helper is for.
pub(super) struct Parent {
    pub(super) id: String,
    pub(super) cluster: String,
    priority: String,
    pub(super) kind: String,
    pub(super) data: TaskData,
}

/// Another task of the run, as far as a new helper has to do with it.
pub(super) struct Other {
    pub(super) id: String,
    pub(super) state: TaskState,
    pub(super) kind: String,
    raw: String,
}

impl Other {
    /// From the columns `id, state, kind, data`.
    pub(super) fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self { id: r.get(0)?, state: r.get(1)?, kind: r.get(2)?, raw: r.get(3)? })
    }

    pub(super) fn data(&self) -> Result<TaskData, StoreError> {
        serde_json::from_str(&self.raw).map_err(|_| StoreError::Encode("task data"))
    }
}

impl Request {
    /// Checks the request against the run as it is now, and adds the helper. Returns its id.
    pub(super) fn add(self, c: &Connection) -> Result<String, Halt<TaskProblem>> {
        // The marker first: a repeat after a crash answers the id already recorded.
        if let Some(id) = self.recorded(c)? {
            return Ok(id);
        }
        if crate::runs::is_done(c, self.run_id)? {
            return Err(Halt::Refused(TaskProblem::RunDone));
        }
        let parent = self.running_parent(c)?;
        self.may_spawn(&parent)?;
        let children = self.children(c)?;
        self.room_for_a_child(&children)?;
        self.room_in_the_run(c)?;
        self.kind_is_allowed()?;
        self.files_are_free(c, &parent, &children)?;
        self.somebody_can_run_it(c, &parent.cluster)?;
        self.insert(c, parent)
    }

    fn recorded(&self, c: &Connection) -> Result<Option<String>, StoreError> {
        let value = query_one(
            c,
            "SELECT value FROM meta WHERE key = ?1",
            [&self.marker],
            |r| r.get::<_, String>(0),
            "read a helper marker",
        )?;
        let Some(value) = value else { return Ok(None) };
        let ids: Vec<String> = serde_json::from_str(&value).map_err(|_| StoreError::Encode("helper marker"))?;
        let id = ids.into_iter().next().filter(|id| !id.is_empty());
        id.map(Some).ok_or(StoreError::Encode("helper marker"))
    }

    /// The parent, which must be running under whoever asks.
    fn running_parent(&self, c: &Connection) -> Result<Parent, Halt<TaskProblem>> {
        let id = &self.parent;
        let row: Option<(String, String, TaskState, Option<String>, String, String)> = query_one(
            c,
            "SELECT cluster, priority, state, owner, kind, data FROM tasks WHERE id = ?1 AND run_id = ?2",
            params![id, self.run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            "read the parent task for a helper",
        )?;
        let Some((cluster, priority, state, owner, kind, raw)) = row else {
            return Err(refused(format!("task {id} is not a task of this run")));
        };
        if state != TaskState::Running || owner.as_deref() != Some(self.owner.as_str()) {
            return Err(refused(format!(
                "task {id} is not running under you; helpers can only be added while you work on it"
            )));
        }
        let data = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
        Ok(Parent { id: id.clone(), cluster, priority, kind, data })
    }

    /// Whether the run has helpers at all, and the parent is no helper too deep to have its own: a
    /// task spawns iff its own depth <= max_helper_depth (hard cap 4).
    fn may_spawn(&self, parent: &Parent) -> Result<(), Halt<TaskProblem>> {
        if !self.limits.enabled {
            return Err(refused("helper tasks are off for this run"));
        }
        let max_depth = self.limits.max_helper_depth.min(MAX_HELPER_DEPTH);
        if parent.data.spawn_depth > max_depth {
            return Err(refused(format!(
                "task {} is a helper at depth {} and cannot spawn helpers (project.max_helper_depth = {})",
                parent.id, parent.data.spawn_depth, self.limits.max_helper_depth
            )));
        }
        Ok(())
    }

    /// The parent's helpers so far, in sequence order.
    fn children(&self, c: &Connection) -> Result<Vec<Other>, StoreError> {
        query_all(
            c,
            "SELECT id, state, kind, data FROM tasks
             WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
             ORDER BY seq",
            params![self.run_id, self.parent],
            Other::from_row,
            ("prepare helper children", "list helper children"),
        )
    }

    fn room_for_a_child(&self, children: &[Other]) -> Result<(), Halt<TaskProblem>> {
        let (parent, limits, total) = (&self.parent, &self.limits, children.len());
        if u32::try_from(total).unwrap_or(u32::MAX) >= limits.max_children_per_task {
            return Err(refused(format!(
                "task {parent} already has {total} helper tasks (project.max_children_per_task = {})",
                limits.max_children_per_task
            )));
        }
        let open: Vec<String> =
            children.iter().filter(|o| o.state.is_open()).map(|o| format!("{} {}", o.id, o.state)).collect();
        if u32::try_from(open.len()).unwrap_or(u32::MAX) >= limits.max_open_children_per_task {
            return Err(refused(format!(
                "task {parent} already has {} open helper tasks ({}) (project.max_open_children_per_task = {})",
                open.len(),
                open.join(", "),
                limits.max_open_children_per_task
            )));
        }
        Ok(())
    }

    /// The run's own budget of helpers. Replaced rows count: every helper row ever created.
    fn room_in_the_run(&self, c: &Connection) -> Result<(), Halt<TaskProblem>> {
        let run_helpers: i64 = query_value(
            c,
            "SELECT COUNT(*) FROM tasks
             WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') IS NOT NULL",
            [self.run_id],
            |r| r.get(0),
            "count helper tasks in the run",
        )?;
        let most = self.limits.max_helper_tasks_per_run;
        if u64::try_from(run_helpers).unwrap_or(u64::MAX) >= u64::from(most) {
            return Err(refused(format!(
                "this run already has {run_helpers} helper tasks (project.max_helper_tasks_per_run = {most})"
            )));
        }
        Ok(())
    }

    /// Kind and done-test rules in the store (defence in depth for anything the tool checks). Helpers
    /// never take a model-supplied done_test, and build helpers stay off until a trusted (allow-listed)
    /// done_test source exists (P0-03).
    fn kind_is_allowed(&self) -> Result<(), Halt<TaskProblem>> {
        let has_test = !self.task.data.done_test.trim().is_empty();
        Err(match self.task.kind.as_str() {
            "research" if has_test => refused("research helper tasks do not take a `done_test`; leave it empty"),
            "research" => return Ok(()),
            "build" if has_test => refused(
                "helpers do not take a model-supplied `done_test`; build helpers stay off until an allow-listed \
                 done_test source exists",
            ),
            "build" => refused("build helper tasks are not enabled yet: no allow-listed done_test source exists"),
            other => refused(format!("the helper's `kind` must be `research` or `build`, not {other:?}")),
        })
    }

    /// Writes the helper with what the store decides: seq, id, cluster, priority, state and the
    /// parent/depth fields. Deps are always empty (the caller's key/deps ignored).
    fn insert(self, c: &Connection, parent: Parent) -> Result<String, Halt<TaskProblem>> {
        let next = crate::forget::last_task(c)? + 1;
        let id = format!("T-{next:03}");
        let priority = match parent.priority.as_str() {
            "path" => "path",
            "improve" => "improve",
            _ => "normal",
        };
        let data = TaskData {
            parent: Some(parent.id),
            spawn_depth: parent.data.spawn_depth.saturating_add(1),
            ..self.task.data
        };
        let encoded = encode(&data)?;
        let now = now_ms();
        c.execute(
            "INSERT INTO tasks (id, run_id, seq, cluster, title, kind, priority, state, updated_at, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'ready', ?8, ?9)",
            params![id, self.run_id, next, parent.cluster, self.task.title, self.task.kind, priority, now, encoded],
        )
        .ctx("insert a helper task")?;
        record(c, &self.marker, &id)?;
        Ok(id)
    }
}

/// Keeps the new id under the marker, in the same write.
fn record(c: &Connection, marker: &str, id: &str) -> Result<(), StoreError> {
    let value = serde_json::to_string(&[id]).map_err(|_| StoreError::Encode("task ids"))?;
    c.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![marker, value],
    )
    .ctx("mark a helper added")
    .map(drop)
}
