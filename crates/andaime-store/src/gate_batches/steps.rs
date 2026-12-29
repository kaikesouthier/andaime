//! The steps of a batch: a member is merged or left out, the checks run, and it is ready or fails.

use super::create::{insert_member, new_member};
use super::{BatchBinding, BatchLeftOut, BatchTimings, Constructing, ENTRY_COLS, encode, entry_from_row, refused_none};
use crate::query::{query_all, query_one};
use crate::{GateCheck, MainTest, Sql, Store, StoreError, TestCounts, now_ms};
use rusqlite::params;

impl Store {
    /// Durably records the branch for `step` before the worker's merge call (audit P0-09):
    /// conditional on the batch still constructing at exactly `step` with no pending branch. The
    /// previous step branch is shifted into `prev_branch`.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_begin_step(&self, batch_id: i64, step: u32, branch: &str) -> Result<bool, StoreError> {
        let branch = branch.to_owned();
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET prev_branch = branch, branch = ?2, branch_pending = 1
                         WHERE id = ?1 AND state = 'constructing' AND step = ?3 AND branch_pending = 0",
                        params![batch_id, branch, step],
                    )
                    .ctx("record a batch step branch")?;
                Ok(n == 1)
            })
            .await
    }

    /// Records a verified merge step: conditional on the batch constructing at `from_step` with
    /// the exact `branch` recorded by [`Store::gate_batch_begin_step`] still pending. Advances
    /// `step` to `from_step + 1`, stores the head/tree and clears `branch_pending`.
    ///
    /// # Errors
    /// The write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_batch_record_step(
        &self,
        batch_id: i64,
        from_step: u32,
        head_sha: &str,
        branch: &str,
        tree_sha: &str,
        worker: &str,
    ) -> Result<bool, StoreError> {
        let (head_sha, branch, tree_sha, worker) =
            (head_sha.to_owned(), branch.to_owned(), tree_sha.to_owned(), worker.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_batch SET step = ?2, head_sha = ?3, tree_sha = ?4, branch = ?5,
                             branch_pending = 0, worker_id = ?6, started_at = COALESCE(started_at, ?7)
                         WHERE id = ?1 AND state = 'constructing' AND step = ?8 AND branch_pending = 1
                           AND branch = ?5",
                        params![
                            batch_id,
                            from_step.saturating_add(1),
                            head_sha,
                            tree_sha,
                            branch,
                            worker,
                            now,
                            from_step
                        ],
                    )
                    .ctx("record a verified batch step")?;
                Ok(n == 1)
            })
            .await
    }

    /// A constructing batch goes on without the member at `step`, which could not be merged: the first
    /// spare that may still be a member comes in at the end, and the step begins anew with whoever is there
    /// now. False, and nothing changed, when nobody would be left, or the batch is not at this step with
    /// this member.
    ///
    /// # Errors
    /// The binding record cannot be read or encoded, or the write failed.
    pub async fn gate_batch_leave_out(&self, batch_id: i64, step: u32, left: BatchLeftOut) -> Result<bool, StoreError> {
        let write = self.db.write(move |c| {
            let Constructing { run_id, base_sha, step: at, mut binding } = Constructing::read(c, batch_id)?;
            let entries = query_all(
                c,
                &format!("SELECT {ENTRY_COLS} FROM gate_batch_entry WHERE batch_id = ?1 ORDER BY rank, gate_id"),
                [batch_id],
                entry_from_row,
                ("prepare batch entries to part", "list batch entries to part"),
            )?;
            let member = usize::try_from(step).ok().and_then(|step| entries.get(step));
            if at != step || member.is_none_or(|m| m.attempt_id != left.attempt_id) {
                return Err(StoreError::Refused("the batch is not at this member"));
            }
            let mut comes = None;
            while comes.is_none() && !binding.spares.is_empty() {
                match new_member(c, run_id, &binding.spares.remove(0)) {
                    Ok(found) => comes = Some(found),
                    Err(StoreError::Refused(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            if comes.is_none() && entries.len() == 1 {
                return Err(StoreError::Refused("the batch has no other member"));
            }
            c.execute(
                "DELETE FROM gate_batch_entry WHERE batch_id = ?1 AND attempt_id = ?2",
                params![batch_id, left.attempt_id],
            )
            .ctx("leave a member out of a batch")?;
            binding.members.retain(|m| m.attempt_id != left.attempt_id);
            binding.left_out.push(left);
            if let Some((head, member)) = comes {
                // A rank names one member for good, for its merge is known by it.
                let ever = u32::try_from(binding.members.len() + binding.left_out.len()).unwrap_or(u32::MAX);
                let last = entries.last().map_or(0, |e| e.rank.saturating_add(1));
                insert_member(c, batch_id, &base_sha, &(ever.max(last), head), &member)?;
                binding.members.push(member);
            }
            let binding = encode(&binding, "batch binding")?;
            c.execute(
                "UPDATE gate_batch SET binding = ?2, branch_pending = 0,
                     branch = CASE WHEN branch_pending = 1 THEN prev_branch ELSE branch END
                 WHERE id = ?1",
                params![batch_id, binding],
            )
            .ctx("go on with a batch without a member")?;
            Ok(())
        });
        Ok(refused_none(write.await)?.is_some())
    }

    /// Moves a constructing batch whose last step is merged (no pending branch) to `checking`,
    /// storing the queued integration checks.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn gate_batch_begin_checks(&self, batch_id: i64, checks: &[GateCheck]) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'checking', checks = ?2
                         WHERE id = ?1 AND state = 'constructing' AND step > 0 AND branch_pending = 0",
                        params![batch_id, checks],
                    )
                    .ctx("start batch integration checks")?;
                Ok(n == 1)
            })
            .await
    }

    /// Marks a `checking` batch `ready`: stores its integration checks, final combined tree,
    /// project done-test counts/verdict and timings, and updates the binding record's batch-tree
    /// fields. Returns false when the batch is no longer checking.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_batch_ready(
        &self,
        batch_id: i64,
        checks: &[GateCheck],
        tree_sha: &str,
        sample: Option<TestCounts>,
        main_test: Option<&MainTest>,
        timings: &BatchTimings,
    ) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let tree_sha = tree_sha.to_owned();
        let sample = sample.map(|c| encode(&c, "test counts")).transpose()?;
        let main_test = main_test.map(|m| encode(m, "main's done-test")).transpose()?;
        let timings = encode(timings, "batch timings")?;
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let row: Option<(Option<String>, String)> = query_one(
                    c,
                    "SELECT head_sha, binding FROM gate_batch WHERE id = ?1 AND state = 'checking'",
                    [batch_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read the batch being readied",
                )?;
                let Some((head_sha, binding_text)) = row else {
                    return Err(StoreError::Refused("the batch is no longer checking"));
                };
                let mut binding: BatchBinding =
                    serde_json::from_str(&binding_text).map_err(|_| StoreError::Encode("batch binding"))?;
                let verdict_commit: Option<String> =
                    main_test.as_deref().and_then(|t| serde_json::from_str::<MainTest>(t).ok()).map(|m| m.commit);
                binding.checks_commit_sha = head_sha;
                binding.checks_tree_sha = Some(tree_sha.clone());
                binding.main_test_commit = verdict_commit;
                let binding = encode(&binding, "batch binding")?;
                let n = c
                    .execute(
                        "UPDATE gate_batch
                         SET state = 'ready', checks = ?2, tree_sha = ?3, sample = ?4, main_test = ?5,
                             timings = ?6, binding = ?7, ready_at = ?8
                         WHERE id = ?1 AND state = 'checking'",
                        params![batch_id, checks, tree_sha, sample, main_test, timings, binding, now],
                    )
                    .ctx("mark a batch ready")?;
                if n != 1 {
                    return Err(StoreError::Refused("the batch is no longer checking"));
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => Ok(true),
            Err(StoreError::Refused(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Supersedes an active batch (invalidated, stale or cancelled): the state becomes
    /// `superseded` and member attempts stay `ready`. Returns false when the
    /// batch was already terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_supersede(&self, batch_id: i64, reason: &str) -> Result<bool, StoreError> {
        let reason = reason.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'superseded', reason = ?2, ended_at = ?3
                         WHERE id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                        params![batch_id, reason, now],
                    )
                    .ctx("supersede a gate batch")?;
                Ok(n == 1)
            })
            .await
    }

    /// Fails an active batch; its members stay `ready`. Returns false when the batch was already
    /// terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_fail(&self, batch_id: i64, reason: &str) -> Result<bool, StoreError> {
        let reason = reason.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'failed', reason = ?2, ended_at = ?3
                         WHERE id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                        params![batch_id, reason, now],
                    )
                    .ctx("fail a gate batch")?;
                Ok(n == 1)
            })
            .await
    }

    /// Moves a `ready` batch to `landing` under the landing lock.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_landing(&self, batch_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute("UPDATE gate_batch SET state = 'landing' WHERE id = ?1 AND state = 'ready'", [batch_id])
                    .ctx("mark a gate batch landing")?;
                Ok(n == 1)
            })
            .await
    }

    /// Puts a `landing` batch back to `ready` (a failed CAS before books).
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_back_to_ready(&self, batch_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute("UPDATE gate_batch SET state = 'ready' WHERE id = ?1 AND state = 'landing'", [batch_id])
                    .ctx("put a gate batch back to ready")?;
                Ok(n == 1)
            })
            .await
    }

    /// Stores a batch's timings while it is active.
    ///
    /// # Errors
    /// The timings cannot be encoded, or the write failed.
    pub async fn gate_batch_timings(&self, batch_id: i64, timings: &BatchTimings) -> Result<bool, StoreError> {
        let timings = encode(timings, "batch timings")?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET timings = ?2
                         WHERE id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                        params![batch_id, timings],
                    )
                    .ctx("store batch timings")?;
                Ok(n == 1)
            })
            .await
    }
}

#[cfg(test)]
#[path = "steps_tests.rs"]
mod tests;
