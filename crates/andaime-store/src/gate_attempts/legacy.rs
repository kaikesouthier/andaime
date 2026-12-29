//! An entry that an older controller merged, before entries had attempts: its books are made up for.

use super::{encode, progress_key, refused_none};
use crate::query::{one_row, query_one};
use crate::{GateCheck, MainTest, Sql, Store, StoreError, TaskData, TestCounts, now_ms};
use rusqlite::{Connection, params};

impl Store {
    /// Finalizes books for an entry an older controller merged (its gate row `checking` with a
    /// `commit_sha` already on main, no attempt row): the gate entry and task merge, and a
    /// synthetic terminal `merged` attempt row records the recovery for history and metrics.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempt_legacy_merged(
        &self,
        gate_id: i64,
        task_id: &str,
        attempt_no: u32,
        checkout_dir: &str,
        gate_branch: &str,
        commit: &str,
        checks: &[GateCheck],
        data: &TaskData,
        sample: Option<TestCounts>,
        main: Option<&MainTest>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let landed = Landed {
            gate_id,
            task_id: task_id.to_owned(),
            attempt_no,
            checkout_dir: checkout_dir.to_owned(),
            gate_branch: gate_branch.to_owned(),
            commit: commit.to_owned(),
            checks: encode(&checks, "gate checks")?,
            data: encode(data, "task data")?,
            sample,
            main: main.cloned(),
        };
        refused_none(self.db.write(move |c| landed.record(c, now_ms())).await)
    }
}

/// What is known of such an entry.
struct Landed {
    gate_id: i64,
    task_id: String,
    /// The number that its made-up attempt gets.
    attempt_no: u32,
    checkout_dir: String,
    gate_branch: String,
    commit: String,
    /// Encoded, as the data of its task is.
    checks: String,
    data: String,
    sample: Option<TestCounts>,
    main: Option<MainTest>,
}

impl Landed {
    /// Merges the attempt, the entry and the task. Returns the tasks that are ready now.
    fn record(&self, c: &Connection, now: i64) -> Result<Vec<String>, StoreError> {
        let run_id = self.open_entry(c)?;
        self.has_no_attempt(c)?;
        self.insert_attempt(c, run_id, now)?;
        self.merge_entry(c, now)?;
        let run_id = self.merge_task(c, now)?;
        crate::claims::deactivate(c, &self.task_id, now)?;
        self.keep_tests(c, run_id, now)?;
        c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(self.gate_id)]).ctx("drop gate progress")?;
        crate::tasks::refresh_ready(c, run_id)
    }

    /// The run of the entry, which must be open.
    fn open_entry(&self, c: &Connection) -> Result<i64, StoreError> {
        let entry: Option<(i64, String)> = query_one(
            c,
            "SELECT run_id, state FROM gate WHERE id = ?1",
            [self.gate_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
            "read a legacy gate entry",
        )?;
        let Some((run_id, state)) = entry else {
            return Err(StoreError::Refused("the gate entry does not exist"));
        };
        if state != "queued" && state != "checking" {
            return Err(StoreError::Refused("the gate entry is no longer open"));
        }
        Ok(run_id)
    }

    /// Refused when an attempt is active, or has the number of this one.
    fn has_no_attempt(&self, c: &Connection) -> Result<(), StoreError> {
        let active: Option<i64> = query_one(
            c,
            "SELECT EXISTS (SELECT 1 FROM gate_attempt
                            WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing'))",
            [self.gate_id],
            |r| r.get(0),
            "check for an active attempt",
        )?;
        if active.unwrap_or(0) != 0 {
            return Err(StoreError::Refused("the entry has an active attempt"));
        }
        let exists: Option<i64> = query_one(
            c,
            "SELECT EXISTS (SELECT 1 FROM gate_attempt WHERE gate_id = ?1 AND attempt_no = ?2)",
            params![self.gate_id, self.attempt_no],
            |r| r.get(0),
            "check a recovered attempt number",
        )?;
        if exists.unwrap_or(0) != 0 {
            return Err(StoreError::Refused("the recovered attempt number is taken"));
        }
        Ok(())
    }

    fn insert_attempt(&self, c: &Connection, run_id: i64, now: i64) -> Result<(), StoreError> {
        c.execute(
            "INSERT INTO gate_attempt
               (gate_id, run_id, task_id, attempt_no, slot, worker_id, checkout_dir, gate_branch, merged_sha,
                plan_fp, env_tag, state, checks, sample, main_test, cause, reason, timings, dir_clean,
                created_at, started_at, ready_at, ended_at)
             VALUES (?1, ?2, ?3, ?4, 0, NULL, ?5, ?6, ?7, '', '', 'merged', ?8, ?9, ?10, '', 'recovered legacy landing',
                     '{}', 1, ?11, ?11, ?11, ?11)",
            params![
                self.gate_id,
                run_id,
                self.task_id,
                self.attempt_no,
                self.checkout_dir,
                self.gate_branch,
                self.commit,
                self.checks,
                self.sample.map(|c| encode(&c, "test counts")).transpose()?,
                self.main.as_ref().map(|m| encode(m, "main's done-test")).transpose()?,
                now
            ],
        )
        .ctx("record a recovered legacy attempt")
        .map(drop)
    }

    fn merge_entry(&self, c: &Connection, now: i64) -> Result<(), StoreError> {
        let changed = c
            .execute(
                "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                     checks_commit_sha = ?3,
                     started_at = COALESCE(started_at, ?4), done_at = ?4
                 WHERE id = ?1 AND state IN ('queued', 'checking')",
                params![self.gate_id, self.checks, self.commit, now],
            )
            .ctx("merge a recovered legacy entry")?;
        one_row(changed, "the gate entry moved")
    }

    /// Merges the task. Returns its run.
    fn merge_task(&self, c: &Connection, now: i64) -> Result<i64, StoreError> {
        query_one(
            c,
            "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3
             WHERE id = ?1 AND state = 'gate' RETURNING run_id",
            params![self.task_id, self.data, now],
            |r| r.get(0),
            "merge a recovered legacy task",
        )?
        .ok_or(StoreError::Refused("the task is not in the gate"))
    }

    fn keep_tests(&self, c: &Connection, run_id: i64, now: i64) -> Result<(), StoreError> {
        if let Some(s) = self.sample {
            c.execute(
                "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                params![run_id, now, s.passed, s.passed.saturating_add(s.failed)],
            )
            .ctx("add a test sample")?;
        }
        if let Some(test) = &self.main {
            crate::runs::put_main_test(c, run_id, test)?;
        }
        Ok(())
    }
}
