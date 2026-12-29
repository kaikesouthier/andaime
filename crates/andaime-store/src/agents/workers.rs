//! Which agents work on which worker.

use super::{AGENT_COLS, AgentRow, POOL_RETIRED_REASON, agent_from_row};
use crate::query::{query_all, query_value};
use crate::{Store, StoreError};
use rusqlite::params;
use std::collections::BTreeMap;

/// The agents a worker has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentsOn {
    pub agents: u32,
    /// Those of them that hold a task.
    pub on_a_task: u32,
    /// Those of them that build nothing: the researchers.
    pub light: u32,
    /// Those of the light ones that have something to do: a task, or the pool added them for one.
    pub light_at_work: u32,
}

/// Whether the agent there already, `agents`, is of the same project as run `?2`. An agent of
/// another project is never taken: its work is not this project's to take.
pub(super) const OF_THE_PROJECT: &str = "(SELECT r.project FROM runs r WHERE r.id = agents.run_id)
                              = (SELECT r.project FROM runs r WHERE r.id = ?2)";

impl Store {
    /// The agents of run `run_id` placed on worker `worker`, by id, each with when its latest
    /// session started (`None` before its first).
    ///
    /// # Errors
    /// The read failed.
    pub async fn agents_on_worker(
        &self,
        run_id: i64,
        worker: &str,
    ) -> Result<Vec<(AgentRow, Option<i64>)>, StoreError> {
        let worker = worker.to_owned();
        self.db
            .read(move |c| {
                let cols = AGENT_COLS.split(", ").map(|col| format!("a.{col}")).collect::<Vec<_>>().join(", ");
                query_all(
                    c,
                    &format!(
                        "SELECT {cols}, s.started_at FROM agents a
                         LEFT JOIN agent_sessions s ON s.agent_id = a.id AND s.session = a.session
                         WHERE a.run_id = ?1 AND a.worker_id = ?2 ORDER BY a.id"
                    ),
                    params![run_id, worker],
                    |r| Ok((agent_from_row(r)?, r.get::<_, Option<i64>>(14)?)),
                    ("prepare a worker's agents", "read a worker's agents"),
                )
            })
            .await
    }

    /// Non-control, non-retired agents of those of `runs` that are not done: the potential stream
    /// users of the controller's worker providers, for the dynamic pool's ceiling. Control rows
    /// (`cluster = 'center'`) are excluded.
    ///
    /// # Errors
    /// The read failed.
    pub async fn active_worker_agents(&self, runs: &[i64]) -> Result<u32, StoreError> {
        let runs = serde_json::to_string(runs).map_err(|_| StoreError::Encode("the runs"))?;
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*) FROM agents a JOIN runs r ON r.id = a.run_id
                     WHERE a.run_id IN (SELECT value FROM json_each(?2)) AND r.done_at IS NULL
                       AND a.cluster <> 'center'
                       AND NOT (a.origin = 'extra' AND a.state = 'stopped' AND a.paused_reason = ?1)",
                    params![POOL_RETIRED_REASON, runs],
                    |r| r.get(0),
                    "count active worker agents",
                )
            })
            .await
    }

    /// Those of [`Self::active_worker_agents`] that have something to do: a task, or the pool added
    /// them for one. An agent without a task asks no model.
    ///
    /// # Errors
    /// The read failed.
    pub async fn agents_at_work(&self, runs: &[i64]) -> Result<u32, StoreError> {
        let runs = serde_json::to_string(runs).map_err(|_| StoreError::Encode("the runs"))?;
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*) FROM agents a JOIN runs r ON r.id = a.run_id
                     WHERE a.run_id IN (SELECT value FROM json_each(?2)) AND r.done_at IS NULL
                       AND a.cluster <> 'center' AND (a.task_id IS NOT NULL OR a.origin = 'extra')
                       AND NOT (a.origin = 'extra' AND a.state = 'stopped' AND a.paused_reason = ?1)",
                    params![POOL_RETIRED_REASON, runs],
                    |r| r.get(0),
                    "count the agents at work",
                )
            })
            .await
    }

    /// Non-retired worker-cluster agents assigned to each worker now, of those of `runs` that are
    /// not done (`None`: of every run): what they add to a worker's load beside its open calls.
    ///
    /// # Errors
    /// The read failed.
    pub async fn agents_on_workers(&self, runs: Option<&[i64]>) -> Result<BTreeMap<String, AgentsOn>, StoreError> {
        let runs = runs.map(serde_json::to_string).transpose().map_err(|_| StoreError::Encode("the runs"))?;
        self.db
            .read(move |c| {
                let rows: Vec<(String, AgentsOn)> = query_all(
                    c,
                    "SELECT a.worker_id, COUNT(*), COUNT(a.task_id),
                            COUNT(CASE WHEN a.role = 'researcher' THEN 1 END),
                            COUNT(CASE WHEN a.role = 'researcher' AND (a.task_id IS NOT NULL OR a.origin = 'extra')
                                       THEN 1 END)
                     FROM agents a JOIN runs r ON r.id = a.run_id
                     WHERE (?2 IS NULL OR a.run_id IN (SELECT value FROM json_each(?2))) AND r.done_at IS NULL
                       AND a.worker_id IS NOT NULL AND a.cluster <> 'center'
                       AND NOT (a.origin = 'extra' AND a.state = 'stopped' AND a.paused_reason = ?1)
                     GROUP BY a.worker_id",
                    params![POOL_RETIRED_REASON, runs],
                    |r| {
                        let (agents, on_a_task) = (r.get(1)?, r.get(2)?);
                        let (light, light_at_work) = (r.get(3)?, r.get(4)?);
                        Ok((r.get(0)?, AgentsOn { agents, on_a_task, light, light_at_work }))
                    },
                    ("prepare agents per worker", "count agents per worker"),
                )?;
                Ok(rows.into_iter().collect())
            })
            .await
    }
}

#[cfg(test)]
#[path = "workers_tests.rs"]
mod tests;
