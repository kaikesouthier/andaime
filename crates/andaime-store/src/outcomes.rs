//! A project's outcomes: what the finished product must do, in a customer's words, the proofs the
//! machine runs to see whether it does, and what those runs found.
//!
//! An outcome belongs to its project, not to a run. Whether it works is never stored: it is read
//! from its last run on main ([`Store::last_proof_runs`]), so nobody can set it. Proofs and the
//! recipe (how the product is built and started) only gain versions; their content is the
//! controller's business and is kept as JSON.

mod proofs;
mod runs;
mod work;

pub use proofs::ProofNow;
pub use runs::{NewProofRun, ProofResult, ProofRunRow};
pub(crate) use work::outcome_of;

use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, UnknownValue, json_column, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};

text_enum! {
    /// Whether the machine works on an outcome. Whether it *works* is computed.
    pub enum OutcomeState {
        /// To be made to work, and to be kept working.
        Active = "active",
        /// Waits for something only the owner has.
        Waits = "waits",
        /// Its approaches failed. It is tried again after a pause, or when the owner says so.
        Stuck = "stuck",
        /// The owner does not want it any more.
        Retired = "retired",
    }
}

/// One thing that must be true, seen from outside.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutcomeStep {
    pub says: String,
    /// The public words, addresses and options it uses. Builders see them.
    pub names: Vec<String>,
    /// `front`: as a customer sees it. `second`: asked of the data or the outside service.
    pub door: String,
    /// It is asked after the whole product was restarted.
    pub after_restart: bool,
    /// What must work before this step can, besides what the whole outcome needs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
}

impl OutcomeStep {
    /// Whether it is asked of the data or the outside service. A step that names no door is seen from the front.
    #[must_use]
    pub fn behind(&self) -> bool {
        self.door == "second"
    }

    /// What it asks, without the names its builders are told: a test fits as long as this stays.
    #[must_use]
    pub fn asks(&self) -> (&str, bool, bool) {
        (&self.says, self.behind(), self.after_restart)
    }
}

/// The kind of an outcome that only a person can judge: how it looks and feels.
pub const APPROVAL: &str = "approval";

/// What the owner said of an outcome of the kind [`APPROVAL`]. Only [`Store::set_owner_look`] writes
/// it: it never comes with an outcome's words.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OwnerLook {
    /// When they were asked about it as it is now. 0: not yet.
    pub asked: i64,
    /// Main's commit when they said yes.
    pub yes: Option<String>,
    /// What they want to be different, until that is work.
    pub change: String,
}

impl OwnerLook {
    /// Whether nothing but their look is missing: they were asked and did not answer.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.asked > 0 && self.yes.is_none() && self.change.is_empty()
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// An outcome's words.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutcomeData {
    /// One sentence in a customer's words.
    pub says: String,
    /// `journey`, `list`, `guard`, `measure` or `approval`.
    pub kind: String,
    /// The outcomes that must work first.
    pub needs: Vec<String>,
    /// The words of the goal it comes from.
    pub source: String,
    /// The outside services a stand-in plays.
    pub stand_ins: Vec<String>,
    /// What cannot be proven here.
    pub not_here: Vec<String>,
    /// What the owner said when it waited for them.
    pub answer: String,
    /// What the brief leaves open about it, each as a question with the answer that holds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumed: Vec<String>,
    pub steps: Vec<OutcomeStep>,
    #[serde(skip_serializing_if = "OwnerLook::is_empty")]
    pub look: OwnerLook,
}

impl OutcomeData {
    /// Whether only a person can judge it.
    #[must_use]
    pub fn is_approval(&self) -> bool {
        self.kind == APPROVAL
    }

    /// What must work before the first `steps` of its steps can.
    pub fn needs_of(&self, steps: u32) -> impl Iterator<Item = &String> {
        self.needs.iter().chain(self.steps.iter().take(steps as usize).flat_map(|s| &s.needs))
    }

    /// Whether both ask for the same: what a step waits for is no part of that.
    fn asks_the_same(&self, other: &Self) -> bool {
        let says = |s: &OutcomeStep| OutcomeStep { needs: Vec::new(), ..s.clone() };
        self.steps.iter().map(says).eq(other.steps.iter().map(says))
    }

    /// What must work before all of it can.
    pub fn all_needs(&self) -> impl Iterator<Item = &String> {
        self.needs_of(u32::MAX)
    }
}

/// An outcome as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutcomeRow {
    pub project: String,
    pub id: String,
    /// The first one that does not work is planned first.
    pub rank: i64,
    pub state: OutcomeState,
    /// Why it waits or is stuck.
    pub why: String,
    pub data: OutcomeData,
    /// The most steps that ever were true in a row on main.
    pub best: u32,
    /// Which approach is tried, from 1.
    pub approach: u32,
    /// Since when pieces of work count against this approach.
    pub mark_at: i64,
    pub updated_at: i64,
}

impl OutcomeRow {
    /// How many steps it has.
    #[must_use]
    pub fn steps(&self) -> u32 {
        u32::try_from(self.data.steps.len()).unwrap_or(u32::MAX)
    }
}

const OUTCOME_COLS: &str = "project, id, rank, state, why, data, best, approach, mark_at, updated_at";

fn outcome_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutcomeRow> {
    Ok(OutcomeRow {
        project: r.get(0)?,
        id: r.get(1)?,
        rank: r.get(2)?,
        state: r.get(3)?,
        why: r.get(4)?,
        data: json_column(r, 5)?,
        best: r.get(6)?,
        approach: r.get(7)?,
        mark_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

impl Store {
    /// The project's outcomes, in order, retired ones included.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn outcomes(&self, project: &str) -> Result<Vec<OutcomeRow>, StoreError> {
        let project = project.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {OUTCOME_COLS} FROM outcomes WHERE project = ?1 ORDER BY rank, id"),
                    [project],
                    outcome_row,
                    ("prepare outcomes", "list outcomes"),
                )
            })
            .await
    }

    /// Adds an outcome, or changes the words and the place of one. What was reached so far is
    /// kept unless its steps ask for something else now: then the count starts over. The owner's answer is kept too
    /// unless a new one comes with it, and what they said of its looks as long as the words are the same.
    ///
    /// # Errors
    /// The write failed.
    pub async fn put_outcome(
        &self,
        project: &str,
        id: &str,
        rank: i64,
        mut data: OutcomeData,
    ) -> Result<(), StoreError> {
        let (project, id) = (project.to_owned(), id.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let old: Option<OutcomeData> = query_one(
                    c,
                    "SELECT data FROM outcomes WHERE project = ?1 AND id = ?2",
                    params![project, id],
                    |r| json_column(r, 0),
                    "read an outcome",
                )?;
                if let Some(old) = old.as_ref().filter(|_| data.answer.is_empty()) {
                    data.answer.clone_from(&old.answer);
                }
                let same = |old: &&OutcomeData| {
                    data.is_approval()
                        && (&old.says, &old.answer) == (&data.says, &data.answer)
                        && old.asks_the_same(&data)
                };
                data.look = old.as_ref().filter(same).map(|old| old.look.clone()).unwrap_or_default();
                let text = serde_json::to_string(&data).map_err(|_| StoreError::Encode("an outcome"))?;
                c.execute(
                    "INSERT INTO outcomes (project, id, rank, state, data, mark_at, updated_at)
                     VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?5)
                     ON CONFLICT (project, id) DO UPDATE SET rank = excluded.rank, data = excluded.data,
                         updated_at = excluded.updated_at",
                    params![project, id, rank, text, now],
                )
                .ctx("write an outcome")?;
                if old.is_some_and(|old| !old.asks_the_same(&data)) {
                    c.execute(
                        "UPDATE outcomes SET best = 0, approach = 1, mark_at = ?3 WHERE project = ?1 AND id = ?2",
                        params![project, id, now],
                    )
                    .ctx("start an outcome over")?;
                }
                Ok(())
            })
            .await
    }

    /// Says whether the machine works on an outcome, and why not. One made active starts with a
    /// first approach again. `false`: there is no such outcome, or it is in this state already.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_outcome_state(
        &self,
        project: &str,
        id: &str,
        state: OutcomeState,
        why: &str,
    ) -> Result<bool, StoreError> {
        let (project, id, why) = (project.to_owned(), id.to_owned(), why.to_owned());
        self.db
            .write(move |c| {
                let over = state == OutcomeState::Active;
                c.execute(
                    "UPDATE outcomes SET state = ?3, why = ?4, updated_at = ?5,
                         approach = CASE WHEN ?6 THEN 1 ELSE approach END,
                         mark_at = CASE WHEN ?6 THEN ?5 ELSE mark_at END
                     WHERE project = ?1 AND id = ?2 AND state != ?3",
                    params![project, id, state, why, now_ms(), over],
                )
                .ctx("set an outcome's state")
                .map(|n| n > 0)
            })
            .await
    }

    /// Works again on an outcome that is stuck, where the work on it ended: `another`, with one approach
    /// more. `false`: there is no such outcome, or it is not stuck.
    ///
    /// # Errors
    /// The write failed.
    pub async fn take_up_outcome(&self, project: &str, id: &str, another: bool) -> Result<bool, StoreError> {
        let (project, id) = (project.to_owned(), id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE outcomes SET state = 'active', why = '', approach = approach + ?3, mark_at = ?4,
                         updated_at = ?4 WHERE project = ?1 AND id = ?2 AND state = 'stuck'",
                    params![project, id, another, now_ms()],
                )
                .ctx("take an outcome up again")
                .map(|n| n > 0)
            })
            .await
    }

    /// Keeps what the owner said of an outcome that only they can judge, or that they were asked.
    /// `false`: there is no such outcome.
    ///
    /// # Errors
    /// The write failed or the row is corrupt.
    pub async fn set_owner_look(&self, project: &str, id: &str, look: OwnerLook) -> Result<bool, StoreError> {
        let (project, id) = (project.to_owned(), id.to_owned());
        self.db
            .write(move |c| {
                let data: Option<OutcomeData> = query_one(
                    c,
                    "SELECT data FROM outcomes WHERE project = ?1 AND id = ?2",
                    params![project, id],
                    |r| json_column(r, 0),
                    "read an outcome",
                )?;
                let Some(data) = data.filter(OutcomeData::is_approval) else { return Ok(false) };
                let text = serde_json::to_string(&OutcomeData { look, ..data })
                    .map_err(|_| StoreError::Encode("an outcome"))?;
                c.execute(
                    "UPDATE outcomes SET data = ?3, updated_at = ?4 WHERE project = ?1 AND id = ?2",
                    params![project, id, text, now_ms()],
                )
                .ctx("keep the owner's look")
                .map(|n| n > 0)
            })
            .await
    }

    /// The owner said what an outcome waited for, or what it is stuck at: it is worked on from now, with those words.
    /// `false`: there is no such outcome, or it is neither.
    ///
    /// # Errors
    /// The write failed or the row is corrupt.
    pub async fn answer_outcome(&self, project: &str, id: &str, answer: &str) -> Result<bool, StoreError> {
        let (project, id, answer) = (project.to_owned(), id.to_owned(), answer.to_owned());
        self.db
            .write(move |c| {
                let data: Option<OutcomeData> = query_one(
                    c,
                    "SELECT data FROM outcomes WHERE project = ?1 AND id = ?2 AND state IN ('waits', 'stuck')",
                    params![project, id],
                    |r| json_column(r, 0),
                    "read an outcome that waits",
                )?;
                let Some(data) = data else { return Ok(false) };
                let text = serde_json::to_string(&OutcomeData { answer, ..data })
                    .map_err(|_| StoreError::Encode("an outcome"))?;
                c.execute(
                    "UPDATE outcomes SET state = 'active', why = '', data = ?3, approach = 1, mark_at = ?4,
                         updated_at = ?4 WHERE project = ?1 AND id = ?2",
                    params![project, id, text, now_ms()],
                )
                .ctx("keep the owner's answer")
                .map(|n| n > 0)
            })
            .await
    }

    /// A step of an outcome became true on main that never was before (`best`), or all of them
    /// are: work on it counts from here again.
    ///
    /// # Errors
    /// The write failed.
    pub async fn outcome_reached(&self, project: &str, id: &str, best: u32) -> Result<(), StoreError> {
        let (project, id) = (project.to_owned(), id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE outcomes SET best = MAX(best, ?3), approach = 1, mark_at = ?4, updated_at = ?4
                     WHERE project = ?1 AND id = ?2",
                    params![project, id, best, now_ms()],
                )
                .ctx("note a new step")
                .map(drop)
            })
            .await
    }

    /// Nothing of the product is there: no outcome of `project` ever worked.
    ///
    /// # Errors
    /// The write failed.
    pub async fn outcomes_begin_anew(&self, project: &str) -> Result<(), StoreError> {
        let project = project.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE outcomes SET best = 0, updated_at = ?2 WHERE project = ?1 AND best > 0",
                    params![project, now_ms()],
                )
                .ctx("forget what worked")
                .map(drop)
            })
            .await
    }

    /// The approach tried so far does not lead there: the next one starts now.
    ///
    /// # Errors
    /// The write failed.
    pub async fn outcome_new_approach(&self, project: &str, id: &str) -> Result<(), StoreError> {
        let (project, id) = (project.to_owned(), id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE outcomes SET approach = approach + 1, mark_at = ?3, updated_at = ?3
                     WHERE project = ?1 AND id = ?2",
                    params![project, id, now_ms()],
                )
                .ctx("start another approach")
                .map(drop)
            })
            .await
    }
}

#[cfg(test)]
#[path = "outcomes_tests.rs"]
mod tests;
