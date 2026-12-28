//! Generation-tagged lease claims (W1 PR5): the durable record of which task holds which lease
//! right now, checked inside the dispatch transaction and rebuilt/validated on restart.

use crate::lease::{Lease, LeaseClaim, LeasePolicy, Scope, hard_conflict};
use crate::query::{query_all, query_one};
use crate::tasks::refresh_ready;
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

/// A raw active-claim row joined with its task and owner state (for the conflict check).
/// `(task_id, generation, task_state, agent_state, kind, data, data_claims)`.
type RawClaim = (String, i64, String, Option<String>, String, String, Option<i64>);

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

/// The stored data of a task that `owner` runs in this run and may end now: `Err` is the refusal
/// to answer when it is not running under `owner`, or has open helper tasks.
fn held_task(
    c: &Connection,
    run_id: i64,
    id: &str,
    owner: &str,
) -> Result<Result<TaskData, FinishOutcome>, StoreError> {
    let raw: Option<String> = query_one(
        c,
        "SELECT data FROM tasks WHERE id = ?1 AND run_id = ?2 AND owner = ?3 AND state = 'running'",
        params![id, run_id, owner],
        |r| r.get(0),
        "read a task its agent ends",
    )?;
    let Some(raw) = raw else { return Ok(Err(FinishOutcome::NotYours)) };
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
    serde_json::from_str(&raw).map(Ok).map_err(|_| StoreError::Encode("task data"))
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
            .write(move |c| {
                let now = now_ms();
                let Some((run_id, state, kind, raw)) = query_one(
                    c,
                    "SELECT run_id, state, kind, data FROM tasks WHERE id = ?1",
                    [&id],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, TaskState>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                    "read a task before dispatch",
                )?
                else {
                    return Ok(DispatchOutcome::NotAvailable);
                };
                if !matches!(state, TaskState::Ready | TaskState::SentBack) {
                    return Ok(DispatchOutcome::NotAvailable);
                }
                let mut merged: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                // The planner is changing this task: it may have been held after the dispatcher read it.
                if merged.repair_pending {
                    return Ok(DispatchOutcome::NotAvailable);
                }
                if !data.branch.is_empty() {
                    merged.branch.clone_from(&data.branch);
                }
                if data.worker.is_some() {
                    merged.worker.clone_from(&data.worker);
                }
                let generation = merged.claims.saturating_add(1).max(data.claims);
                merged.claims = generation;
                let lease = Lease::of_data(&merged, &kind, policy);
                if let Some(holder) = conflicting_holder(c, run_id, &id, &lease, policy)? {
                    return Ok(DispatchOutcome::Conflict { holder });
                }
                let claim = lease.claim(generation);
                let encoded = serde_json::to_string(&merged).map_err(|_| StoreError::Encode("task data"))?;
                let previous_worker: Option<Option<String>> = query_one(
                    c,
                    "SELECT worker_id FROM agents WHERE id = ?1",
                    [&agent],
                    |r| r.get(0),
                    "read an agent's worker",
                )?;
                let Some(previous_worker) = previous_worker else {
                    return Ok(DispatchOutcome::NotAvailable);
                };
                let given = c
                    .execute(
                        "UPDATE agents SET task_id = ?2, worker_id = COALESCE(?3, worker_id), updated_at = ?4
                         WHERE id = ?1 AND task_id IS NULL AND state = 'idle' AND run_id = ?5",
                        params![agent, id, worker, now, run_id],
                    )
                    .ctx("give an agent its task")?;
                if given == 0 {
                    return Ok(DispatchOutcome::NotAvailable);
                }
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'running', owner = ?2, data = ?3, updated_at = ?4
                         WHERE id = ?1 AND state IN ('ready', 'sent_back')",
                        params![id, agent, encoded, now],
                    )
                    .ctx("claim a task")?;
                if n == 0 {
                    // The task moved on meanwhile: undo the agent's task in the same write.
                    c.execute(
                        "UPDATE agents SET task_id = NULL, worker_id = ?3, updated_at = ?4
                         WHERE id = ?1 AND task_id = ?2 AND state = 'idle'",
                        params![agent, id, previous_worker, now],
                    )
                    .ctx("release an agent's task")?;
                    return Ok(DispatchOutcome::NotAvailable);
                }
                deactivate(c, &id, now)?;
                // A read-only task (research without `exclusive` under the optimistic policy)
                // holds no lease and writes no active claim; any old one was just released.
                if !lease.read_only {
                    c.execute(
                        "INSERT INTO task_claims
                           (task_id, generation, run_id, agent_id, mode, hard, writes, active, claimed_at, released_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, NULL)
                         ON CONFLICT (task_id, generation) DO UPDATE SET
                           run_id = excluded.run_id, agent_id = excluded.agent_id, mode = excluded.mode,
                           hard = excluded.hard, writes = excluded.writes, active = 1,
                           claimed_at = excluded.claimed_at, released_at = NULL",
                        params![
                            id,
                            i64::from(generation),
                            run_id,
                            agent,
                            mode_str(claim.mode),
                            encode_scopes(&claim.hard, "claim hard scopes")?,
                            encode_scopes(&claim.writes, "claim write scopes")?,
                            now
                        ],
                    )
                    .ctx("write a task claim")?;
                }
                Ok(DispatchOutcome::Claimed)
            })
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
                let mut data = match held_task(c, run_id, &id, &owner)? {
                    Ok(data) => data,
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

    /// Ends `owner`'s work on a research task whose files wait to be landed on main: the task is
    /// in state `gate`, so what depends on it waits for the files, but has no gate entry, which
    /// is what [`Store::research_waiting`] knows it by. `files` are the files it changed. The
    /// same guards as [`Store::finish_task`].
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn hold_research(
        &self,
        run_id: i64,
        id: &str,
        owner: &str,
        result: &Value,
        files: &[String],
    ) -> Result<FinishOutcome, StoreError> {
        let (id, owner, result, files) = (id.to_owned(), owner.to_owned(), result.clone(), files.to_vec());
        self.db
            .write(move |c| {
                let mut data = match held_task(c, run_id, &id, &owner)? {
                    Ok(data) => data,
                    Err(refused) => return Ok(refused),
                };
                let now = now_ms();
                data.result = Some(result);
                data.actual_files = files;
                let encoded = serde_json::to_string(&data).map_err(|_| StoreError::Encode("task data"))?;
                c.execute(
                    "UPDATE tasks SET state = 'gate', data = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, encoded, now],
                )
                .ctx("hold a research task for its landing")?;
                Ok(FinishOutcome::Done(Vec::new()))
            })
            .await
    }

    /// The run's research tasks whose files wait to be landed, the longest waiting first, with
    /// when each began to wait.
    ///
    /// # Errors
    /// The read failed.
    pub async fn research_waiting(&self, run_id: i64) -> Result<Vec<(String, i64)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT id, updated_at FROM tasks
                     WHERE run_id = ?1 AND state = 'gate' AND kind = 'research'
                       AND NOT EXISTS (SELECT 1 FROM gate g
                                       WHERE g.task_id = tasks.id AND g.state IN ('queued', 'checking'))
                     ORDER BY updated_at, id",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare waiting research", "list waiting research"),
                )
            })
            .await
    }

    /// Closes a waiting research task whose files are on main now, with `commit` in its result.
    /// Returns the tasks that became ready, or `None` when it no longer waits.
    ///
    /// # Errors
    /// The write failed.
    pub async fn research_landed(
        &self,
        run_id: i64,
        id: &str,
        commit: &str,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let (id, commit) = (id.to_owned(), commit.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'merged', updated_at = ?4,
                             data = json_set(data, '$.result.landed', ?3)
                         WHERE id = ?1 AND run_id = ?2 AND state = 'gate' AND kind = 'research'
                           AND NOT EXISTS (SELECT 1 FROM gate g
                                           WHERE g.task_id = tasks.id AND g.state IN ('queued', 'checking'))",
                        params![id, run_id, commit, now],
                    )
                    .ctx("close a landed research task")?;
                if n == 0 {
                    return Ok(None);
                }
                deactivate(c, &id, now)?;
                refresh_ready(c, run_id).map(Some)
            })
            .await
    }

    /// The run's active claims, in task id order.
    ///
    /// # Errors
    /// The read failed or a stored claim is corrupt.
    pub async fn claim_rows(&self, run_id: i64) -> Result<Vec<ClaimRow>, StoreError> {
        self.db
            .read(move |c| {
                type RawRow = (String, i64, i64, String, String, String, String, bool, i64, Option<i64>);
                let rows: Vec<RawRow> = query_all(
                    c,
                    "SELECT task_id, run_id, generation, agent_id, mode, hard, writes, active, claimed_at, released_at
                     FROM task_claims WHERE run_id = ?1 AND active = 1 ORDER BY task_id",
                    [run_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                        ))
                    },
                    ("prepare active claims", "list active claims"),
                )?;
                let mut out = Vec::with_capacity(rows.len());
                for (task_id, run_id, generation, agent_id, mode, hard, writes, active, claimed_at, released_at) in rows
                {
                    let generation = u32::try_from(generation).map_err(|_| StoreError::Encode("claim generation"))?;
                    out.push(ClaimRow {
                        task_id,
                        run_id,
                        generation,
                        agent_id,
                        claim: LeaseClaim {
                            generation,
                            mode: parse_mode(&mode)?,
                            hard: decode_scopes(&hard, "claim hard scopes")?,
                            writes: decode_scopes(&writes, "claim write scopes")?,
                        },
                        active,
                        claimed_at,
                        released_at,
                    });
                }
                Ok(out)
            })
            .await
    }

    /// One transaction: deactivate `release`, then replace the active claims of `upserts` with
    /// their current generation and scopes. An upsert whose active row already matches is left
    /// untouched, so repeating a restart sync is idempotent; a same-generation row is updated in
    /// place rather than colliding with the `(task_id, generation)` primary key.
    ///
    /// # Errors
    /// A claim cannot be encoded, or the write failed.
    pub async fn sync_claims(
        &self,
        run_id: i64,
        upserts: &[ClaimUpsert],
        release: &[String],
    ) -> Result<(), StoreError> {
        let upserts = upserts.to_vec();
        let release = release.to_vec();
        self.db
            .write(move |c| {
                let now = now_ms();
                for task_id in &release {
                    deactivate(c, task_id, now)?;
                }
                for up in &upserts {
                    // A read-only claim (no hard and no write scopes) holds nothing: release any
                    // active row instead of persisting an empty claim.
                    if up.claim.hard.is_empty() && up.claim.writes.is_empty() {
                        deactivate(c, &up.task_id, now)?;
                        continue;
                    }
                    let mode = mode_str(up.claim.mode);
                    let hard = encode_scopes(&up.claim.hard, "claim hard scopes")?;
                    let writes = encode_scopes(&up.claim.writes, "claim write scopes")?;
                    let current: Option<(i64, String, String, String, String)> = query_one(
                        c,
                        "SELECT generation, agent_id, mode, hard, writes FROM task_claims
                         WHERE task_id = ?1 AND active = 1",
                        [&up.task_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                        "read an active claim before syncing",
                    )?;
                    if let Some((generation, agent_id, cur_mode, cur_hard, cur_writes)) = &current
                        && i64::from(up.claim.generation) == *generation
                        && *agent_id == up.agent_id
                        && *cur_mode == mode
                        && *cur_hard == hard
                        && *cur_writes == writes
                    {
                        continue;
                    }
                    deactivate(c, &up.task_id, now)?;
                    c.execute(
                        "INSERT INTO task_claims
                           (task_id, generation, run_id, agent_id, mode, hard, writes, active, claimed_at, released_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, NULL)
                         ON CONFLICT (task_id, generation) DO UPDATE SET
                           run_id = excluded.run_id, agent_id = excluded.agent_id, mode = excluded.mode,
                           hard = excluded.hard, writes = excluded.writes, active = 1, released_at = NULL",
                        params![
                            up.task_id,
                            i64::from(up.claim.generation),
                            run_id,
                            up.agent_id,
                            mode,
                            hard,
                            writes,
                            now
                        ],
                    )
                    .ctx("upsert a task claim")?;
                }
                Ok(())
            })
            .await
    }

    /// Deactivates a task's active claim, if any.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_claim(&self, task_id: &str) -> Result<(), StoreError> {
        let task_id = task_id.to_owned();
        self.db.write(move |c| deactivate(c, &task_id, now_ms())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{
        AttemptCarry, AttemptEnd, AttemptTimings, GateCheck, LeasePatch, LeaseRelease, NewAgent, NewTask, TestCounts,
    };

    fn new_task(key: &str, kind: &str, files: &[&str]) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("task {key}"),
            kind: kind.into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                ..TaskData::default()
            },
        }
    }

    async fn add_agent(s: &Store, run: i64, id: &str) {
        s.upsert_agent(NewAgent { id: id.into(), run_id: run, cluster: "build".into(), role: "builder".into() })
            .await
            .unwrap();
    }

    fn dispatch_data(claims: u32) -> TaskData {
        TaskData { branch: "task/T-001".into(), worker: Some("w-1".into()), claims, ..TaskData::default() }
    }

    #[tokio::test]
    async fn concurrent_dispatch_cannot_double_claim_or_double_claim_a_serial_lease() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        s.add_tasks(run, vec![new_task("a", "build", &["src/**"]), new_task("b", "build", &["src/a.rs"])])
            .await
            .unwrap()
            .unwrap();

        // Two racing dispatches for the same task: one claim only.
        let (one, two) = tokio::join!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy),
            s.dispatch_task_leased("T-001", "builder-02", "w-1", dispatch_data(1), LeasePolicy::Legacy),
        );
        let outcomes = [one.unwrap(), two.unwrap()];
        assert_eq!(outcomes.iter().filter(|o| **o == DispatchOutcome::Claimed).count(), 1, "{outcomes:?}");
        assert_eq!(outcomes.iter().filter(|o| **o == DispatchOutcome::NotAvailable).count(), 1, "{outcomes:?}");
        // T-001 is running; T-002 overlaps it and conflicts whichever idle agent tries it.
        let holder = if outcomes[0] == DispatchOutcome::Claimed { "builder-01" } else { "builder-02" };
        let other = if holder == "builder-01" { "builder-02" } else { "builder-01" };
        let out = s.dispatch_task_leased("T-002", other, "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap();
        assert_eq!(out, DispatchOutcome::Conflict { holder: "T-001".into() });
        let loser = s.task("T-002").await.unwrap().unwrap();
        assert_eq!((loser.state, loser.owner.as_deref()), (TaskState::Ready, None));
        let agent = s.agent(other).await.unwrap().unwrap();
        assert_eq!((agent.state, agent.task_id.as_deref()), (crate::AgentState::Idle, None));
        let claims = s.claim_rows(run).await.unwrap();
        assert_eq!(claims.len(), 1, "{claims:?}");
        assert_eq!((claims[0].task_id.as_str(), claims[0].agent_id.as_str()), ("T-001", holder));

        // Two overlapping serial tasks, two idle agents, at once: one claimed, one conflicted.
        let run2 = s.current_run("q").await.unwrap().id;
        add_agent(&s, run2, "q_builder-01").await;
        add_agent(&s, run2, "q_builder-02").await;
        s.add_tasks(run2, vec![new_task("c", "build", &["docs/**"]), new_task("d", "build", &["docs/a.md"])])
            .await
            .unwrap()
            .unwrap();
        let ids = ["T-003", "T-004"];
        let (a, b) = tokio::join!(
            s.dispatch_task_leased(ids[0], "q_builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy),
            s.dispatch_task_leased(ids[1], "q_builder-02", "w-1", dispatch_data(1), LeasePolicy::Legacy),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!([&a, &b].iter().filter(|o| ***o == DispatchOutcome::Claimed).count(), 1, "{a:?} {b:?}");
        assert!(
            matches!((&a, &b), (DispatchOutcome::Claimed, DispatchOutcome::Conflict { holder })
                if holder == "T-003")
                || matches!((&a, &b), (DispatchOutcome::Conflict { holder }, DispatchOutcome::Claimed)
                    if holder == "T-004"),
            "{a:?} {b:?}"
        );
        let rows = s.claim_rows(run2).await.unwrap();
        assert_eq!(rows.len(), 1, "the conflict wrote no claim: {rows:?}");
        let loser_id = if a == DispatchOutcome::Claimed { ids[1] } else { ids[0] };
        assert_eq!(s.task(loser_id).await.unwrap().unwrap().state, TaskState::Ready);
    }

    #[tokio::test]
    async fn dispatch_conflict_leaves_no_orphan_claim_or_agent_change() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        s.add_tasks(run, vec![new_task("a", "build", &["src/**"]), new_task("b", "build", &["src/a.rs"])])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        let before = s.claim_rows(run).await.unwrap();
        let out =
            s.dispatch_task_leased("T-002", "builder-02", "w-2", dispatch_data(1), LeasePolicy::Legacy).await.unwrap();
        assert_eq!(out, DispatchOutcome::Conflict { holder: "T-001".into() });
        assert_eq!(s.claim_rows(run).await.unwrap(), before, "claims unchanged");
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Ready);
        let agent = s.agent("builder-02").await.unwrap().unwrap();
        assert_eq!(
            (agent.state, agent.task_id, agent.worker_id),
            (crate::AgentState::Idle, None, None),
            "the agent was never touched"
        );
    }

    #[tokio::test]
    async fn a_task_held_for_repair_is_not_claimed() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        s.add_tasks(run, vec![new_task("a", "build", &["src/**"])]).await.unwrap().unwrap();
        // The dispatcher read the task before the planner held it.
        assert!(s.set_task_repair_pending("T-001", true).await.unwrap());
        let claim = || s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy);
        assert_eq!(claim().await.unwrap(), DispatchOutcome::NotAvailable);
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Ready);
        assert_eq!(s.agent("builder-01").await.unwrap().unwrap().task_id, None);
        assert!(s.set_task_repair_pending("T-001", false).await.unwrap());
        assert_eq!(claim().await.unwrap(), DispatchOutcome::Claimed);
    }

    #[tokio::test]
    async fn a_task_handed_back_waits_for_a_decision_and_is_not_requeued() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        let mut task = new_task("a", "build", &["src/**"]);
        task.data.done_test = "python3 -m unittest tests.test_a".into();
        s.add_tasks(run, vec![task]).await.unwrap().unwrap();
        assert!(s.dispatch_task("T-001", "builder-01", "w-1", dispatch_data(1)).await.unwrap());
        let status = serde_json::json!({"summary": "s"});
        let back = |owner: &'static str| s.hand_back_task(run, "T-001", owner, &status, "blocked", "no such module");
        assert_eq!(back("builder-02").await.unwrap(), FinishOutcome::NotYours);
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Running);
        assert_eq!(back("builder-01").await.unwrap(), FinishOutcome::Done(Vec::new()));
        let row = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((row.state, row.owner.as_deref()), (TaskState::Paused, None));
        let failure = row.data.last_failure.unwrap();
        assert_eq!((failure.cause.as_str(), failure.reason.as_str()), ("blocked", "no such module"));
        assert_eq!(row.data.result, Some(status.clone()));
        assert!(s.claim_rows(run).await.unwrap().is_empty(), "its lease is free");
        let limits = crate::RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 1 };
        let actions = s.recover_paused_tasks(run, &limits, now_ms() + 3_600_000, LeasePolicy::Legacy).await.unwrap();
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(back("builder-01").await.unwrap(), FinishOutcome::NotYours, "only once");
    }

    #[tokio::test]
    async fn research_waits_for_its_landing_without_a_gate_entry() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        for agent in ["researcher-01", "researcher-02"] {
            add_agent(&s, run, agent).await;
        }
        let mut after = new_task("c", "build", &["src/**"]);
        after.deps = vec!["a".into()];
        s.add_tasks(
            run,
            vec![new_task("a", "research", &["docs/a.md"]), new_task("b", "research", &["docs/b.md"]), after],
        )
        .await
        .unwrap()
        .unwrap();
        let status = serde_json::json!({"summary": "s"});
        let files = vec!["docs/a.md".to_owned()];
        assert!(s.dispatch_task("T-001", "researcher-01", "w-1", dispatch_data(1)).await.unwrap());
        assert!(s.dispatch_task("T-002", "researcher-02", "w-1", dispatch_data(1)).await.unwrap());
        let other = s.hold_research(run, "T-001", "researcher-02", &status, &files).await.unwrap();
        assert_eq!(other, FinishOutcome::NotYours);
        for (task, agent) in [("T-001", "researcher-01"), ("T-002", "researcher-02")] {
            let held = s.hold_research(run, task, agent, &status, &files).await.unwrap();
            assert_eq!(held, FinishOutcome::Done(Vec::new()));
        }
        let row = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((row.state, row.data.actual_files), (TaskState::Gate, files.clone()));
        assert!(s.gate_rows(run, 10).await.unwrap().is_empty());
        assert_eq!(s.task("T-003").await.unwrap().unwrap().state, TaskState::Waiting, "it needs the files");

        // One that goes through the gate after all no longer waits for a landing.
        s.gate_enter(run, "T-002").await.unwrap();
        let waiting: Vec<String> = s.research_waiting(run).await.unwrap().into_iter().map(|(id, _)| id).collect();
        assert_eq!(waiting, ["T-001"]);
        assert_eq!(s.research_landed(run, "T-002", "c0ffee").await.unwrap(), None);

        assert_eq!(s.research_landed(run, "T-001", "c0ffee").await.unwrap(), Some(vec!["T-003".to_owned()]));
        let row = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(row.state, TaskState::Merged);
        assert_eq!(row.data.result.unwrap()["landed"], "c0ffee");
        assert!(s.research_waiting(run).await.unwrap().is_empty());
        assert_eq!(s.research_landed(run, "T-001", "c0ffee").await.unwrap(), None);
    }

    #[tokio::test]
    async fn stale_generation_claims_are_ignored_and_sync_replaces_them() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        s.add_tasks(run, vec![new_task("a", "build", &["src/**"]), new_task("b", "build", &["docs/**"])])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        assert_eq!(s.claim_rows(run).await.unwrap()[0].generation, 1);
        // The task moved to generation 2 while the claim row still says 1: it is stale.
        s.db.write(move |c| {
            c.execute("UPDATE tasks SET data = json_set(data, '$.claims', 2) WHERE id = 'T-001'", [])
                .ctx("bump claims")
                .map(drop)
        })
        .await
        .unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-002", "builder-02", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed,
            "the stale claim does not conflict"
        );

        // sync_claims rewrites T-001 at its stored generation 2, even though generation 1's row exists.
        let task = s.task("T-001").await.unwrap().unwrap();
        let lease = Lease::of_task(&task, LeasePolicy::Legacy);
        let up = ClaimUpsert {
            task_id: "T-001".into(),
            agent_id: "builder-01".into(),
            claim: lease.claim(task.data.claims),
        };
        s.sync_claims(run, std::slice::from_ref(&up), &[]).await.unwrap();
        s.sync_claims(run, std::slice::from_ref(&up), &[]).await.unwrap();
        let rows = s.claim_rows(run).await.unwrap();
        let t1 = rows.iter().find(|r| r.task_id == "T-001").unwrap();
        assert_eq!((t1.generation, t1.agent_id.as_str()), (2, "builder-01"));
        assert_eq!(rows.iter().filter(|r| r.task_id == "T-001").count(), 1, "only one active claim per task");
        let raw: i64 =
            s.db.read(move |c| {
                crate::query::query_value(
                    c,
                    "SELECT COUNT(*) FROM task_claims WHERE task_id = 'T-001' AND active = 0 AND generation = 1",
                    [],
                    |r| r.get(0),
                    "count inactive claims",
                )
            })
            .await
            .unwrap();
        assert_eq!(raw, 1, "the old generation row is deactivated, not deleted");

        // Reassign then dispatch writes generation N+1 and leaves the old row inactive.
        s.set_task_state("T-001", TaskState::Ready, Some(None)).await.unwrap();
        assert!(s.claim_rows(run).await.unwrap().iter().all(|r| r.task_id != "T-001"), "reassign releases the claim");
        s.set_agent_work("builder-01", None, None).await.unwrap();
        let out =
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(0), LeasePolicy::Legacy).await.unwrap();
        assert_eq!(out, DispatchOutcome::Claimed);
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(t.data.claims, 3, "generation follows the stored claim count");
        let claims = s.claim_rows(run).await.unwrap();
        let t1 = claims.iter().find(|r| r.task_id == "T-001").unwrap();
        assert_eq!(t1.generation, 3);
        let active_old: i64 =
            s.db.read(move |c| {
                crate::query::query_value(
                    c,
                    "SELECT COUNT(*) FROM task_claims WHERE task_id = 'T-001' AND active = 0",
                    [],
                    |r| r.get(0),
                    "count inactive claims",
                )
            })
            .await
            .unwrap();
        assert_eq!(active_old, 2, "generations 1 and 2 are inactive");
    }

    #[tokio::test]
    async fn dispatch_validates_the_stored_lease_and_writes_the_claim_from_it() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        s.add_tasks(run, vec![new_task("a", "build", &["docs/b.md"]), new_task("b", "build", &["docs/**"])])
            .await
            .unwrap()
            .unwrap();
        // T-002's dispatcher snapshot still says docs/** but the stored lease was narrowed to
        // docs/a.md, which does not overlap T-001's docs/b.md.
        s.narrow_lease(
            run,
            "T-002",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        let stale = TaskData {
            branch: "task/T-002".into(),
            worker: Some("w-1".into()),
            claims: 1,
            files: vec!["docs/**".into()],
            ..TaskData::default()
        };
        assert_eq!(
            s.dispatch_task_leased("T-002", "builder-02", "w-1", stale, LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed,
            "the stored narrowed lease decides, not the stale snapshot"
        );
        let t2 = s.task("T-002").await.unwrap().unwrap();
        assert_eq!((t2.data.files.clone(), t2.data.lease_rev), (vec!["docs/a.md".to_owned()], 1));
        let claims = s.claim_rows(run).await.unwrap();
        let c2 = claims.iter().find(|r| r.task_id == "T-002").unwrap();
        let writes: Vec<String> = c2.claim.writes.iter().map(|s| s.raw().to_owned()).collect();
        assert_eq!(writes, ["docs/a.md"], "the claim carries the stored lease");
    }

    async fn claim_and_finish(s: &Store, run: i64, task: &str, agent: &str) -> i64 {
        let data = dispatch_data(1);
        assert_eq!(
            s.dispatch_task_leased(task, agent, "w-1", data.clone(), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        let mut done = s.task(task).await.unwrap().unwrap().data;
        done.branch = format!("task/{task}");
        let out = s.finish_task(run, task, agent, &done, crate::FinishTo::Gate, LeasePolicy::Legacy).await.unwrap();
        assert!(matches!(out, crate::FinishOutcome::Done(_)));
        s.set_agent_work(agent, None, None).await.unwrap();
        s.gate_rows(run, 10).await.unwrap().into_iter().find(|g| g.task_id == task).unwrap().id
    }

    async fn is_active(s: &Store, run: i64, task: &str) -> bool {
        s.claim_rows(run).await.unwrap().iter().any(|r| r.task_id == task)
    }

    async fn claim_gate_attempt(s: &Store, gate: i64, slot: u32, task: &str) -> crate::GateAttemptRow {
        let dir = format!("gate-attempts/p/{gate}.{slot}.a");
        let branch = format!("gate/{task}.{gate}.{slot}.a");
        let no = s.gate_attempt_next_no(gate).await.unwrap();
        s.claim_gate_attempt(gate, no, slot, "w-1", &dir, &branch, "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn claims_live_from_dispatch_through_finish_gate_and_the_legacy_terminal_transitions() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        s.add_tasks(
            run,
            vec![
                new_task("a", "build", &["src/**"]),
                new_task("b", "build", &["docs/**"]),
                new_task("c", "build", &["tests/**"]),
            ],
        )
        .await
        .unwrap()
        .unwrap();

        // finish_task(Gate) keeps the claim; gate_merged deactivates it.
        let gate = claim_and_finish(&s, run, "T-001", "builder-01").await;
        assert!(is_active(&s, run, "T-001").await, "the gate holds the lease");
        let t = s.task("T-001").await.unwrap().unwrap();
        s.gate_merged(gate, "T-001", &[], "commit", &t.data, None, None).await.unwrap();
        assert!(!is_active(&s, run, "T-001").await, "merged releases the claim");

        // gate_sent_back keeps it; gate_held (paused) deactivates it.
        let gate = claim_and_finish(&s, run, "T-002", "builder-02").await;
        let t = s.task("T-002").await.unwrap().unwrap();
        s.gate_sent_back(gate, "T-002", &[], "fix it", &t.data).await.unwrap();
        assert!(is_active(&s, run, "T-002").await, "sent back still holds the lease");
        s.gate_held(gate, "T-002", None, "held for the overseer", &t.data).await.unwrap();
        assert!(!is_active(&s, run, "T-002").await, "a held task releases its claim");

        // set_task_state(Ready) (reassign) deactivates; release_task and release_unheld_tasks do too.
        assert_eq!(
            s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        assert!(is_active(&s, run, "T-003").await);
        s.set_task_state("T-003", TaskState::Ready, Some(None)).await.unwrap();
        assert!(!is_active(&s, run, "T-003").await, "reassign releases the claim");
        s.set_agent_work("builder-01", None, None).await.unwrap();

        assert_eq!(
            s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        assert!(s.release_task("T-003", "builder-01").await.unwrap());
        assert!(!is_active(&s, run, "T-003").await, "release_task releases the claim");
        s.set_agent_work("builder-01", None, None).await.unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        let data = s.task("T-003").await.unwrap().unwrap().data;
        assert!(s.park_agent("builder-01", "T-003", None, "paused").await.unwrap());
        assert!(!is_active(&s, run, "T-003").await, "park_agent releases the claim");
        assert!(data.files.len() == 1, "the task data stays");
        s.set_agent_hold("builder-01", crate::AgentState::Idle, "").await.unwrap();

        // release_unheld_tasks deactivates the claim of a running task no agent holds.
        assert_eq!(
            s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        s.set_agent_work("builder-01", None, None).await.unwrap();
        let released = s.release_unheld_tasks(run).await.unwrap();
        assert!(released.contains(&"T-003".to_owned()));
        assert!(!is_active(&s, run, "T-003").await, "release_unheld_tasks releases the claim");

        // set_task_data deactivates because it can rewrite lease fields.
        assert_eq!(
            s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        let data = s.task("T-003").await.unwrap().unwrap().data;
        s.set_task_data("T-003", &data).await.unwrap();
        assert!(!is_active(&s, run, "T-003").await, "set_task_data releases the claim");

        // retire (split/replace) deactivates a stuck task's claim.
        s.set_task_state("T-003", TaskState::Paused, None).await.unwrap();
        let row = s.task("T-003").await.unwrap().unwrap();
        let lease = Lease::of_task(&row, LeasePolicy::Legacy);
        s.sync_claims(
            run,
            &[ClaimUpsert {
                task_id: "T-003".into(),
                agent_id: "builder-01".into(),
                claim: lease.claim(row.data.claims),
            }],
            &[],
        )
        .await
        .unwrap();
        assert!(is_active(&s, run, "T-003").await);
        let added = s
            .add_tasks_with(
                run,
                vec![new_task("piece", "build", &["tests/**"])],
                crate::BatchOptions { replaces: Some("T-003".into()), marker: None },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(added, ["T-004"]);
        assert!(!is_active(&s, run, "T-003").await, "retire releases the claim");
    }

    #[tokio::test]
    async fn strict_gate_attempt_transitions_deactivate_or_keep_the_claim() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        s.add_tasks(
            run,
            vec![
                new_task("a", "build", &["src/**"]),
                new_task("b", "build", &["docs/**"]),
                new_task("c", "build", &["tests/**"]),
                new_task("d", "build", &["lib/**"]),
            ],
        )
        .await
        .unwrap()
        .unwrap();

        // Strict merged deactivates.
        let gate = claim_and_finish(&s, run, "T-001", "builder-01").await;
        let attempt = claim_gate_attempt(&s, gate, 0, "T-001").await;
        let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
        assert!(
            s.attempt_ready(
                attempt.id,
                &checks,
                Some(TestCounts { passed: 1, failed: 0 }),
                None,
                None,
                &AttemptTimings::default()
            )
            .await
            .unwrap()
        );
        assert!(is_active(&s, run, "T-001").await);
        assert!(
            s.gate_attempt_merged(attempt.id, gate, "T-001", &checks, "commit", &TaskData::default(), None, None)
                .await
                .unwrap()
                .is_some()
        );
        assert!(!is_active(&s, run, "T-001").await, "strict merged releases the claim");

        // Strict unmerged to SentBack keeps it, then Held deactivates it.
        let gate = claim_and_finish(&s, run, "T-002", "builder-01").await;
        let attempt = claim_gate_attempt(&s, gate, 0, "T-002").await;
        assert!(
            s.gate_attempt_unmerged(
                attempt.id,
                gate,
                "T-002",
                AttemptEnd::SentBack,
                None,
                "conflict",
                "merge conflict",
                &TaskData::default()
            )
            .await
            .unwrap()
        );
        assert!(is_active(&s, run, "T-002").await, "sent back holds the gate reservation");
        let gate = s.gate_enter(run, "T-002").await.unwrap();
        let attempt = claim_gate_attempt(&s, gate, 1, "T-002").await;
        assert!(
            s.gate_attempt_unmerged(
                attempt.id,
                gate,
                "T-002",
                AttemptEnd::Held,
                None,
                "max_send_backs",
                "held",
                &TaskData::default()
            )
            .await
            .unwrap()
        );
        assert!(!is_active(&s, run, "T-002").await, "held releases the claim");

        // gate_hold_entry deactivates.
        let gate = claim_and_finish(&s, run, "T-003", "builder-01").await;
        assert!(gate > 0);
        assert!(is_active(&s, run, "T-003").await);
        assert!(s.gate_hold_entry(gate, "T-003", "too many failures", &TaskData::default()).await.unwrap());
        assert!(!is_active(&s, run, "T-003").await, "gate_hold_entry releases the claim");

        // gate_attempt_legacy_merged deactivates.
        let gate = claim_and_finish(&s, run, "T-004", "builder-01").await;
        assert!(is_active(&s, run, "T-004").await);
        assert!(
            s.gate_attempt_legacy_merged(
                gate,
                "T-004",
                0,
                "gate/p",
                "gate/T-004",
                "commit",
                &[],
                &TaskData::default(),
                None,
                None
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(!is_active(&s, run, "T-004").await, "legacy recovered merge releases the claim");
    }

    #[tokio::test]
    async fn narrow_and_release_lease_refresh_the_active_claim() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        s.add_tasks(run, vec![new_task("a", "build", &["docs/**", "src/**"])]).await.unwrap().unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        s.narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
        let rows = s.claim_rows(run).await.unwrap();
        let writes: Vec<String> = rows[0].claim.writes.iter().map(|s| s.raw().to_owned()).collect();
        assert_eq!(writes, ["docs/a.md"], "the claim follows the narrowed lease");
        let hard: Vec<String> = rows[0].claim.hard.iter().map(|s| s.raw().to_owned()).collect();
        assert_eq!(hard, ["docs/a.md"]);

        let refused = s
            .release_lease(
                run,
                "T-001",
                1,
                &LeaseRelease { files: vec!["docs/a.md".into()], ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(refused, crate::LeaseProblem::WouldWiden);
        let rows = s.claim_rows(run).await.unwrap();
        assert_eq!(rows[0].claim.hard.len(), 1, "the refused release changed nothing");
    }

    #[tokio::test]
    async fn optimistic_overlaps_dispatch_together_while_serial_and_exclusive_still_conflict() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        for i in 1..=5 {
            add_agent(&s, run, &format!("builder-{i:02}")).await;
        }
        let mut t1 = new_task("a", "build", &["docs/**"]);
        t1.data.lease_mode = LeaseMode::Optimistic;
        let mut t2 = new_task("b", "build", &["docs/a.md"]);
        t2.data.lease_mode = LeaseMode::Optimistic;
        let serial = new_task("s", "build", &["docs/a.md"]);
        let mut ex1 = new_task("e1", "build", &["src/a.rs"]);
        ex1.data.lease_mode = LeaseMode::Optimistic;
        ex1.data.exclusive = vec!["resource:db".into()];
        let mut ex2 = new_task("e2", "build", &["src/b.rs"]);
        ex2.data.lease_mode = LeaseMode::Optimistic;
        ex2.data.exclusive = vec!["resource:db".into()];
        s.add_tasks(run, vec![t1, t2, serial, ex1, ex2]).await.unwrap().unwrap();

        // Soft write overlap never blocks dispatch of another optimistic writer.
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed
        );
        assert_eq!(
            s.dispatch_task_leased("T-002", "builder-02", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed,
            "optimistic write overlap is merge risk, not a hard conflict"
        );
        // A serial row overlapping an optimistic writer is a hard conflict (both directions).
        assert_eq!(
            s.dispatch_task_leased("T-003", "builder-03", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Conflict { holder: "T-001".into() }
        );
        // Exclusive resources serialize regardless of disjoint files and optimistic mode.
        assert_eq!(
            s.dispatch_task_leased("T-004", "builder-04", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed
        );
        assert_eq!(
            s.dispatch_task_leased("T-005", "builder-05", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Conflict { holder: "T-004".into() }
        );

        // Legacy is the kill switch: the same optimistic rows serialize.
        let legacy_run = s.new_run("legacy").await.unwrap().id;
        add_agent(&s, legacy_run, "builder-11").await;
        add_agent(&s, legacy_run, "builder-12").await;
        let mut a = new_task("la", "build", &["src/**"]);
        a.data.lease_mode = LeaseMode::Optimistic;
        let mut b = new_task("lb", "build", &["src/a.rs"]);
        b.data.lease_mode = LeaseMode::Optimistic;
        let ids = s.add_tasks(legacy_run, vec![a, b]).await.unwrap().unwrap();
        assert_eq!(
            s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        assert_eq!(
            s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Conflict { holder: ids[0].clone() }
        );
    }

    #[tokio::test]
    async fn optimistic_research_files_are_advisory_and_hold_no_claim_but_legacy_keeps_hard_lease() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        let ids = s
            .add_tasks(run, vec![new_task("r", "research", &["docs/**"]), new_task("b", "build", &["docs/a.md"])])
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            s.dispatch_task_leased(&ids[0], "builder-01", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed
        );
        assert!(!is_active(&s, run, &ids[0]).await, "read-only research holds no active claim");
        assert_eq!(
            s.dispatch_task_leased(&ids[1], "builder-02", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed,
            "a research task's files are advisory under the optimistic policy"
        );

        // Legacy keeps research with explicit files as a serial hard lease.
        let legacy_run = s.new_run("legacy").await.unwrap().id;
        add_agent(&s, legacy_run, "builder-11").await;
        add_agent(&s, legacy_run, "builder-12").await;
        let ids = s
            .add_tasks(
                legacy_run,
                vec![new_task("r2", "research", &["docs/**"]), new_task("b2", "build", &["docs/a.md"])],
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        assert!(is_active(&s, legacy_run, &ids[0]).await);
        assert_eq!(
            s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Conflict { holder: ids[0].clone() }
        );
    }

    #[tokio::test]
    async fn claim_conflicts_follow_the_stored_lease_not_stale_claim_scopes() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        add_agent(&s, run, "builder-02").await;
        let mut opt = new_task("a", "build", &["docs/**"]);
        opt.data.lease_mode = LeaseMode::Optimistic;
        let mut writer = new_task("b", "build", &["docs/a.md"]);
        writer.data.lease_mode = LeaseMode::Optimistic;
        let ids = s.add_tasks(run, vec![opt, writer]).await.unwrap().unwrap();
        assert_eq!(
            s.dispatch_task_leased(&ids[0], "builder-01", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed
        );
        // Simulate a stale serial claim snapshot (as a migration or missed refresh would leave
        // it): the stored row is optimistic soft intent, so it must not act as a hard lock.
        let task = s.task(&ids[0]).await.unwrap().unwrap();
        let stale = LeaseClaim {
            generation: task.data.claims,
            mode: LeaseMode::Serial,
            hard: vec![Scope::of("docs/**")],
            writes: vec![Scope::of("docs/**")],
        };
        s.sync_claims(
            run,
            &[ClaimUpsert { task_id: ids[0].clone(), agent_id: "builder-01".into(), claim: stale }],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(s.claim_rows(run).await.unwrap()[0].claim.hard.len(), 1, "the stale snapshot is stored");
        assert_eq!(
            s.dispatch_task_leased(&ids[1], "builder-02", "w-1", dispatch_data(1), LeasePolicy::Optimistic)
                .await
                .unwrap(),
            DispatchOutcome::Claimed,
            "the stored optimistic row decides, not the stale claim snapshot"
        );

        // The opposite stale snapshot (optimistic/empty scopes for a stored serial row) cannot
        // hide a hard lease either.
        let run2 = s.new_run("q").await.unwrap().id;
        add_agent(&s, run2, "builder-11").await;
        add_agent(&s, run2, "builder-12").await;
        let ids = s
            .add_tasks(run2, vec![new_task("c", "build", &["src/**"]), new_task("d", "build", &["src/a.rs"])])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        let task = s.task(&ids[0]).await.unwrap().unwrap();
        let stale_soft = LeaseClaim {
            generation: task.data.claims,
            mode: LeaseMode::Optimistic,
            hard: Vec::new(),
            writes: vec![Scope::of("src/**")],
        };
        s.sync_claims(
            run2,
            &[ClaimUpsert { task_id: ids[0].clone(), agent_id: "builder-11".into(), claim: stale_soft }],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Conflict { holder: ids[0].clone() },
            "the stored serial hard lease still blocks"
        );
    }

    #[tokio::test]
    async fn narrowing_a_research_task_to_read_only_releases_its_claim_and_blank_entries_are_refused() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        add_agent(&s, run, "builder-01").await;
        s.add_tasks(run, vec![new_task("r", "research", &["docs/**"])]).await.unwrap().unwrap();
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
            DispatchOutcome::Claimed
        );
        assert!(is_active(&s, run, "T-001").await);
        let blank = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { files: Some(vec!["  ".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(blank, crate::LeaseProblem::InvalidEntry { ref field, .. } if field == "files"), "{blank:?}");
        let change = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { files: Some(Vec::new()), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(change.files.is_empty());
        assert!(!is_active(&s, run, "T-001").await, "the read-only lease releases its active claim");
        assert!(s.claim_rows(run).await.unwrap().is_empty());

        // sync_claims with a read-only claim also releases an active row rather than storing an empty one.
        let task = s.task("T-001").await.unwrap().unwrap();
        let read_only =
            LeaseClaim { generation: task.data.claims, mode: LeaseMode::Serial, hard: Vec::new(), writes: Vec::new() };
        s.sync_claims(
            run,
            &[ClaimUpsert { task_id: "T-001".into(), agent_id: "builder-01".into(), claim: read_only }],
            &[],
        )
        .await
        .unwrap();
        assert!(s.claim_rows(run).await.unwrap().is_empty(), "no empty claim row is stored");
    }
}
