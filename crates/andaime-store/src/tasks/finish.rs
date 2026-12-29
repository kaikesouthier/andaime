//! The end of the work on a task: it goes to the merge gate or is closed.

use super::claim::refresh_ready;
use super::gate::enter_gate;
use super::lease::merge_lease_fields;
use super::{LeaseMode, Preflight, TaskData, encode};
use crate::lease::{Lease, LeasePolicy};
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use rusqlite::params;

/// Where [`Store::finish_task`] put a finished task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    /// Ended; the tasks that became ready (only when finishing to `Merged`).
    Done(Vec<String>),
    /// Not running under this owner (anymore): nothing changed.
    NotYours,
    /// Open helper tasks block the finish; `(id, state)` in sequence order.
    ChildrenOpen(Vec<(String, TaskState)>),
}

/// Where [`Store::finish_task`] puts a finished task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishTo {
    /// A build task: its work waits in the merge gate.
    Gate,
    /// A research task: its notes are its work, done now.
    Merged,
}

impl Store {
    /// Ends `owner`'s work on its running task with `data`, in one transaction: a build task
    /// enters the merge gate (`Done` with no ready tasks), a research task is merged (`Done`
    /// with the tasks that became ready). `NotYours`, and nothing changes, when the task is not
    /// running under `owner` in this run any more. `ChildrenOpen` lists the open helper tasks
    /// blocking the finish; nothing is written then either.
    ///
    /// The stored row's lease fields (`files`, `reads`, `exclusive`, `lease_mode`, `lease_rev`,
    /// `base_sha`) win over the incoming copy, so a lease narrowed or released while the commit
    /// ran is kept. Under a policy that makes the task serial (`Legacy` always, or an
    /// `Optimistic` row under the optimistic policy), its changed files are checked against
    /// that merged lease in the same transaction; files outside it are refused
    /// (`StoreError::LeaseOutside`).
    ///
    /// # Errors
    /// The data cannot be encoded, the commit files are outside a serial task's stored lease, or
    /// the write failed.
    pub async fn finish_task(
        &self,
        run_id: i64,
        id: &str,
        owner: &str,
        data: &TaskData,
        to: FinishTo,
        policy: LeasePolicy,
    ) -> Result<FinishOutcome, StoreError> {
        let (id, owner, mut incoming) = (id.to_owned(), owner.to_owned(), data.clone());
        let state = match to {
            FinishTo::Gate => TaskState::Gate,
            FinishTo::Merged => TaskState::Merged,
        };
        self.db
            .write(move |c| {
                let now = now_ms();
                let Some((actual_owner, actual_state, kind, raw)) = query_one(
                    c,
                    "SELECT owner, state, kind, data FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![id, run_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, TaskState>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                    "read the task being finished",
                )?
                else {
                    return Ok(FinishOutcome::NotYours);
                };
                if actual_owner.as_deref() != Some(owner.as_str()) || actual_state != TaskState::Running {
                    return Ok(FinishOutcome::NotYours);
                }
                // The parent finish barrier: no write while any helper child is open.
                let open: Vec<(String, TaskState)> = query_all(
                    c,
                    "SELECT id, state FROM tasks
                     WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                       AND state NOT IN ('merged', 'replaced')
                     ORDER BY seq",
                    params![run_id, id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare open helper children", "list open helper children"),
                )?;
                if !open.is_empty() {
                    return Ok(FinishOutcome::ChildrenOpen(open));
                }
                let stored: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                merge_lease_fields(&stored, &mut incoming);
                // The effective mode, not the stored `lease_mode` alone: under `Legacy` every
                // row is serial, including an explicit `optimistic` row (the kill switch). The
                // check runs on the merged row inside this write, so a concurrent narrow or
                // release cannot bypass it.
                let lease = Lease::of_data(&incoming, &kind, policy);
                if lease.mode == LeaseMode::Serial {
                    let outside: Vec<&str> = incoming
                        .actual_files
                        .iter()
                        .filter(|file| !Lease::declares_file(&incoming, &kind, policy, file))
                        .map(String::as_str)
                        .collect();
                    if !outside.is_empty() {
                        return Err(StoreError::LeaseOutside { files: outside.join(", ") });
                    }
                }
                let data = encode(&incoming)?;
                let n = c
                    .execute(
                        "UPDATE tasks SET state = ?3, data = ?4, updated_at = ?5
                         WHERE id = ?1 AND owner = ?2 AND state = 'running'",
                        params![id, owner, state, data, now],
                    )
                    .ctx("finish a task")?;
                if n == 0 {
                    return Ok(FinishOutcome::NotYours);
                }
                match to {
                    FinishTo::Gate => {
                        enter_gate(c, run_id, &id, now)?;
                        Ok(FinishOutcome::Done(Vec::new()))
                    }
                    FinishTo::Merged => {
                        crate::claims::deactivate(c, &id, now)?;
                        refresh_ready(c, run_id).map(FinishOutcome::Done)
                    }
                }
            })
            .await
    }

    /// Records a preflight on a task that is still `running` under `owner`, using `json_set` so
    /// concurrent changes to other `TaskData` fields are never overwritten. Returns whether the
    /// row was updated (false when the task moved on or belongs to another owner).
    ///
    /// # Errors
    /// The preflight cannot be encoded, or the write failed.
    pub async fn record_preflight(&self, id: &str, owner: &str, preflight: &Preflight) -> Result<bool, StoreError> {
        let (id, owner) = (id.to_owned(), owner.to_owned());
        let json = serde_json::to_string(preflight).map_err(|_| StoreError::Encode("preflight"))?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE tasks SET data = json_set(data, '$.preflight', json(?2)), updated_at = ?3
                         WHERE id = ?1 AND state = 'running' AND owner = ?4",
                        params![id, json, now_ms(), owner],
                    )
                    .ctx("record a preflight")?;
                Ok(n > 0)
            })
            .await
    }
}

#[cfg(test)]
#[path = "finish_tests.rs"]
mod tests;
