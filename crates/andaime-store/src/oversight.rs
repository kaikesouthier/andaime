//! What the oversight reads and writes besides the task graph: the run's phase, the overseer's
//! reviews, an agent's recent turns, and which of its tool calls failed on the worker. Also the
//! graph's part of a split: retiring the task a re-plan's batch replaces.

use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskProblem, TaskState, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// One stored message of an agent's session, as JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRow {
    pub seq: u64,
    pub at: i64,
    pub message: String,
}

/// The latest messages of one session, for the rules in code and the watchdogs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentTurns {
    pub started_at: i64,
    /// Oldest first; the task packet (seq 0) is left out.
    pub turns: Vec<TurnRow>,
}

/// The information the store needs to retire one or more tasks in a replacement batch.
pub(crate) struct ReplacementInfo {
    /// Every task that waits on any replaced task, directly or transitively, plus the replaced
    /// tasks themselves: the replacing batch must not wait on any of them.
    pub below: HashSet<String>,
    /// The root task of the longest replacement lineage being replaced.
    pub lineage_root: String,
    /// The new tasks' depth in that lineage (max replaced depth + 1).
    pub reissue_depth: u32,
    /// The highest automatic-reissue count of the replaced tasks, inherited by the new tasks.
    pub auto_reissues: u32,
}

/// Checks that every task in `olds` may be replaced: a task of the run that nobody works on,
/// that is not in the gate, merged or replaced already, and with no open helper children.
/// Returns the union of everything that waits on any of them (directly or not) plus the
/// replacement lineage information for the new tasks.
pub(crate) fn replaceable_many(
    c: &Connection,
    run_id: i64,
    olds: &[String],
) -> Result<Result<ReplacementInfo, TaskProblem>, StoreError> {
    let mut seen = HashSet::new();
    let mut below = HashSet::new();
    let mut root: Option<String> = None;
    let mut depth = 0u32;
    let mut auto_reissues = 0u32;
    for old in olds {
        let old = old.trim();
        if old.is_empty() {
            return Ok(Err(TaskProblem::NotReplaceable(String::new(), "the task id is empty".into())));
        }
        if !seen.insert(old.to_owned()) {
            return Ok(Err(TaskProblem::NotReplaceable(old.to_owned(), "it is named twice".into())));
        }
        let row: Option<(TaskState, String)> = query_one(
            c,
            "SELECT state, data FROM tasks WHERE id = ?1 AND run_id = ?2",
            params![old, run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
            "read the task to replace",
        )?;
        let Some((state, raw)) = row else {
            return Ok(Err(TaskProblem::NotReplaceable(old.to_owned(), "it is not a task of this run".into())));
        };
        if matches!(state, TaskState::Running | TaskState::Gate | TaskState::Merged | TaskState::Replaced) {
            return Ok(Err(TaskProblem::NotReplaceable(old.to_owned(), format!("it is {state}"))));
        }
        let open_children: Vec<(String, TaskState)> = query_all(
            c,
            "SELECT id, state FROM tasks
             WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
               AND state NOT IN ('merged', 'replaced')
             ORDER BY seq",
            params![run_id, old],
            |r| Ok((r.get(0)?, r.get(1)?)),
            ("prepare open helper children", "list open helper children"),
        )?;
        if !open_children.is_empty() {
            let list: Vec<String> = open_children.iter().map(|(id, state)| format!("{id} {state}")).collect();
            return Ok(Err(TaskProblem::NotReplaceable(
                old.to_owned(),
                format!("it has open helper tasks ({})", list.join(", ")),
            )));
        }
        let data: crate::TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
        if root.is_none()
            && let Some(existing) = &data.lineage_root
        {
            root = Some(existing.clone());
        }
        depth = depth.max(data.reissue_depth);
        auto_reissues = auto_reissues.max(data.auto_reissues);
        let below_old: HashSet<String> = query_all(
            c,
            "WITH RECURSIVE below (id) AS
               (SELECT ?1 UNION SELECT d.task_id FROM task_deps d JOIN below b ON d.depends_on = b.id)
             SELECT id FROM below",
            [old],
            |r| r.get(0),
            ("prepare what waits on a task", "list what waits on a task"),
        )?
        .into_iter()
        .collect();
        below.extend(below_old);
    }
    let lineage_root = root.or_else(|| olds.first().map(|o| o.trim().to_owned())).unwrap_or_default();
    Ok(Ok(ReplacementInfo { below, lineage_root, reissue_depth: depth.saturating_add(1), auto_reissues }))
}

/// Retires every task in `olds` for the tasks in `new`: every task that waited on one of them
/// (and is not replaced itself) waits on all new tasks instead, the old rows become `replaced`
/// with no owner, their `replaced_by` lineage records the new ids, and their active claims are
/// deactivated.
pub(crate) fn retire_many(c: &Connection, olds: &[String], new: &[String]) -> Result<(), StoreError> {
    let old_set: HashSet<&str> = olds.iter().map(String::as_str).collect();
    for old in olds {
        let dependents: Vec<String> = query_all(
            c,
            "SELECT d.task_id FROM task_deps d JOIN tasks t ON t.id = d.task_id
             WHERE d.depends_on = ?1 AND t.state <> 'replaced'",
            [old],
            |r| r.get(0),
            ("prepare a task's dependents", "list a task's dependents"),
        )?;
        for d in dependents {
            if old_set.contains(d.as_str()) {
                continue;
            }
            c.execute("DELETE FROM task_deps WHERE task_id = ?1 AND depends_on = ?2", params![d, old])
                .ctx("unlink a replaced task")?;
            for n in new {
                c.execute("INSERT OR IGNORE INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", params![d, n])
                    .ctx("wait on a replacing task")?;
            }
        }
        c.execute("DELETE FROM task_deps WHERE task_id = ?1", [old]).ctx("drop a replaced task's dependencies")?;
        let now = now_ms();
        let raw: Option<String> =
            query_one(c, "SELECT data FROM tasks WHERE id = ?1", [old], |r| r.get(0), "read a replaced task's data")?;
        if let Some(raw) = raw {
            let mut data: crate::TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
            data.replaced_by = new.to_vec();
            data.repair_pending = false;
            let encoded = serde_json::to_string(&data).map_err(|_| StoreError::Encode("task data"))?;
            c.execute(
                "UPDATE tasks SET state = 'replaced', owner = NULL, data = ?2, updated_at = ?3 WHERE id = ?1",
                params![old, encoded, now],
            )
            .ctx("retire a replaced task")?;
        } else {
            c.execute(
                "UPDATE tasks SET state = 'replaced', owner = NULL, updated_at = ?2 WHERE id = ?1",
                params![old, now],
            )
            .ctx("retire a replaced task")?;
        }
        crate::claims::deactivate(c, old, now)?;
    }
    Ok(())
}

/// The failed execs with an id in a range. The `+` keeps SQLite on the ids: it would rather look
/// `state` up in its index, and then read every failed exec of the store.
const FAILED_EXECS: &str = "SELECT id FROM execs WHERE id >= ?1 AND id < ?2 AND +state = 'failed' ORDER BY id";

impl Store {
    /// Moves the run to `phase`. Returns whether the run exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_run_phase(&self, run_id: i64, phase: &str) -> Result<bool, StoreError> {
        let phase = phase.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE runs SET phase = ?2 WHERE id = ?1", params![run_id, phase])
                    .ctx("set a run's phase")
                    .map(|n| n == 1)
            })
            .await
    }

    /// Records one overseer review.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_review(&self, run_id: i64, summary: &str) -> Result<(), StoreError> {
        let summary = summary.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO reviews (run_id, at, summary) VALUES (?1, ?2, ?3)",
                    params![run_id, now_ms(), summary],
                )
                .ctx("record a review")
                .map(drop)
            })
            .await
    }

    /// The latest `limit` messages of an agent's session, oldest first, or `None` if there is
    /// no such session.
    ///
    /// # Errors
    /// The read failed.
    pub async fn recent_turns(&self, agent: &str, session: u32, limit: u32) -> Result<Option<RecentTurns>, StoreError> {
        let agent = agent.to_owned();
        self.db
            .read(move |c| {
                let started_at: Option<i64> = query_one(
                    c,
                    "SELECT started_at FROM agent_sessions WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session],
                    |r| r.get(0),
                    "read a session's start",
                )?;
                let Some(started_at) = started_at else { return Ok(None) };
                let mut turns: Vec<TurnRow> = query_all(
                    c,
                    "SELECT seq, at, message FROM agent_messages WHERE agent_id = ?1 AND session = ?2 AND seq > 0
                     ORDER BY seq DESC LIMIT ?3",
                    params![agent, session, limit],
                    |r| {
                        Ok(TurnRow {
                            seq: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                            at: r.get(1)?,
                            message: r.get(2)?,
                        })
                    },
                    ("prepare recent turns", "read recent turns"),
                )?;
                turns.reverse();
                Ok(Some(RecentTurns { started_at, turns }))
            })
            .await
    }

    /// The latest turn's time of an agent's session (after its packet), or `None` when it has no
    /// turn yet. Reads only `at`, not the messages themselves.
    ///
    /// # Errors
    /// The read failed.
    pub async fn last_turn_at(&self, agent: &str, session: u32) -> Result<Option<i64>, StoreError> {
        let agent = agent.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT at FROM agent_messages WHERE agent_id = ?1 AND session = ?2 AND seq > 0
                     ORDER BY seq DESC LIMIT 1",
                    params![agent, session],
                    |r| r.get(0),
                    "read a session's last turn time",
                )
            })
            .await
    }

    /// The ids of the session's execs that ended in an error (`<agent>.<session>.<seq>.<n>`).
    ///
    /// # Errors
    /// The read failed.
    pub async fn failed_execs(&self, agent: &str, session: u32) -> Result<Vec<String>, StoreError> {
        // Every id of the session sorts between `a.3.` and `a.3/` ('/' follows '.').
        let low = format!("{agent}.{session}.");
        let high = format!("{agent}.{session}/");
        self.db
            .read(move |c| {
                query_all(c, FAILED_EXECS, [low, high], |r| r.get(0), ("prepare failed execs", "list failed execs"))
            })
            .await
    }
}

#[cfg(test)]
#[path = "oversight_tests.rs"]
mod tests;
