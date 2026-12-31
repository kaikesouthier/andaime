//! The end of an attempt, written in one transaction with its entry and its task.

use super::{encode, progress_key, refused_false, refused_none};
use crate::query::query_one;
use crate::{
    FailureClass, FailureInfo, GateCheck, MainTest, Sql, Store, StoreError, TaskData, TaskState, TestCounts, now_ms,
};
use rusqlite::params;
use serde_json::Value;

/// How a strict unmerged transition ends the task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptEnd {
    SentBack,
    Held,
}

/// The failure class stored beside `gate_cause` in a task's data: environment, baseline and
/// infrastructure causes are never charged to the task, so lifecycle recovery can repair them.
#[must_use]
pub(crate) fn failure_class_of_cause(cause: &str) -> &'static str {
    FailureClass::from_gate_cause(cause).as_str()
}

/// Encodes `data` with the gate's reason, typed cause and failure class in its JSON (what the
/// owner and lifecycle recovery hear on resuming). The task fields stay backward compatible;
/// the extra keys are ignored by older readers.
pub(crate) fn encode_unmerged_data(data: &TaskData, reason: &str, cause: &str) -> Result<String, StoreError> {
    let mut value = serde_json::to_value(data).map_err(|_| StoreError::Encode("task data"))?;
    if let Value::Object(map) = &mut value {
        map.insert("gate_reason".into(), Value::String(reason.to_owned()));
        map.insert("gate_cause".into(), Value::String(cause.to_owned()));
        map.insert("gate_failure_class".into(), Value::String(failure_class_of_cause(cause).to_owned()));
    }
    serde_json::to_string(&value).map_err(|_| StoreError::Encode("task data"))
}

impl Store {
    /// Ends an attempt merged in one strict transaction: the attempt, gate entry, task, test
    /// sample and main's verdict move together, or nothing does. Every step is conditional; a
    /// mismatch rolls the whole savepoint back and returns `None`. A retry of an attempt whose
    /// entry and gate row are already merged at the same commit is idempotent and adds nothing.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempt_merged(
        &self,
        attempt_id: i64,
        gate_id: i64,
        task_id: &str,
        checks: &[GateCheck],
        commit: &str,
        data: &TaskData,
        sample: Option<TestCounts>,
        main: Option<&MainTest>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let data = encode(data, "task data")?;
        let (task_id, commit) = (task_id.to_owned(), commit.to_owned());
        let main = main.cloned();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let attempt: Option<(i64, String, Option<String>, Option<String>)> = query_one(
                    c,
                    "SELECT gate_id, state, merged_sha, tree_sha FROM gate_attempt WHERE id = ?1",
                    [attempt_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    "read the attempt being merged",
                )?;
                let Some((attempt_gate, state, attempt_merged, attempt_tree)) = attempt else {
                    return Err(StoreError::Refused("the attempt does not exist"));
                };
                if attempt_gate != gate_id {
                    return Err(StoreError::Refused("the attempt belongs to another entry"));
                }
                if state == "merged" {
                    let gate_commit: Option<Option<String>> = query_one(
                        c,
                        "SELECT commit_sha FROM gate WHERE id = ?1 AND state = 'merged'",
                        [gate_id],
                        |r| r.get(0),
                        "read a merged gate entry",
                    )?;
                    return match gate_commit {
                        Some(Some(sha)) if sha == commit => {
                            crate::claims::deactivate(c, &task_id, now)?;
                            Ok(Vec::new())
                        }
                        _ => Err(StoreError::Refused("the attempt was already merged elsewhere")),
                    };
                }
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET state = 'merged', checks = ?2, reason = '', ended_at = ?3
                         WHERE id = ?1 AND state IN ('ready', 'landing')",
                        params![attempt_id, checks, now],
                    )
                    .ctx("merge a gate attempt")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is not ready to merge"));
                }
                let checks_commit = attempt_merged.as_deref().unwrap_or(commit.as_str());
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                             checks_commit_sha = ?5, checks_tree_sha = ?6,
                             started_at = COALESCE(started_at, ?4), done_at = ?4
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, checks, commit, now, checks_commit, attempt_tree],
                    )
                    .ctx("merge a gate entry")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let run_id: Option<i64> = query_one(
                    c,
                    "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3
                     WHERE id = ?1 AND state = 'gate' RETURNING run_id",
                    params![task_id, data, now],
                    |r| r.get(0),
                    "merge a task",
                )?;
                let Some(run_id) = run_id else {
                    return Err(StoreError::Refused("the task is not in the gate"));
                };
                crate::claims::deactivate(c, &task_id, now)?;
                if let Some(s) = sample {
                    c.execute(
                        "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                        params![run_id, now, s.passed, s.passed.saturating_add(s.failed)],
                    )
                    .ctx("add a test sample")?;
                }
                if let Some(test) = &main {
                    crate::runs::put_main_test(c, run_id, test)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                crate::tasks::refresh_ready(c, run_id)
            })
            .await;
        refused_none(result)
    }

    /// The typed gate failure stored in a task's data (`gate_failure_class`, `gate_cause`) by
    /// its last gate outcome, when present. Lets lifecycle recovery and health read the class
    /// without decoding the whole task packet.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_failure_of_task(&self, task_id: &str) -> Result<Option<(String, String)>, StoreError> {
        let task_id = task_id.to_owned();
        self.db
            .read(move |c| {
                let row: Option<(Option<String>, Option<String>)> = query_one(
                    c,
                    "SELECT json_extract(data, '$.gate_failure_class'), json_extract(data, '$.gate_cause')
                     FROM tasks WHERE id = ?1 AND json_valid(data)",
                    [task_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read a task's gate failure class",
                )?;
                Ok(row.and_then(|(class, cause)| match (class, cause) {
                    (Some(class), Some(cause)) if !class.is_empty() && !cause.is_empty() => Some((class, cause)),
                    _ => None,
                }))
            })
            .await
    }

    /// Ends an attempt unmerged in one strict transaction: the attempt (`sent_back` or `held`),
    /// the gate entry `sent_back`, and the task (`sent_back` or `paused`) with `gate_reason` in
    /// its data move together, or nothing does. A superseded or otherwise moved attempt writes
    /// nothing and returns false.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempt_unmerged(
        &self,
        attempt_id: i64,
        gate_id: i64,
        task_id: &str,
        end: AttemptEnd,
        checks: Option<&[GateCheck]>,
        cause: &str,
        reason: &str,
        data: &TaskData,
    ) -> Result<bool, StoreError> {
        let attempt_state = match end {
            AttemptEnd::SentBack => "sent_back",
            AttemptEnd::Held => "held",
        };
        let task_state = match end {
            AttemptEnd::SentBack => TaskState::SentBack,
            AttemptEnd::Held => TaskState::Paused,
        };
        let checks = checks.map(|c| encode(&c, "gate checks")).transpose()?;
        let data = encode_unmerged_data(data, reason, cause)?;
        let (task_id, cause, reason) = (task_id.to_owned(), cause.to_owned(), reason.to_owned());
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_attempt
                         SET state = ?2, checks = COALESCE(?3, checks), cause = ?4, reason = ?5, ended_at = ?6
                         WHERE id = ?1 AND gate_id = ?7 AND state IN ('running', 'ready')",
                        params![attempt_id, attempt_state, checks, cause, reason, now, gate_id],
                    )
                    .ctx("end a gate attempt unmerged")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer active"));
                }
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'sent_back', checks = COALESCE(?2, checks), reason = ?3,
                             started_at = COALESCE(started_at, ?4), done_at = ?4
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, checks, reason, now],
                    )
                    .ctx("end a gate entry unmerged")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let n = c
                    .execute(
                        "UPDATE tasks SET state = ?2, data = ?3, updated_at = ?4 WHERE id = ?1 AND state = 'gate'",
                        params![task_id, task_state, data, now],
                    )
                    .ctx("send back or hold a task")?;
                if n != 1 {
                    return Err(StoreError::Refused("the task is no longer in the gate"));
                }
                if matches!(end, AttemptEnd::Held) {
                    crate::claims::deactivate(c, &task_id, now)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Holds an entry with no active attempt left (a move or failure threshold was reached):
    /// conditionally ends the gate entry `sent_back`, pauses its task with the true `cause`,
    /// `reason` and `attempt_id` recorded in `paused_at`, `last_failure` and `held_for`, marks it
    /// escalated (`recovery_escalated`) so automatic paused-task recovery never hands it out
    /// again, and drops legacy progress. The task's `send_backs` and `conflict_send_backs` are
    /// never changed. Returns false when the entry or task had already moved.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_hold_entry(
        &self,
        gate_id: i64,
        task_id: &str,
        cause: &str,
        reason: &str,
        attempt_id: Option<i64>,
        data: &TaskData,
    ) -> Result<bool, StoreError> {
        let data = data.clone();
        let (task_id, cause, reason) = (task_id.to_owned(), cause.to_owned(), reason.to_owned());
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let failure =
                    FailureInfo::now(&cause, &reason, now, attempt_id, Some(FailureClass::from_gate_cause(&cause)));
                let mut data = data;
                data.paused_at = Some(now);
                data.last_failure = Some(failure.clone());
                data.held_for.push(failure);
                data.recovery_escalated = true;
                let data = encode_unmerged_data(&data, &reason, &cause)?;
                let entry_task: Option<String> = query_one(
                    c,
                    "SELECT task_id FROM gate WHERE id = ?1",
                    [gate_id],
                    |r| r.get(0),
                    "read a held gate entry",
                )?;
                if entry_task.as_deref() != Some(task_id.as_str()) {
                    return Err(StoreError::Refused("the gate entry belongs to another task"));
                }
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'sent_back', reason = ?2,
                             started_at = COALESCE(started_at, ?3), done_at = ?3
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, reason, now],
                    )
                    .ctx("hold a gate entry")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'paused', data = ?2, updated_at = ?3
                         WHERE id = ?1 AND state = 'gate'",
                        params![task_id, data, now],
                    )
                    .ctx("hold a task")?;
                if n != 1 {
                    return Err(StoreError::Refused("the task is not in the gate"));
                }
                crate::claims::deactivate(c, &task_id, now)?;
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }
}

#[cfg(test)]
#[path = "end_tests.rs"]
mod tests;
