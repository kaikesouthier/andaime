//! Agents come and go: those the settings name, those added while a run needs more, and their leaving.

use super::workers::OF_THE_PROJECT;
use super::{NewAgent, POOL_RETIRED_REASON};
use crate::query::{query_all, query_one, query_value};
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};

/// The next free `{prefix}-NN` id across every run, starting after the highest numeric suffix
/// of that prefix (`instr` prefix match, so no `LIKE` wildcards) and skipping ids held by any run.
fn next_agent_id(c: &Connection, prefix: &str) -> Result<String, StoreError> {
    let pattern = format!("{prefix}-");
    let ids: Vec<String> = query_all(
        c,
        "SELECT id FROM agents WHERE instr(id, ?1) = 1",
        [pattern.as_str()],
        |r| r.get(0),
        ("prepare agent ids", "read agent ids"),
    )?;
    let mut max = 0u32;
    for id in &ids {
        if let Some(n) = id.strip_prefix(&pattern).and_then(|s| s.parse::<u32>().ok()) {
            max = max.max(n);
        }
    }
    let mut n = max.checked_add(1).ok_or(StoreError::Refused("the agent id space is exhausted"))?;
    loop {
        let id = format!("{prefix}-{n:02}");
        let exists: Option<u32> =
            query_one(c, "SELECT 1 FROM agents WHERE id = ?1", [id.as_str()], |r| r.get(0), "check an agent id")?;
        if exists.is_none() {
            return Ok(id);
        }
        n = n.checked_add(1).ok_or(StoreError::Refused("the agent id space is exhausted"))?;
    }
}

impl Store {
    /// Creates an agent, or moves an existing one of the project into `run_id` (keeping its
    /// sessions). An agent that was busy comes back idle: whatever it held is handed out again.
    ///
    /// The center's agents hold no work, so one that another project left under this name is taken
    /// over: before names said whose they are, every project's overseer was the same row.
    ///
    /// # Errors
    /// The write failed, or the name is that of another project's agent.
    pub async fn upsert_agent(&self, a: NewAgent) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        &format!(
                            "INSERT INTO agents (id, run_id, cluster, role, state, updated_at)
                             VALUES (?1, ?2, ?3, ?4, 'idle', ?5)
                             ON CONFLICT (id) DO UPDATE SET run_id = ?2, cluster = ?3, role = ?4, updated_at = ?5,
                                 state = CASE WHEN run_id = ?2 THEN state ELSE 'idle' END,
                                 task_id = CASE WHEN run_id = ?2 THEN task_id ELSE NULL END
                             WHERE {OF_THE_PROJECT} OR (agents.cluster = 'center' AND ?3 = 'center')"
                        ),
                        params![a.id, a.run_id, a.cluster, a.role, now_ms()],
                    )
                    .ctx("upsert an agent")?;
                if n == 0 {
                    return Err(StoreError::Refused("an agent of another project has that name"));
                }
                Ok(())
            })
            .await
    }

    /// Creates or updates one row of the configured floor (`origin = configured`). A new row is
    /// idle; on conflict the run, cluster and role are updated and the row is promoted to
    /// configured. Moving in from another run clears its task and comes back idle; a pool-retired
    /// extra becomes an active idle base agent. Any other hold and any held task stay as they are.
    /// Returns whether the row is this run's now: the agent of another project is left alone.
    ///
    /// # Errors
    /// The write failed.
    pub async fn ensure_configured_agent(&self, a: NewAgent) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                c.execute(
                    &format!(
                        "INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin)
                     VALUES (?1, ?2, ?3, ?4, 'idle', ?5, 'configured')
                     ON CONFLICT (id) DO UPDATE SET
                         run_id = ?2, cluster = ?3, role = ?4, updated_at = ?5, origin = 'configured',
                         state = CASE
                             WHEN agents.run_id <> ?2 THEN 'idle'
                             WHEN agents.origin = 'extra' AND agents.state = 'stopped'
                                  AND agents.paused_reason = ?6 THEN 'idle'
                             ELSE agents.state END,
                         paused_reason = CASE
                             WHEN agents.run_id <> ?2 THEN ''
                             WHEN agents.origin = 'extra' AND agents.state = 'stopped' AND agents.paused_reason = ?6
                                 THEN ''
                             ELSE agents.paused_reason END,
                         task_id = CASE WHEN agents.run_id <> ?2 THEN NULL ELSE agents.task_id END
                     WHERE {OF_THE_PROJECT}"
                    ),
                    params![a.id, a.run_id, a.cluster, a.role, now_ms(), POOL_RETIRED_REASON],
                )
                .ctx("ensure a configured agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Creates one extra row of the dynamic pool (`origin = extra`) in `run_id`, unless the run
    /// already has `max_extra` extra rows (active and retired both count). The id comes from
    /// [`next_agent_id`], allocated inside the write so it cannot race another creation.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_extra_agent(
        &self,
        run_id: i64,
        cluster: &str,
        role: &str,
        prefix: &str,
        max_extra: u32,
    ) -> Result<Option<String>, StoreError> {
        let (cluster, role, prefix) = (cluster.to_owned(), role.to_owned(), prefix.to_owned());
        self.db
            .write(move |c| {
                let count: u32 = query_value(
                    c,
                    "SELECT COUNT(*) FROM agents WHERE run_id = ?1 AND origin = 'extra'",
                    [run_id],
                    |r| r.get(0),
                    "count the run's extras",
                )?;
                if count >= max_extra {
                    return Ok(None);
                }
                let id = next_agent_id(c, &prefix)?;
                c.execute(
                    "INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin)
                     VALUES (?1, ?2, ?3, ?4, 'idle', ?5, 'extra')",
                    params![id, run_id, cluster, role, now_ms()],
                )
                .ctx("create an extra agent")?;
                Ok(Some(id))
            })
            .await
    }

    /// Creates one owner-created agent (`origin = owner`) in `run_id`; the dynamic pool never
    /// retires it. The id is allocated inside the write, globally unique across runs.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_owner_agent(
        &self,
        run_id: i64,
        cluster: &str,
        role: &str,
        prefix: &str,
    ) -> Result<String, StoreError> {
        let (cluster, role, prefix) = (cluster.to_owned(), role.to_owned(), prefix.to_owned());
        self.db
            .write(move |c| {
                let id = next_agent_id(c, &prefix)?;
                c.execute(
                    "INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin)
                     VALUES (?1, ?2, ?3, ?4, 'idle', ?5, 'owner')",
                    params![id, run_id, cluster, role, now_ms()],
                )
                .ctx("create an owner agent")?;
                Ok(id)
            })
            .await
    }

    /// Re-activates a retired extra into `cluster` and `role`: idle, no hold, no worker, no task,
    /// stored checkout paths cleared. The row, its session counter and its history stay. Returns
    /// whether it was retired and moved.
    ///
    /// # Errors
    /// The write failed.
    pub async fn reactivate_extra_agent(&self, id: &str, cluster: &str, role: &str) -> Result<bool, StoreError> {
        let (id, cluster, role) = (id.to_owned(), cluster.to_owned(), role.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET
                         state = 'idle', paused_reason = '', cluster = ?2, role = ?3,
                         worker_id = NULL, task_id = NULL, updated_at = ?4,
                         data = CASE WHEN json_valid(data) THEN json_remove(data, '$.workspaces') ELSE data END
                     WHERE id = ?1 AND origin = 'extra' AND state = 'stopped'
                       AND paused_reason = ?5 AND task_id IS NULL",
                    params![id, cluster, role, now_ms(), POOL_RETIRED_REASON],
                )
                .ctx("reactivate an extra agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Makes a configured agent an extra: the owner lowered its cluster's number, so it finishes
    /// what it holds and may then retire. [`Self::ensure_configured_agent`] takes it back.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_configured_agent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET origin = 'extra' WHERE id = ?1 AND origin = 'configured' AND cluster <> 'center'",
                    params![id],
                )
                .ctx("release a configured agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Retires an idle, taskless extra (`origin = extra`) with no open latest session: stopped
    /// with [`POOL_RETIRED_REASON`], off its worker, kept in the table. Refuses configured and
    /// owner rows, held or busy rows, rows naming a task, control-cluster (`center`) rows,
    /// open sessions and rows owning a task that is in the gate or came back from it (pinned
    /// until the task moves on).
    ///
    /// # Errors
    /// The write failed.
    pub async fn retire_extra_agent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET
                         state = 'stopped', paused_reason = ?2, doing = '', worker_id = NULL, updated_at = ?3
                     WHERE id = ?1 AND origin = 'extra' AND cluster <> 'center'
                       AND state = 'idle' AND task_id IS NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM tasks t WHERE t.state IN ('sent_back', 'gate') AND t.owner = agents.id
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM agent_sessions s
                           WHERE s.agent_id = agents.id AND s.session = agents.session AND s.ended = ''
                       )",
                    params![id, POOL_RETIRED_REASON, now_ms()],
                )
                .ctx("retire an extra agent")
                .map(|n| n == 1)
            })
            .await
    }
}

#[cfg(test)]
#[path = "create_tests.rs"]
mod tests;
