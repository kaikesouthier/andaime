//! What an amended task waits for: whether it may, and the write of it.

use super::{AmendProblem, Packet};
use crate::query::{query_one, query_value};
use crate::tasks::halt::Halt;
use crate::{Sql, StoreError, TaskState};
use rusqlite::{Connection, params};

impl Packet {
    /// The dependencies it was `asked` to have, each once, if it may have them all.
    pub(super) fn allowed_deps(&self, c: &Connection, asked: &[String]) -> Result<Vec<String>, Halt<AmendProblem>> {
        let mut deps: Vec<String> = Vec::new();
        for dep in asked.iter().map(|dep| dep.trim()).filter(|dep| !dep.is_empty()) {
            self.may_depend_on(c, dep)?;
            if !deps.iter().any(|existing| existing == dep) {
                deps.push(dep.to_owned());
            }
        }
        Ok(deps)
    }

    /// Refused when `dep` is no open or merged task of the run, or waits for this one itself.
    fn may_depend_on(&self, c: &Connection, dep: &str) -> Result<(), Halt<AmendProblem>> {
        if dep == self.id {
            return Err(Halt::Refused(AmendProblem::Cycle(self.id.clone())));
        }
        let state: Option<TaskState> = query_one(
            c,
            "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
            params![dep, self.run_id],
            |r| r.get(0),
            "look up an amended dependency",
        )?;
        let (task, name) = (self.id.clone(), dep.to_owned());
        match state {
            None => return Err(Halt::Refused(AmendProblem::UnknownDep { task, dep: name })),
            Some(TaskState::Replaced) => return Err(Halt::Refused(AmendProblem::ReplacedDep { task, dep: name })),
            Some(_) => {}
        }
        let cycles: Option<i64> = query_one(
            c,
            "WITH RECURSIVE chain (id) AS (
                 SELECT ?1 UNION SELECT d.depends_on FROM task_deps d JOIN chain ch ON d.task_id = ch.id
             )
             SELECT 1 FROM chain WHERE id = ?2 LIMIT 1",
            params![dep, self.id],
            |r| r.get(0),
            "check an amended dependency for a cycle",
        )?;
        if cycles.is_some() { Err(Halt::Refused(AmendProblem::Cycle(task))) } else { Ok(()) }
    }

    pub(super) fn replace_deps(&self, c: &Connection, deps: &[String]) -> Result<(), StoreError> {
        c.execute("DELETE FROM task_deps WHERE task_id = ?1", [&self.id]).ctx("replace a task's dependencies")?;
        for dep in deps {
            c.execute("INSERT INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", params![self.id, dep])
                .ctx("insert an amended dependency")?;
        }
        Ok(())
    }

    pub(super) fn waits_for_others(&self, c: &Connection) -> Result<bool, StoreError> {
        let open_deps: i64 = query_value(
            c,
            "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.depends_on
             WHERE d.task_id = ?1 AND t.state <> 'merged'",
            [&self.id],
            |r| r.get(0),
            "count open dependencies after an amendment",
        )?;
        Ok(open_deps > 0)
    }
}
