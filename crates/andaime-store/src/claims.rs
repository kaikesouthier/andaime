//! Generation-tagged lease claims (W1 PR5): the durable record of which task holds which lease
//! right now, checked inside the dispatch transaction and rebuilt/validated on restart.

mod dispatch;
mod research;
mod rows;

use crate::lease::{Lease, LeaseClaim, LeasePolicy, Scope};
use crate::query::{query_all, query_one};
use crate::{FailureClass, FailureInfo, FinishOutcome, LeaseMode, Sql, Store, StoreError, TaskData, TaskState, now_ms};
use rusqlite::{Connection, params};
use serde_json::Value;

/// One persisted claim row of a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimRow {
    pub task_id: String,
    pub run_id: i64,
    pub generation: u32,
    pub agent_id: String,
    pub claim: LeaseClaim,
    pub active: bool,
    pub claimed_at: i64,
    pub released_at: Option<i64>,
}

/// What [`Store::dispatch_task_leased`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DispatchOutcome {
    Claimed,
    /// Agent not idle/free or task not ready/sent_back (today's `false`).
    NotAvailable,
    /// Another active claim hard-conflicts with the incoming lease; nothing was written.
    Conflict {
        holder: String,
    },
}

/// One claim to (re)write during a restart sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimUpsert {
    pub task_id: String,
    pub agent_id: String,
    pub claim: LeaseClaim,
}

/// The text form of an effective lease mode in `task_claims.mode`.
pub(crate) fn mode_str(mode: LeaseMode) -> &'static str {
    match mode {
        LeaseMode::Serial => "serial",
        LeaseMode::Optimistic => "optimistic",
    }
}

fn parse_mode(mode: &str) -> Result<LeaseMode, StoreError> {
    match mode {
        "serial" => Ok(LeaseMode::Serial),
        "optimistic" => Ok(LeaseMode::Optimistic),
        _ => Err(StoreError::Encode("claim mode")),
    }
}

fn encode_scopes(scopes: &[Scope], what: &'static str) -> Result<String, StoreError> {
    serde_json::to_string(scopes).map_err(|_| StoreError::Encode(what))
}

fn decode_scopes(text: &str, what: &'static str) -> Result<Vec<Scope>, StoreError> {
    serde_json::from_str(text).map_err(|_| StoreError::Encode(what))
}

/// Deactivates one task's active claim inside an existing write transaction.
pub(crate) fn deactivate(c: &Connection, task_id: &str, now: i64) -> Result<(), StoreError> {
    c.execute(
        "UPDATE task_claims SET active = 0, released_at = ?2 WHERE task_id = ?1 AND active = 1",
        params![task_id, now],
    )
    .ctx("release a task's claim")
    .map(drop)
}

/// Refreshes the scopes of a task's active claim after a monotonic lease edit, inside the
/// same write transaction. No active row means a no-op. A lease that became read-only (for
/// example a research task that released its last scope under the optimistic policy) has no
/// claim to hold, so its active claim is released instead.
pub(crate) fn refresh_active(
    c: &Connection,
    task_id: &str,
    data: &TaskData,
    kind: &str,
    policy: LeasePolicy,
) -> Result<(), StoreError> {
    let lease = Lease::of_data(data, kind, policy);
    let claim = lease.claim(data.claims);
    if claim.hard.is_empty() && claim.writes.is_empty() {
        return deactivate(c, task_id, now_ms());
    }
    c.execute(
        "UPDATE task_claims SET mode = ?2, hard = ?3, writes = ?4 WHERE task_id = ?1 AND active = 1",
        params![
            task_id,
            mode_str(claim.mode),
            encode_scopes(&claim.hard, "claim hard scopes")?,
            encode_scopes(&claim.writes, "claim write scopes")?
        ],
    )
    .ctx("refresh a task's claim")
    .map(drop)
}

/// The stored kind and data of a task that `owner` runs in this run and may end now: `Err` is the
/// refusal to answer when it is not running under `owner`, or has open helper tasks.
fn held_task(
    c: &Connection,
    run_id: i64,
    id: &str,
    owner: &str,
) -> Result<Result<(String, TaskData), FinishOutcome>, StoreError> {
    let row: Option<(String, String)> = query_one(
        c,
        "SELECT kind, data FROM tasks WHERE id = ?1 AND run_id = ?2 AND owner = ?3 AND state = 'running'",
        params![id, run_id, owner],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "read a task its agent ends",
    )?;
    let Some((kind, raw)) = row else { return Ok(Err(FinishOutcome::NotYours)) };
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
        return Ok(Err(FinishOutcome::ChildrenOpen(open)));
    }
    serde_json::from_str(&raw).map(|data| Ok((kind, data))).map_err(|_| StoreError::Encode("task data"))
}

impl Store {
    /// Takes a task off `owner` and pauses it for the overseer or the planner, with why in its
    /// `last_failure`: the agent found that it cannot be done, or need not be, as it is written.
    /// `result` is the agent's status. The task counts as escalated, so the automatic recovery
    /// of paused tasks does not hand it out again unchanged. The same guards as
    /// [`Store::finish_task`]: `NotYours` and `ChildrenOpen` write nothing.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn hand_back_task(
        &self,
        run_id: i64,
        id: &str,
        owner: &str,
        result: &Value,
        cause: &str,
        reason: &str,
    ) -> Result<FinishOutcome, StoreError> {
        let (id, owner, result) = (id.to_owned(), owner.to_owned(), result.clone());
        let (cause, reason) = (cause.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                let (_, mut data) = match held_task(c, run_id, &id, &owner)? {
                    Ok(held) => held,
                    Err(refused) => return Ok(refused),
                };
                let now = now_ms();
                data.result = Some(result);
                data.last_failure = Some(FailureInfo::now(&cause, &reason, now, None, Some(FailureClass::Unknown)));
                data.paused_at = Some(now);
                data.recovery_escalated = true;
                let encoded = serde_json::to_string(&data).map_err(|_| StoreError::Encode("task data"))?;
                c.execute(
                    "UPDATE tasks SET state = 'paused', owner = NULL, data = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, encoded, now],
                )
                .ctx("hand a task back")?;
                deactivate(c, &id, now)?;
                Ok(FinishOutcome::Done(Vec::new()))
            })
            .await
    }
}

#[cfg(test)]
mod tests;
