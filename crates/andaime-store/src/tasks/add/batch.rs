//! One batch of new tasks: all of it is checked, then all of it is written.

use super::{BatchOptions, TaskProblem};
use crate::oversight::ReplacementInfo;
use crate::query::query_one;
use crate::tasks::admit::{AdmissionPolicy, admit_batch};
use crate::tasks::claim::refresh_ready;
use crate::tasks::halt::Halt;
use crate::tasks::{NewTask, encode};
use crate::{Sql, StoreError, TaskState, now_ms};
use rusqlite::{Connection, params};
use std::collections::HashMap;

/// A batch to add.
pub(super) struct Batch {
    pub(super) run_id: i64,
    pub(super) tasks: Vec<NewTask>,
    pub(super) options: BatchOptions,
    /// The tasks that it replaces.
    pub(super) replaces: Vec<String>,
    pub(super) admission: Option<AdmissionPolicy>,
}

/// What a new task is written with: its data, encoded, and its outcome.
type Written = (String, Option<String>);

impl Batch {
    /// Checks everything before it writes anything: the batch's savepoint keeps what is written before a
    /// refusal. Returns the new ids.
    pub(super) fn add(&self, c: &Connection) -> Result<Vec<String>, Halt<TaskProblem>> {
        // Checked with the write: a run done a moment ago never gets work again.
        if crate::runs::is_done(c, self.run_id)? {
            return Err(Halt::Refused(TaskProblem::RunDone));
        }
        let first = crate::forget::last_task(c)? + 1;
        let ids: Vec<String> = (0..self.tasks.len()).map(|i| format!("T-{:03}", nth(first, i))).collect();
        let replacement = self.replacement(c)?;
        let resolved = self.resolved_deps(c, &ids, replacement.as_ref())?;
        if let Some(at) = cycle(&ids, &resolved) {
            return Err(Halt::Refused(TaskProblem::Cycle(at)));
        }
        if let Some(adm) = &self.admission
            && let Some(problem) = admit_batch(c, self.run_id, &self.tasks, &ids, &resolved, &self.replaces, adm)?
        {
            return Err(Halt::Refused(problem));
        }
        self.insert_tasks(c, first, &ids, replacement.as_ref())?;
        insert_deps(c, &ids, &resolved)?;
        if !self.replaces.is_empty() {
            crate::oversight::retire_many(c, &self.replaces, &ids)?;
        }
        refresh_ready(c, self.run_id)?;
        self.mark(c, &ids)?;
        Ok(ids)
    }

    /// What the new tasks take over from those that they replace, if they may replace them.
    fn replacement(&self, c: &Connection) -> Result<Option<ReplacementInfo>, Halt<TaskProblem>> {
        let Some(first) = self.replaces.first() else { return Ok(None) };
        if self.tasks.is_empty() {
            let problem = TaskProblem::NotReplaceable(first.clone(), "the batch is empty".into());
            return Err(Halt::Refused(problem));
        }
        let info = crate::oversight::replaceable_many(c, self.run_id, &self.replaces)?;
        info.map(Some).map_err(Halt::Refused)
    }

    /// The ids that each task waits for, where it may name another one of the batch by its key.
    fn resolved_deps(
        &self,
        c: &Connection,
        ids: &[String],
        replacement: Option<&ReplacementInfo>,
    ) -> Result<Vec<Vec<String>>, Halt<TaskProblem>> {
        let keys: HashMap<&str, &str> = self
            .tasks
            .iter()
            .zip(ids)
            .filter(|(t, _)| !t.key.is_empty())
            .map(|(t, id)| (t.key.as_str(), id.as_str()))
            .collect();
        let mut resolved = Vec::with_capacity(self.tasks.len());
        for (t, id) in self.tasks.iter().zip(ids) {
            let mut deps: Vec<String> = Vec::new();
            for d in &t.deps {
                let dep = if let Some(id) = keys.get(d.as_str()) {
                    *id
                } else {
                    self.may_wait_for(c, t, d, replacement)?;
                    d.as_str()
                };
                if dep != id && !deps.iter().any(|known| known == dep) {
                    deps.push(dep.to_owned());
                }
            }
            resolved.push(deps);
        }
        Ok(resolved)
    }

    /// Refused when `dep` is no task of the run that `task` can wait for.
    fn may_wait_for(
        &self,
        c: &Connection,
        task: &NewTask,
        dep: &str,
        replacement: Option<&ReplacementInfo>,
    ) -> Result<(), Halt<TaskProblem>> {
        let sql = "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2";
        let state: Option<TaskState> =
            query_one(c, sql, params![dep, self.run_id], |r| r.get(0), "look up a dependency")?;
        let problem: fn(String, String) -> TaskProblem = match state {
            None => TaskProblem::UnknownDep,
            Some(TaskState::Replaced) => TaskProblem::ReplacedDep,
            Some(_) if replacement.is_some_and(|r| r.below.contains(dep)) => TaskProblem::WaitsOnReplaced,
            Some(_) => return Ok(()),
        };
        Err(Halt::Refused(problem(task.title.clone(), dep.to_owned())))
    }

    fn insert_tasks(
        &self,
        c: &Connection,
        first: i64,
        ids: &[String],
        replacement: Option<&ReplacementInfo>,
    ) -> Result<(), StoreError> {
        let now = now_ms();
        let written = self.written(c, replacement)?;
        for (i, ((t, id), (data, outcome))) in self.tasks.iter().zip(ids).zip(&written).enumerate() {
            let seq = nth(first, i);
            c.execute(
                "INSERT INTO tasks (id, run_id, seq, cluster, title, kind, priority, state, updated_at, data,
                                    outcome)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'waiting', ?8, ?9, ?10)",
                params![id, self.run_id, seq, t.cluster, t.title, t.kind, t.priority, now, data, outcome],
            )
            .ctx("insert a task")?;
        }
        Ok(())
    }

    /// The tasks' data, with their lineage when they replace others. They work on the outcome of those
    /// when they name none.
    fn written(&self, c: &Connection, replacement: Option<&ReplacementInfo>) -> Result<Vec<Written>, StoreError> {
        let outcome = crate::outcomes::outcome_of(c, &self.replaces)?;
        let write = |t: &NewTask| {
            let mut data = t.data.clone();
            data.outcome = data.outcome.or_else(|| outcome.clone());
            if let Some(info) = replacement {
                data.replaces.clone_from(&self.replaces);
                data.lineage_root = Some(info.lineage_root.clone());
                data.reissue_depth = info.reissue_depth;
                data.auto_reissues = data.auto_reissues.max(info.auto_reissues);
                data.repair_pending = false;
            }
            Ok((encode(&data)?, data.outcome))
        };
        self.tasks.iter().map(write).collect()
    }

    /// Keeps the new ids under the batch's marker, if it has one.
    fn mark(&self, c: &Connection, ids: &[String]) -> Result<(), StoreError> {
        let Some(key) = &self.options.marker else { return Ok(()) };
        let value = serde_json::to_string(ids).map_err(|_| StoreError::Encode("task ids"))?;
        c.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .ctx("mark a batch added")
        .map(drop)
    }
}

/// The number of the task at place `i` of a batch that starts with `first`.
fn nth(first: i64, i: usize) -> i64 {
    first + i64::try_from(i).unwrap_or(0)
}

fn insert_deps(c: &Connection, ids: &[String], resolved: &[Vec<String>]) -> Result<(), StoreError> {
    for (id, deps) in ids.iter().zip(resolved) {
        for d in deps {
            c.execute("INSERT INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", params![id, d])
                .ctx("insert a dependency")?;
        }
    }
    Ok(())
}

/// A task on a dependency cycle, if there is one (Kahn's algorithm, without recursion). Tasks
/// that already exist come to depend on new ones only when the batch replaces a task, and then
/// the batch cannot wait on what waits on that task: only the batch can form a cycle.
fn cycle(ids: &[String], deps: &[Vec<String>]) -> Option<String> {
    let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let mut waiting_on = vec![0usize; ids.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); ids.len()];
    for (i, ds) in deps.iter().enumerate() {
        for d in ds {
            if let Some(&j) = index.get(d.as_str()) {
                if let Some(w) = waiting_on.get_mut(i) {
                    *w += 1;
                }
                if let Some(list) = dependents.get_mut(j) {
                    list.push(i);
                }
            }
        }
    }
    let mut free: Vec<usize> = (0..ids.len()).filter(|&i| waiting_on.get(i) == Some(&0)).collect();
    while let Some(j) = free.pop() {
        for &i in dependents.get(j).map(Vec::as_slice).unwrap_or_default() {
            if let Some(w) = waiting_on.get_mut(i) {
                *w -= 1;
                if *w == 0 {
                    free.push(i);
                }
            }
        }
    }
    waiting_on.iter().position(|&w| w > 0).and_then(|i| ids.get(i).cloned())
}
