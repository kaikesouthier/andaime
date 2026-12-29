//! A new attempt takes an entry and a place, both or neither.

use super::{ATTEMPT_COLS, AttemptCarry, GateAttemptRow, attempt_from_row, progress_key, refused_none};
use crate::query::{one_row, query_one};
use crate::{GateProgress, Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};

/// The legacy progress of an entry, if its meta key is still there.
fn legacy_progress(c: &Connection, gate_id: i64) -> Result<Option<GateProgress>, StoreError> {
    let Some(text) = query_one(
        c,
        "SELECT value FROM meta WHERE key = ?1",
        [progress_key(gate_id)],
        |r| r.get::<_, String>(0),
        "read legacy gate progress",
    )?
    else {
        return Ok(None);
    };
    serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("gate progress"))
}

/// The next attempt number of `gate_id`, before it is claimed: one past the highest attempt, and
/// past any legacy progress round (so old round exec ids are never reused).
pub(crate) fn next_attempt_no(c: &Connection, gate_id: i64) -> Result<u32, StoreError> {
    let max: u32 = query_one(
        c,
        "SELECT COALESCE(MAX(attempt_no) + 1, 0) FROM gate_attempt WHERE gate_id = ?1",
        [gate_id],
        |r| r.get(0),
        "read the next attempt number",
    )?
    .unwrap_or(0);
    let legacy = legacy_progress(c, gate_id)?.map_or(0, |p| p.round.saturating_add(1));
    Ok(max.max(legacy))
}

impl Store {
    /// Claims a new attempt of a gate entry in one transaction: the entry is open, the task is in
    /// the gate, no attempt is active, the next attempt number matches `attempt_no`, and the
    /// entry's legacy progress (if any) is carried into the new row and removed. The entry moves
    /// to `checking` (keeping its original `started_at` when it had one).
    ///
    /// # Errors
    /// The write failed. A refused claim is `Ok(None)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_gate_attempt(
        &self,
        gate_id: i64,
        attempt_no: u32,
        slot: u32,
        worker: &str,
        checkout_dir: &str,
        gate_branch: &str,
        plan_fp: &str,
        env_tag: &str,
        carry: AttemptCarry,
    ) -> Result<Option<GateAttemptRow>, StoreError> {
        let place = Place {
            slot,
            worker: worker.to_owned(),
            checkout_dir: checkout_dir.to_owned(),
            gate_branch: gate_branch.to_owned(),
            plan_fp: plan_fp.to_owned(),
            env_tag: env_tag.to_owned(),
        };
        refused_none(self.db.write(move |c| claim(c, gate_id, attempt_no, &place, carry)).await)
    }
}

/// Where a new attempt is made, and by which plan.
struct Place {
    slot: u32,
    worker: String,
    checkout_dir: String,
    gate_branch: String,
    plan_fp: String,
    env_tag: String,
}

fn claim(
    c: &Connection,
    gate_id: i64,
    attempt_no: u32,
    place: &Place,
    mut carry: AttemptCarry,
) -> Result<GateAttemptRow, StoreError> {
    let now = now_ms();
    let entry = Entry::open(c, gate_id)?;
    entry.is_free(c)?;
    slot_is_free(c, entry.run_id, place.slot)?;
    if next_attempt_no(c, gate_id)? != attempt_no {
        return Err(StoreError::Refused("the attempt number changed"));
    }
    if let Some(progress) = legacy_progress(c, gate_id)? {
        carry_on(&mut carry, &progress);
    }
    let row = entry.insert_attempt(c, attempt_no, place, &carry, now)?;
    entry.mark_checking(c, now)?;
    c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop legacy progress")?;
    Ok(row)
}

/// The gate entry that is claimed.
struct Entry {
    gate_id: i64,
    run_id: i64,
    task_id: String,
}

impl Entry {
    /// Refused unless the entry is open and its task is in the gate.
    fn open(c: &Connection, gate_id: i64) -> Result<Self, StoreError> {
        let entry: Option<(i64, String, String)> = query_one(
            c,
            "SELECT run_id, task_id, state FROM gate WHERE id = ?1",
            [gate_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            "read the gate entry being claimed",
        )?;
        let Some((run_id, task_id, state)) = entry else {
            return Err(StoreError::Refused("the gate entry does not exist"));
        };
        if state != "queued" && state != "checking" {
            return Err(StoreError::Refused("the gate entry is no longer open"));
        }
        let task_state: Option<String> = query_one(
            c,
            "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
            params![task_id, run_id],
            |r| r.get(0),
            "read the task being claimed",
        )?;
        if task_state.as_deref() != Some("gate") {
            return Err(StoreError::Refused("the task is not in the gate"));
        }
        Ok(Self { gate_id, run_id, task_id })
    }

    fn is_free(&self, c: &Connection) -> Result<(), StoreError> {
        let active: Option<i64> = query_one(
            c,
            "SELECT EXISTS (SELECT 1 FROM gate_attempt
                            WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing'))",
            [self.gate_id],
            |r| r.get(0),
            "check for an active gate attempt",
        )?;
        if active.unwrap_or(0) != 0 {
            return Err(StoreError::Refused("the gate entry already has an active attempt"));
        }
        Ok(())
    }

    fn insert_attempt(
        &self,
        c: &Connection,
        attempt_no: u32,
        place: &Place,
        carry: &AttemptCarry,
        now: i64,
    ) -> Result<GateAttemptRow, StoreError> {
        query_one(
            c,
            &format!(
                "INSERT INTO gate_attempt
                   (gate_id, run_id, task_id, attempt_no, slot, worker_id, checkout_dir, gate_branch, plan_fp,
                    env_tag, state, checks, audits, no_verdicts, failures, moves, external_moves, timings,
                    created_at, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'running', '[]', ?11, ?12, ?13, ?14, ?15, '{{}}',
                         ?16, ?16)
                 RETURNING {ATTEMPT_COLS}"
            ),
            params![
                self.gate_id,
                self.run_id,
                self.task_id,
                attempt_no,
                place.slot,
                place.worker,
                place.checkout_dir,
                place.gate_branch,
                place.plan_fp,
                place.env_tag,
                carry.audits,
                carry.no_verdicts,
                carry.failures,
                carry.moves,
                carry.external_moves,
                now
            ],
            attempt_from_row,
            "insert a gate attempt",
        )?
        .ok_or(StoreError::Refused("the attempt was not inserted"))
    }

    fn mark_checking(&self, c: &Connection, now: i64) -> Result<(), StoreError> {
        let changed = c
            .execute(
                "UPDATE gate SET state = 'checking', started_at = COALESCE(started_at, ?2)
                 WHERE id = ?1 AND state IN ('queued', 'checking')",
                params![self.gate_id, now],
            )
            .ctx("mark the gate entry checking")?;
        one_row(changed, "the gate entry moved")
    }
}

fn slot_is_free(c: &Connection, run_id: i64, slot: u32) -> Result<(), StoreError> {
    let taken: Option<i64> = query_one(
        c,
        "SELECT EXISTS (SELECT 1 FROM gate_attempt
                        WHERE run_id = ?1 AND slot = ?2 AND state IN ('running', 'ready', 'landing'))",
        params![run_id, slot],
        |r| r.get(0),
        "check for an active slot",
    )?;
    if taken.unwrap_or(0) != 0 {
        return Err(StoreError::Refused("the gate slot is already in use"));
    }
    Ok(())
}

/// Counts what the entry went through before it had attempts.
fn carry_on(carry: &mut AttemptCarry, progress: &GateProgress) {
    carry.failures = carry.failures.saturating_add(progress.failures);
    carry.moves = carry.moves.saturating_add(progress.moves);
    carry.external_moves = carry.external_moves.saturating_add(progress.moves);
    carry.audits = carry.audits.saturating_add(progress.audits);
    carry.no_verdicts = carry.no_verdicts.saturating_add(progress.no_verdicts);
}

#[cfg(test)]
#[path = "claim_tests.rs"]
mod tests;
