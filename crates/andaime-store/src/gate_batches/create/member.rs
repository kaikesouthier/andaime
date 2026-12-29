//! Whether an attempt may be a member of a batch, and what its verdicts are bound to.

use crate::gate_batches::{BatchMemberBinding, NewGateBatchEntry, json_opt};
use crate::query::query_one;
use crate::{StoreError, TestCounts};
use rusqlite::{Connection, params};

/// Reads whether `entry` may be a member of a batch of the run: the head of its branch, and what its
/// verdicts are bound to.
pub(in crate::gate_batches) fn new_member(
    c: &Connection,
    run_id: i64,
    entry: &NewGateBatchEntry,
) -> Result<(String, BatchMemberBinding), StoreError> {
    entry_is_checking(c, run_id, entry)?;
    is_in_no_other_batch(c, run_id, entry)?;
    task_is_in_the_gate(c, run_id, entry)?;
    let member = Attempt::read(c, entry.attempt_id)?.into_member(run_id, entry)?;
    is_the_active_attempt(c, entry)?;
    Ok(member)
}

fn entry_is_checking(c: &Connection, run_id: i64, entry: &NewGateBatchEntry) -> Result<(), StoreError> {
    let gate: Option<(i64, String, String)> = query_one(
        c,
        "SELECT run_id, task_id, state FROM gate WHERE id = ?1",
        [entry.gate_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        "read a batch member's gate entry",
    )?;
    let Some((gate_run, gate_task, gate_state)) = gate else {
        return Err(StoreError::Refused("a batch member's gate entry does not exist"));
    };
    if gate_run != run_id || gate_task != entry.task_id || gate_state != "checking" {
        return Err(StoreError::Refused("a batch member's gate entry is not checking"));
    }
    Ok(())
}

fn is_in_no_other_batch(c: &Connection, run_id: i64, entry: &NewGateBatchEntry) -> Result<(), StoreError> {
    let elsewhere: Option<i64> = query_one(
        c,
        "SELECT EXISTS (SELECT 1 FROM gate_batch_entry e JOIN gate_batch b ON b.id = e.batch_id
                        WHERE e.gate_id = ?1 AND b.run_id = ?2
                          AND b.state IN ('constructing', 'checking', 'ready', 'landing'))",
        params![entry.gate_id, run_id],
        |r| r.get(0),
        "look for a batch member in another batch",
    )?;
    if elsewhere.unwrap_or(0) != 0 {
        return Err(StoreError::Refused("a batch member is in another active batch"));
    }
    Ok(())
}

fn task_is_in_the_gate(c: &Connection, run_id: i64, entry: &NewGateBatchEntry) -> Result<(), StoreError> {
    let task_state: Option<String> = query_one(
        c,
        "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
        params![entry.task_id, run_id],
        |r| r.get(0),
        "read a batch member's task",
    )?;
    if task_state.as_deref() != Some("gate") {
        return Err(StoreError::Refused("a batch member's task is not in the gate"));
    }
    Ok(())
}

fn is_the_active_attempt(c: &Connection, entry: &NewGateBatchEntry) -> Result<(), StoreError> {
    let active: Option<i64> = query_one(
        c,
        "SELECT id FROM gate_attempt WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing')",
        [entry.gate_id],
        |r| r.get(0),
        "read a batch member's active attempt",
    )?;
    if active != Some(entry.attempt_id) {
        return Err(StoreError::Refused("a batch member's attempt is not the entry's active attempt"));
    }
    Ok(())
}

/// The attempt that a new member stands for.
struct Attempt {
    gate_id: i64,
    run_id: i64,
    task_id: String,
    state: String,
    task_head_sha: Option<String>,
    merged_sha: Option<String>,
    tree_sha: Option<String>,
    task_tests: Option<TestCounts>,
    audits: u32,
}

impl Attempt {
    fn read(c: &Connection, id: i64) -> Result<Self, StoreError> {
        query_one(
            c,
            "SELECT gate_id, run_id, task_id, state, task_head_sha, merged_sha, tree_sha, task_tests, audits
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
                    task_tests: json_opt(r, 7)?,
                    audits: r.get(8)?,
                })
            },
            "read a batch member's attempt",
        )?
        .ok_or(StoreError::Refused("a batch member's attempt does not exist"))
    }

    /// The head of its branch, and its binding. Refused unless it is ready with a whole candidate.
    fn into_member(self, run_id: i64, entry: &NewGateBatchEntry) -> Result<(String, BatchMemberBinding), StoreError> {
        if self.gate_id != entry.gate_id
            || self.run_id != run_id
            || self.task_id != entry.task_id
            || self.state != "ready"
        {
            return Err(StoreError::Refused("a batch member's attempt is not ready"));
        }
        let (Some(task_head), Some(merged), Some(tree)) = (self.task_head_sha, self.merged_sha, self.tree_sha) else {
            return Err(StoreError::Refused("a batch member's attempt has no recorded candidate"));
        };
        if task_head.is_empty() || merged.is_empty() || tree.is_empty() {
            return Err(StoreError::Refused("a batch member's attempt has an empty candidate"));
        }
        let member = BatchMemberBinding {
            task_id: self.task_id,
            gate_id: self.gate_id,
            attempt_id: entry.attempt_id,
            attempt_merged_sha: merged,
            attempt_tree_sha: tree,
            task_tests: self.task_tests,
            audits: self.audits,
        };
        Ok((task_head, member))
    }
}
