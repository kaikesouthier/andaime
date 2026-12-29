//! Who could run a helper: an agent of its cluster that waits for no helper itself.

use super::request::{Request, refused};
use crate::StoreError;
use crate::query::query_all;
use crate::tasks::add::TaskProblem;
use crate::tasks::halt::Halt;
use rusqlite::{Connection, params};
use std::collections::HashSet;

/// The ids of agents of the run that are blocked at a helper barrier now: they own a running
/// task that has at least one open helper child. Such an agent cannot finish its task until the
/// child closes, so another parent must not count it as a free slot for a new helper.
fn barrier_blocked_agents(c: &Connection, run_id: i64) -> Result<HashSet<String>, StoreError> {
    let ids: Vec<String> = query_all(
        c,
        "SELECT a.id FROM agents a JOIN tasks t ON t.id = a.task_id AND t.run_id = a.run_id
         WHERE a.run_id = ?1 AND a.task_id IS NOT NULL AND t.state = 'running'
           AND EXISTS (SELECT 1 FROM tasks ch
                       WHERE ch.run_id = t.run_id AND json_valid(ch.data)
                         AND json_extract(ch.data, '$.parent') = t.id
                         AND ch.state NOT IN ('merged', 'replaced'))",
        [run_id],
        |r| r.get(0),
        ("prepare barrier-blocked agents", "list barrier-blocked agents"),
    )?;
    Ok(ids.into_iter().collect())
}

impl Request {
    /// A place to run: another non-held agent of the cluster that is not itself blocked at a helper
    /// barrier (P0-02 closes the two-parent / two-helper deadlock).
    pub(super) fn somebody_can_run_it(&self, c: &Connection, cluster: &str) -> Result<(), Halt<TaskProblem>> {
        let agents: Vec<String> = query_all(
            c,
            "SELECT id, state FROM agents
             WHERE run_id = ?1 AND cluster = ?2 AND state NOT IN ('paused', 'stopped')",
            params![self.run_id, cluster],
            |r| r.get(0),
            ("prepare cluster agents for a helper", "list cluster agents"),
        )?;
        let blocked = barrier_blocked_agents(c, self.run_id)?;
        let others: Vec<&String> = agents.iter().filter(|id| **id != self.owner).collect();
        if others.iter().any(|id| !blocked.contains(*id)) {
            return Ok(());
        }
        let why = if others.is_empty() {
            format!("only {}", self.owner)
        } else {
            "the other agents are running parents with open helpers".to_owned()
        };
        Err(refused(format!(
            "cluster `{cluster}` has no other agent available to run a helper ({why}); a helper would wait for you to \
             finish and block your finish"
        )))
    }
}
