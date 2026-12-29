//! A task is given to an agent, with the claim on what it may write.

use super::rows::RawClaim;
use super::{DispatchOutcome, deactivate, encode_scopes, mode_str};
use crate::agents::state::NEW_WORK;
use crate::lease::{Lease, LeaseClaim, LeasePolicy, hard_conflict};
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskData, TaskState, now_ms};
use rusqlite::{Connection, params};

/// Whether a claimed task occupies its lease now according to the SQL snapshot: in the gate or
/// sent back always (reservations still hold against dispatch until they resume or merge);
/// running unless its owner is paused or stopped (a paused owner's live session is not in SQL
/// and the dispatcher's occupancy snapshot already refuses those picks).
fn lease_occupies(task_state: &str, agent_state: Option<&str>) -> bool {
    match task_state {
        "gate" | "sent_back" => true,
        "running" => !matches!(agent_state, Some("paused" | "stopped")),
        _ => false,
    }
}

/// The active holder whose lease hard-conflicts with `lease`, if any. Claims whose generation
/// does not match the task's stored `data.claims` are stale and ignored. The holder's lease is
/// rebuilt from the stored task row under `policy` rather than trusted from the claim snapshot:
/// lease edits, migration and policy switches update the task row, and a claim row left at old
/// scopes must never act as a stale hard lock (or hide a stored hard lease).
fn conflicting_holder(
    c: &Connection,
    run_id: i64,
    self_id: &str,
    lease: &Lease,
    policy: LeasePolicy,
) -> Result<Option<String>, StoreError> {
    if lease.read_only {
        return Ok(None);
    }
    let rows: Vec<RawClaim> = query_all(
        c,
        "SELECT c.task_id, c.generation, t.state, a.state, t.kind, t.data,
                CASE WHEN json_valid(t.data) THEN COALESCE(json_extract(t.data, '$.claims'), 0) ELSE -1 END
         FROM task_claims c
         JOIN tasks t ON t.id = c.task_id
         LEFT JOIN agents a ON a.id = t.owner
         WHERE c.run_id = ?1 AND c.active = 1 AND c.task_id <> ?2
         ORDER BY c.task_id",
        params![run_id, self_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        ("prepare active claims", "list active claims"),
    )?;
    for (task_id, generation, task_state, agent_state, kind, raw, data_claims) in rows {
        if data_claims != Some(generation) {
            continue;
        }
        if !lease_occupies(&task_state, agent_state.as_deref()) {
            continue;
        }
        let data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
        let holder = Lease::of_data(&data, &kind, policy);
        if hard_conflict(&holder, lease) {
            return Ok(Some(task_id));
        }
    }
    Ok(None)
}

/// A dispatch, within the one write of it all.
struct Dispatch<'a> {
    c: &'a Connection,
    id: &'a str,
    agent: &'a str,
    worker: &'a str,
    policy: LeasePolicy,
    now: i64,
}

/// A task that may be given to an agent now.
struct Waiting {
    run_id: i64,
    kind: String,
    data: TaskData,
}

impl Dispatch<'_> {
    fn run(&self, given: &TaskData) -> Result<DispatchOutcome, StoreError> {
        let Some(mut task) = self.waiting_task()? else { return Ok(DispatchOutcome::NotAvailable) };
        take_over(&mut task.data, given);
        let lease = Lease::of_data(&task.data, &task.kind, self.policy);
        if let Some(holder) = conflicting_holder(self.c, task.run_id, self.id, &lease, self.policy)? {
            return Ok(DispatchOutcome::Conflict { holder });
        }
        if !self.give(&task)? {
            return Ok(DispatchOutcome::NotAvailable);
        }
        deactivate(self.c, self.id, self.now)?;
        // A read-only task (research without `exclusive` under the optimistic policy)
        // holds no lease and writes no active claim; any old one was just released.
        if !lease.read_only {
            self.write_claim(task.run_id, &lease.claim(task.data.claims))?;
        }
        Ok(DispatchOutcome::Claimed)
    }

    fn waiting_task(&self) -> Result<Option<Waiting>, StoreError> {
        let row: Option<(i64, TaskState, String, String)> = query_one(
            self.c,
            "SELECT run_id, state, kind, data FROM tasks WHERE id = ?1",
            [self.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            "read a task before dispatch",
        )?;
        let Some((run_id, state, kind, raw)) = row else { return Ok(None) };
        if !matches!(state, TaskState::Ready | TaskState::SentBack) {
            return Ok(None);
        }
        let data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
        // The planner is changing this task: it may have been held after the dispatcher read it.
        Ok((!data.repair_pending).then_some(Waiting { run_id, kind, data }))
    }

    /// Writes the task to its agent and the agent to its task. False when one of them is not free.
    fn give(&self, task: &Waiting) -> Result<bool, StoreError> {
        let encoded = serde_json::to_string(&task.data).map_err(|_| StoreError::Encode("task data"))?;
        let previous_worker: Option<Option<String>> = query_one(
            self.c,
            "SELECT worker_id FROM agents WHERE id = ?1",
            [self.agent],
            |r| r.get(0),
            "read an agent's worker",
        )?;
        let Some(previous_worker) = previous_worker else { return Ok(false) };
        if !self.occupy_agent(task.run_id)? {
            return Ok(false);
        }
        let claimed = self
            .c
            .execute(
                "UPDATE tasks SET state = 'running', owner = ?2, data = ?3, updated_at = ?4
                 WHERE id = ?1 AND state IN ('ready', 'sent_back')",
                params![self.id, self.agent, encoded, self.now],
            )
            .ctx("claim a task")?;
        if claimed == 0 {
            // The task moved on meanwhile: undo the agent's task in the same write.
            self.free_agent(previous_worker.as_deref())?;
        }
        Ok(claimed != 0)
    }

    fn occupy_agent(&self, run_id: i64) -> Result<bool, StoreError> {
        let given = self
            .c
            .execute(
                &format!(
                    "UPDATE agents SET task_id = ?2, worker_id = COALESCE(?3, worker_id), updated_at = ?4,
                     {NEW_WORK} WHERE id = ?1 AND task_id IS NULL AND state = 'idle' AND run_id = ?5"
                ),
                params![self.agent, self.id, self.worker, self.now, run_id],
            )
            .ctx("give an agent its task")?;
        Ok(given != 0)
    }

    fn free_agent(&self, previous_worker: Option<&str>) -> Result<(), StoreError> {
        self.c
            .execute(
                "UPDATE agents SET task_id = NULL, worker_id = ?3, updated_at = ?4
                 WHERE id = ?1 AND task_id = ?2 AND state = 'idle'",
                params![self.agent, self.id, previous_worker, self.now],
            )
            .ctx("release an agent's task")
            .map(drop)
    }

    fn write_claim(&self, run_id: i64, claim: &LeaseClaim) -> Result<(), StoreError> {
        self.c
            .execute(
                "INSERT INTO task_claims
                   (task_id, generation, run_id, agent_id, mode, hard, writes, active, claimed_at, released_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, NULL)
                 ON CONFLICT (task_id, generation) DO UPDATE SET
                   run_id = excluded.run_id, agent_id = excluded.agent_id, mode = excluded.mode,
                   hard = excluded.hard, writes = excluded.writes, active = 1,
                   claimed_at = excluded.claimed_at, released_at = NULL",
                params![
                    self.id,
                    i64::from(claim.generation),
                    run_id,
                    self.agent,
                    mode_str(claim.mode),
                    encode_scopes(&claim.hard, "claim hard scopes")?,
                    encode_scopes(&claim.writes, "claim write scopes")?,
                    self.now
                ],
            )
            .ctx("write a task claim")
            .map(drop)
    }
}

/// Takes over the fields that the dispatcher owns, and counts the claim.
fn take_over(stored: &mut TaskData, given: &TaskData) {
    if !given.branch.is_empty() {
        stored.branch.clone_from(&given.branch);
    }
    if given.worker.is_some() {
        stored.worker.clone_from(&given.worker);
    }
    stored.claims = stored.claims.saturating_add(1).max(given.claims);
}

impl Store {
    /// Atomic leased dispatch: validates the stored task's current lease and generation, checks
    /// the run's active claims for a hard conflict inside the same write transaction, then gives
    /// the task to the agent and writes the new active claim together.
    ///
    /// Only the dispatcher-owned fields (`branch`, `worker`, `claims`) are taken from `data`;
    /// everything else comes from the stored row, so a lease narrowed or released after the
    /// dispatcher's snapshot is neither overwritten nor bypassed.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn dispatch_task_leased(
        &self,
        id: &str,
        agent: &str,
        worker: &str,
        data: TaskData,
        policy: LeasePolicy,
    ) -> Result<DispatchOutcome, StoreError> {
        let (id, agent, worker) = (id.to_owned(), agent.to_owned(), worker.to_owned());
        self.db
            .write(move |c| Dispatch { c, id: &id, agent: &agent, worker: &worker, policy, now: now_ms() }.run(&data))
            .await
    }

    /// Claims a ready (or sent back) task for `agent` on `worker` and gives the task to the
    /// agent in one write, with its lease claim under the legacy policy. Kept for callers that
    /// only need a yes/no answer; maps `Claimed` to true and `NotAvailable`/`Conflict` to false.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn dispatch_task(&self, id: &str, agent: &str, worker: &str, data: TaskData) -> Result<bool, StoreError> {
        Ok(matches!(
            self.dispatch_task_leased(id, agent, worker, data, LeasePolicy::Legacy).await?,
            DispatchOutcome::Claimed
        ))
    }
}
