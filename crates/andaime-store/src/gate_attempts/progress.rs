//! What an attempt writes down on its way, only while it is the active one.

use super::{ATTEMPT_COLS, AttemptTimings, GateAttemptRow, attempt_from_row, encode, refused_false, refused_none};
use crate::query::query_one;
use crate::{GateCheck, MainTest, Sql, Store, StoreError, TestCounts, now_ms};
use rusqlite::params;

impl Store {
    /// Records the attempt's candidate merge commit, write-once while the attempt is running.
    /// Returns whether it was recorded (false when the candidate was already recorded or the
    /// attempt is no longer running).
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_record_candidate(
        &self,
        attempt_id: i64,
        base_sha: &str,
        task_head_sha: &str,
        merged_sha: &str,
        tree_sha: &str,
    ) -> Result<bool, StoreError> {
        let (base_sha, task_head_sha, merged_sha, tree_sha) =
            (base_sha.to_owned(), task_head_sha.to_owned(), merged_sha.to_owned(), tree_sha.to_owned());
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET base_sha = ?2, task_head_sha = ?3, merged_sha = ?4, tree_sha = ?5
                         WHERE id = ?1 AND state = 'running' AND base_sha IS NULL",
                        params![attempt_id, base_sha, task_head_sha, merged_sha, tree_sha],
                    )
                    .ctx("record an attempt's candidate")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt candidate was not recorded"));
                }
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores an attempt's checks while they run, mirroring them to the gate row for the panel: also
    /// of one that an audit sent back meanwhile. Returns false when the attempt ended otherwise.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn attempt_checks(&self, attempt_id: i64, checks: &[GateCheck]) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET checks = ?2
                         WHERE id = ?1 AND (state = 'running' OR state IN ('sent_back', 'held') AND cause = 'audit')",
                        params![attempt_id, checks],
                    )
                    .ctx("store attempt checks")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                c.execute(
                    "UPDATE gate SET checks = ?2
                     WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state IN ('checking', 'sent_back')",
                    params![attempt_id, checks],
                )
                .ctx("mirror attempt checks")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Adds `text` to why an attempt and its entry came back. Returns false, with nothing written, when
    /// a new version of the task is in the gate already.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_reason_add(&self, attempt_id: i64, text: &str) -> Result<bool, StoreError> {
        let text = text.to_owned();
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate SET reason = reason || ?2
                         WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state = 'sent_back'
                           AND NOT EXISTS (SELECT 1 FROM gate g WHERE g.task_id = gate.task_id AND g.id > gate.id)",
                        params![attempt_id, text],
                    )
                    .ctx("add to why an entry came back")?;
                if n != 1 {
                    return Err(StoreError::Refused("the task is in the gate again"));
                }
                c.execute("UPDATE gate_attempt SET reason = reason || ?2 WHERE id = ?1", params![attempt_id, text])
                    .ctx("add to why an attempt came back")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores an attempt's checks, audit counters and timings while it is running, before the
    /// next audit or check starts; mirrors the checks to the gate row. Returns false when the
    /// attempt is no longer running.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn attempt_progress(
        &self,
        attempt_id: i64,
        checks: &[GateCheck],
        audits: u32,
        no_verdicts: u32,
        timings: &AttemptTimings,
    ) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let timings = encode(timings, "attempt timings")?;
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET checks = ?2, audits = ?3, no_verdicts = ?4, timings = ?5
                         WHERE id = ?1 AND state = 'running'",
                        params![attempt_id, checks, audits, no_verdicts, timings],
                    )
                    .ctx("store attempt progress")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                c.execute(
                    "UPDATE gate SET checks = ?2
                     WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state = 'checking'",
                    params![attempt_id, checks],
                )
                .ctx("mirror attempt checks")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores only an attempt's audit counters (audits started and no-verdicts seen) while it is
    /// running. Used by the audit loop when it runs concurrently with the check loop, so the two
    /// never overwrite each other's persisted progress.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_audit_counters(
        &self,
        attempt_id: i64,
        audits: u32,
        no_verdicts: u32,
    ) -> Result<bool, StoreError> {
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET audits = ?2, no_verdicts = ?3 WHERE id = ?1 AND state = 'running'",
                        params![attempt_id, audits, no_verdicts],
                    )
                    .ctx("store attempt audit counters")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores an attempt's timings while it is still active (for the landing phase).
    ///
    /// # Errors
    /// The timings cannot be encoded, or the write failed.
    pub async fn attempt_timings(&self, attempt_id: i64, timings: &AttemptTimings) -> Result<bool, StoreError> {
        let timings = encode(timings, "attempt timings")?;
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET timings = ?2 WHERE id = ?1 AND state IN ('running', 'ready', 'landing')",
                        params![attempt_id, timings],
                    )
                    .ctx("store attempt timings")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer active"));
                }
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Marks a running attempt ready: every check, done-test and audit passed. Stores its checks
    /// and counts, mirrors the checks to the gate row, and sets `ready_at`. Returns false when the
    /// attempt is no longer running.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn attempt_ready(
        &self,
        attempt_id: i64,
        checks: &[GateCheck],
        task_tests: Option<TestCounts>,
        sample: Option<TestCounts>,
        main_test: Option<&MainTest>,
        timings: &AttemptTimings,
    ) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let task_tests = task_tests.map(|c| encode(&c, "test counts")).transpose()?;
        let sample = sample.map(|c| encode(&c, "test counts")).transpose()?;
        let main_test = main_test.map(|m| encode(m, "main's done-test")).transpose()?;
        let timings = encode(timings, "attempt timings")?;
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_attempt
                         SET state = 'ready', checks = ?2, task_tests = ?3, sample = ?4, main_test = ?5,
                             timings = ?6, ready_at = ?7
                         WHERE id = ?1 AND state = 'running'",
                        params![attempt_id, checks, task_tests, sample, main_test, timings, now],
                    )
                    .ctx("mark an attempt ready")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                c.execute(
                    "UPDATE gate SET checks = ?2
                     WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state = 'checking'",
                    params![attempt_id, checks],
                )
                .ctx("mirror attempt checks")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Moves a ready attempt to `landing` under the landing lock.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_landing(&self, attempt_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET state = 'landing' WHERE id = ?1 AND state = 'ready'",
                        [attempt_id],
                    )
                    .ctx("mark an attempt landing")?;
                Ok(n == 1)
            })
            .await
    }

    /// Puts a landing attempt back to `ready` (a paused or failed CAS before books).
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_back_to_ready(&self, attempt_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET state = 'ready' WHERE id = ?1 AND state = 'landing'",
                        [attempt_id],
                    )
                    .ctx("put an attempt back to ready")?;
                Ok(n == 1)
            })
            .await
    }

    /// Adds `failures_delta` to an active attempt's consecutive non-task failure streak without
    /// ending it: a ready member of a failed batch stays ready to be checked in the next batch.
    /// Returns the updated row, or `None` when the attempt was already terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_failures_add(
        &self,
        attempt_id: i64,
        failures_delta: u32,
    ) -> Result<Option<GateAttemptRow>, StoreError> {
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET failures = failures + ?2
                         WHERE id = ?1 AND state IN ('running', 'ready', 'landing')",
                        params![attempt_id, failures_delta],
                    )
                    .ctx("add gate attempt failures")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is already terminal"));
                }
                query_one(
                    c,
                    &format!("SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE id = ?1"),
                    [attempt_id],
                    attempt_from_row,
                    "read an attempt's failure streak",
                )?
                .ok_or(StoreError::Refused("the attempt disappeared"))
            })
            .await;
        refused_none(result)
    }

    /// Supersedes an active attempt, accumulating its move and failure counters. Returns the
    /// superseded row (with the cumulative counters) or `None` when the attempt was already
    /// terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_supersede(
        &self,
        attempt_id: i64,
        cause: &str,
        reason: &str,
        moves_delta: u32,
        external_moves_delta: u32,
        failures_delta: u32,
    ) -> Result<Option<GateAttemptRow>, StoreError> {
        let (cause, reason) = (cause.to_owned(), reason.to_owned());
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_attempt
                         SET state = 'superseded', cause = ?2, reason = ?3,
                             moves = moves + ?4, external_moves = external_moves + ?5, failures = failures + ?6,
                             ended_at = ?7
                         WHERE id = ?1 AND state IN ('running', 'ready', 'landing')",
                        params![attempt_id, cause, reason, moves_delta, external_moves_delta, failures_delta, now],
                    )
                    .ctx("supersede a gate attempt")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is already terminal"));
                }
                query_one(
                    c,
                    &format!("SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE id = ?1"),
                    [attempt_id],
                    attempt_from_row,
                    "read a superseded attempt",
                )?
                .ok_or(StoreError::Refused("the attempt disappeared"))
            })
            .await;
        refused_none(result)
    }
}

#[cfg(test)]
#[path = "progress_tests.rs"]
mod tests;
