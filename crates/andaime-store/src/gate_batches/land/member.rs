//! One member of a batch lands: its attempt, its gate entry and its task.

use super::Landing;
use crate::gate_batches::create::progress_key;
use crate::gate_batches::{GateBatchEntryRow, encode, json_opt};
use crate::query::{one_row, query_one};
use crate::{Sql, StoreError, TaskData, TestCounts};
use rusqlite::{Connection, params};

/// A member's attempt at the gate, as its row is now.
struct Attempt {
    gate_id: i64,
    run_id: i64,
    task_id: String,
    state: String,
    task_head_sha: Option<String>,
    merged_sha: Option<String>,
    tree_sha: Option<String>,
    checks: String,
    task_tests: Option<TestCounts>,
}

impl Attempt {
    fn read(c: &Connection, id: i64) -> Result<Self, StoreError> {
        query_one(
            c,
            "SELECT gate_id, run_id, task_id, state, task_head_sha, merged_sha, tree_sha, checks, task_tests
             FROM gate_attempt WHERE id = ?1",
            [id],
            |r| {
                Ok(Self {
                    gate_id: r.get(0)?,
                    run_id: r.get(1)?,
                    task_id: r.get(2)?,
                    state: r.get(3)?,
                    task_head_sha: r.get(4)?,
                    merged_sha: r.get(5)?,
                    tree_sha: r.get(6)?,
                    checks: r.get(7)?,
                    task_tests: json_opt(r, 8)?,
                })
            },
            "read a batch member attempt",
        )?
        .ok_or(StoreError::Refused("a batch member attempt does not exist"))
    }

    /// Refused unless it is ready, and still the candidate that `entry` was put in the batch with.
    fn stands_for(&self, entry: &GateBatchEntryRow, run_id: i64) -> Result<(), StoreError> {
        if self.gate_id != entry.gate_id
            || self.run_id != run_id
            || self.task_id != entry.task_id
            || !matches!(self.state.as_str(), "ready" | "landing")
        {
            return Err(StoreError::Refused("a batch member attempt is not ready to merge"));
        }
        if self.task_head_sha.as_deref() != Some(entry.task_head_sha.as_str()) {
            return Err(StoreError::Refused("a batch member candidate moved"));
        }
        if entry.attempt_merged_sha.is_empty()
            || entry.attempt_tree_sha.is_empty()
            || self.merged_sha.as_deref() != Some(entry.attempt_merged_sha.as_str())
            || self.tree_sha.as_deref() != Some(entry.attempt_tree_sha.as_str())
        {
            return Err(StoreError::Refused("a batch member's verdict tree binding changed"));
        }
        Ok(())
    }
}

impl Landing<'_> {
    /// Checks that nothing of the member moved since the batch was made, then merges its three rows.
    pub(super) fn land_member(&self, entry: &GateBatchEntryRow) -> Result<(), StoreError> {
        let attempt = Attempt::read(self.c, entry.attempt_id)?;
        attempt.stands_for(entry, self.run_id)?;
        self.gate_entry_is_open(entry)?;
        let data = self.landed_task(entry, attempt.task_tests)?;
        self.merge_attempt(entry)?;
        self.merge_gate_entry(entry, &attempt.checks)?;
        self.merge_task(entry, &data)?;
        crate::claims::deactivate(self.c, &entry.task_id, self.now)?;
        self.c
            .execute("DELETE FROM meta WHERE key = ?1", [progress_key(entry.gate_id)])
            .ctx("drop gate progress")
            .map(drop)
    }

    fn gate_entry_is_open(&self, entry: &GateBatchEntryRow) -> Result<(), StoreError> {
        let gate: Option<(String, String)> = query_one(
            self.c,
            "SELECT state, task_id FROM gate WHERE id = ?1",
            [entry.gate_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
            "read a batch member gate entry",
        )?;
        let Some((state, task_id)) = gate else {
            return Err(StoreError::Refused("a batch member gate entry does not exist"));
        };
        if !matches!(state.as_str(), "queued" | "checking") || task_id != entry.task_id {
            return Err(StoreError::Refused("a batch member gate entry moved"));
        }
        Ok(())
    }

    /// The data of the member's task, which must be in the gate, with the counts of its done-test: the
    /// attempt's, else those the batch was made with.
    fn landed_task(&self, entry: &GateBatchEntryRow, tests: Option<TestCounts>) -> Result<String, StoreError> {
        let task: Option<(String, String)> = query_one(
            self.c,
            "SELECT state, data FROM tasks WHERE id = ?1 AND run_id = ?2",
            params![entry.task_id, self.run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
            "read a batch member task",
        )?;
        let Some((state, data)) = task else {
            return Err(StoreError::Refused("a batch member task does not exist"));
        };
        if state != "gate" {
            return Err(StoreError::Refused("a batch member task is not in the gate"));
        }
        let mut data: TaskData = serde_json::from_str(&data).map_err(|_| StoreError::Encode("task data"))?;
        if let Some(tests) = tests.or(entry.task_tests) {
            data.tests = Some(tests);
        }
        encode(&data, "task data")
    }

    fn merge_attempt(&self, entry: &GateBatchEntryRow) -> Result<(), StoreError> {
        let changed = self
            .c
            .execute(
                "UPDATE gate_attempt SET state = 'merged', reason = '', ended_at = ?2
                 WHERE id = ?1 AND state IN ('ready', 'landing')",
                params![entry.attempt_id, self.now],
            )
            .ctx("merge a batch member attempt")?;
        one_row(changed, "a batch member attempt was not ready")
    }

    /// The gate row keeps the member's own `checks` and the candidate they ran on.
    fn merge_gate_entry(&self, entry: &GateBatchEntryRow, checks: &str) -> Result<(), StoreError> {
        let changed = self
            .c
            .execute(
                "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                     checks_commit_sha = ?4, checks_tree_sha = ?5,
                     started_at = COALESCE(started_at, ?6), done_at = ?6
                 WHERE id = ?1 AND state IN ('queued', 'checking')",
                params![entry.gate_id, checks, self.commit, entry.attempt_merged_sha, entry.attempt_tree_sha, self.now],
            )
            .ctx("merge a batch member gate entry")?;
        one_row(changed, "a batch member gate entry moved")
    }

    fn merge_task(&self, entry: &GateBatchEntryRow, data: &str) -> Result<(), StoreError> {
        let changed = self
            .c
            .execute(
                "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3
                 WHERE id = ?1 AND state = 'gate'",
                params![entry.task_id, data, self.now],
            )
            .ctx("merge a batch member task")?;
        one_row(changed, "a batch member task moved")
    }
}
