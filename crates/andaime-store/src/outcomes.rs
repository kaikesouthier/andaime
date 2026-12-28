//! A project's outcomes: what the finished product must do, in a customer's words, the proofs the
//! machine runs to see whether it does, and what those runs found.
//!
//! An outcome belongs to its project, not to a run. Whether it works is never stored: it is read
//! from its last run on main ([`Store::last_proof_runs`]), so nobody can set it. Proofs and the
//! recipe (how the product is built and started) only gain versions; their content is the
//! controller's business and is kept as JSON.

use crate::query::{query_all, query_one, query_value};
use crate::tasks::{TASK_COLS, task_from_row};
use crate::{Sql, Store, StoreError, TaskRow, UnknownValue, json_column, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// The outcome a project's recipe is kept under, among the proofs.
const RECIPE: &str = "";
/// The runs of an outcome that keep the product's output; older ones keep their result.
const LOGS_KEPT: i64 = 40;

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

text_enum! {
    /// How a run of a proof ended.
    pub enum ProofResult {
        /// Every step was true.
        Green = "green",
        /// The product could not be built or started.
        NotStarted = "not_started",
        /// The step could not be carried out: no such page, field or button.
        CouldNotAct = "could_not_act",
        /// The step was carried out and its result is wrong.
        Wrong = "wrong",
        /// The proof itself failed: it says nothing about the product.
        Broken = "broken",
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

/// A run of a proof to store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewProofRun {
    pub project: String,
    pub outcome: String,
    pub proof: u32,
    pub recipe: u32,
    pub commit: String,
    pub worker: String,
    /// The task whose branch it ran on; `None` on main.
    pub task: Option<String>,
    pub result: ProofResult,
    /// How many steps were true, in a row from the first.
    pub green: u32,
    /// What the first other step found, for the one who repairs it.
    pub detail: String,
    /// The end of the product's output.
    pub log: String,
    /// When its commit was checked out: what landed later is not in it.
    pub began: i64,
    pub ms: i64,
}

/// A stored run of a proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofRunRow {
    pub id: i64,
    pub run: NewProofRun,
    pub at: i64,
}

const OUTCOME_COLS: &str = "project, id, rank, state, why, data, best, approach, mark_at, updated_at";
const RUN_COLS: &str =
    "id, project, outcome, proof, recipe, commit_sha, worker, task, result, green, detail, log, began, ms, at";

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

fn run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProofRunRow> {
    Ok(ProofRunRow {
        id: r.get(0)?,
        run: NewProofRun {
            project: r.get(1)?,
            outcome: r.get(2)?,
            proof: r.get(3)?,
            recipe: r.get(4)?,
            commit: r.get(5)?,
            worker: r.get(6)?,
            task: r.get(7)?,
            result: r.get(8)?,
            green: r.get(9)?,
            detail: r.get(10)?,
            log: r.get(11)?,
            began: r.get(12)?,
            ms: r.get(13)?,
        },
        at: r.get(14)?,
    })
}

/// The proof an outcome has now, in short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofNow {
    pub version: u32,
    /// How many wrong products it was tried on and noticed.
    pub faults: u32,
}

fn version(c: &Connection, project: &str, outcome: &str) -> Result<Option<(u32, Value)>, StoreError> {
    query_one(
        c,
        "SELECT version, body FROM proofs WHERE project = ?1 AND outcome = ?2 ORDER BY version DESC LIMIT 1",
        params![project, outcome],
        |r| Ok((r.get(0)?, json_column(r, 1)?)),
        "read a proof",
    )
}

/// For each outcome, its last run on main. The runs are read in their index alone, where only the end
/// of each outcome's part is looked at, and of the proofs only those that were taken away.
const LAST_RUNS: &str = "SELECT {RUN_COLS} FROM proof_runs WHERE id IN (
     SELECT (SELECT r.id FROM proof_runs r INDEXED BY proof_runs_on_main
             WHERE r.project = ?1 AND r.outcome = o.outcome AND r.task IS NULL
               AND r.proof > coalesce((SELECT MAX(version) FROM proofs
                                       WHERE project = ?1 AND outcome = o.outcome AND body = 'null'), 0)
             ORDER BY r.id DESC LIMIT 1)
     FROM (SELECT DISTINCT outcome FROM proof_runs INDEXED BY proof_runs_on_main
           WHERE project = ?1 AND task IS NULL) o)";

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

    /// The owner said what an outcome waited for: it is worked on from now, with those words.
    /// `false`: there is no such outcome, or it does not wait.
    ///
    /// # Errors
    /// The write failed or the row is corrupt.
    pub async fn answer_outcome(&self, project: &str, id: &str, answer: &str) -> Result<bool, StoreError> {
        let (project, id, answer) = (project.to_owned(), id.to_owned(), answer.to_owned());
        self.db
            .write(move |c| {
                let data: Option<OutcomeData> = query_one(
                    c,
                    "SELECT data FROM outcomes WHERE project = ?1 AND id = ?2 AND state = 'waits'",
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

    /// Stores a proof's next version, or the recipe's (`outcome` is `None`), and returns its
    /// number. The same content as now adds none.
    ///
    /// # Errors
    /// The write failed.
    pub async fn put_proof(
        &self,
        project: &str,
        outcome: Option<&str>,
        body: Value,
        author: &str,
    ) -> Result<u32, StoreError> {
        let (project, author) = (project.to_owned(), author.to_owned());
        let outcome = outcome.unwrap_or(RECIPE).to_owned();
        self.db
            .write(move |c| {
                let last = match version(c, &project, &outcome)? {
                    Some((n, same)) if same == body => return Ok(n),
                    Some((n, _)) => n,
                    None => 0,
                };
                let next = last.saturating_add(1);
                c.execute(
                    "INSERT INTO proofs (project, outcome, version, body, author, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![project, outcome, next, body.to_string(), author, now_ms()],
                )
                .ctx("add a proof")?;
                Ok(next)
            })
            .await
    }

    /// An outcome's proof as it is now, or the project's recipe (`outcome` is `None`), with its
    /// version.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn proof(&self, project: &str, outcome: Option<&str>) -> Result<Option<(u32, Value)>, StoreError> {
        let (project, outcome) = (project.to_owned(), outcome.unwrap_or(RECIPE).to_owned());
        self.db.read(move |c| Ok(version(c, &project, &outcome)?.filter(|(_, body)| !body.is_null()))).await
    }

    /// The project's recipe as it was in `version`.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn recipe_at(&self, project: &str, version: u32) -> Result<Option<Value>, StoreError> {
        let project = project.to_owned();
        let found = self.db.read(move |c| {
            query_one(
                c,
                "SELECT body FROM proofs WHERE project = ?1 AND outcome = ?2 AND version = ?3",
                params![project, RECIPE, version],
                |r| json_column(r, 0),
                "read an earlier recipe",
            )
        });
        Ok(found.await?.filter(|body: &Value| !body.is_null()))
    }

    /// Which outcomes of the project have a proof now, with its version and how many wrong products
    /// it was tried on. The project's recipe is under the empty name.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn proofs_now(&self, project: &str) -> Result<HashMap<String, ProofNow>, StoreError> {
        let project = project.to_owned();
        let all: Vec<(String, ProofNow)> = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT p.outcome, p.version, json_array_length(p.body, '$.pretend.faults') FROM proofs p
                     WHERE p.project = ?1 AND p.body != 'null'
                       AND p.version = (SELECT max(version) FROM proofs WHERE project = ?1 AND outcome = p.outcome)",
                    [project],
                    |r| {
                        Ok((r.get(0)?, ProofNow { version: r.get(1)?, faults: r.get::<_, Option<_>>(2)?.unwrap_or(0) }))
                    },
                    ("prepare the proofs", "list the proofs"),
                )
            })
            .await?;
        Ok(all.into_iter().collect())
    }

    /// The proof that was taken away from an outcome, as it was, and when that happened. `None`: it has
    /// one, or never had any.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn dropped_proof(&self, project: &str, outcome: &str) -> Result<Option<(i64, Value)>, StoreError> {
        let (project, outcome) = (project.to_owned(), outcome.to_owned());
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT now.at, was.body FROM proofs now JOIN proofs was
                       ON was.project = now.project AND was.outcome = now.outcome AND was.version = now.version - 1
                     WHERE now.project = ?1 AND now.outcome = ?2 AND now.body = 'null'
                       AND now.version = (SELECT max(version) FROM proofs WHERE project = ?1 AND outcome = ?2)",
                    params![project, outcome],
                    |r| Ok((r.get(0)?, json_column(r, 1)?)),
                    "read a dropped proof",
                )
            })
            .await
    }

    /// Takes the proof of an outcome away, whose words it does not fit any more. Its versions stay.
    ///
    /// # Errors
    /// The write failed.
    pub async fn drop_proof(&self, project: &str, outcome: &str, author: &str) -> Result<(), StoreError> {
        if self.proof(project, Some(outcome)).await?.is_none() {
            return Ok(());
        }
        self.put_proof(project, Some(outcome), Value::Null, author).await.map(drop)
    }

    /// Stores what a run of a proof found, and returns its number.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_proof_run(&self, run: NewProofRun) -> Result<i64, StoreError> {
        self.db
            .write(move |c| {
                let id = query_value(
                    c,
                    "INSERT INTO proof_runs (project, outcome, proof, recipe, commit_sha, worker, task, result, green,
                                             detail, log, began, ms, at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14) RETURNING id",
                    params![
                        run.project,
                        run.outcome,
                        run.proof,
                        run.recipe,
                        run.commit,
                        run.worker,
                        run.task,
                        run.result,
                        run.green,
                        run.detail,
                        run.log,
                        run.began,
                        run.ms,
                        now_ms()
                    ],
                    |r| r.get(0),
                    "add a proof run",
                )?;
                c.execute(
                    "UPDATE proof_runs SET log = '' WHERE log != '' AND id IN (
                         SELECT id FROM proof_runs WHERE project = ?1 AND outcome = ?2 ORDER BY id DESC LIMIT -1 OFFSET ?3)",
                    params![run.project, run.outcome, LOGS_KEPT],
                )
                .ctx("drop old proof logs")?;
                Ok(id)
            })
            .await
    }

    /// The last run of every outcome of the project on main, by outcome. What a proof found that was taken
    /// away since says nothing any more.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn last_proof_runs(&self, project: &str) -> Result<HashMap<String, ProofRunRow>, StoreError> {
        let project = project.to_owned();
        self.db
            .read(move |c| {
                let rows = query_all(
                    c,
                    &LAST_RUNS.replace("{RUN_COLS}", RUN_COLS),
                    [project],
                    run_row,
                    ("prepare the last proof runs", "list the last proof runs"),
                )?;
                Ok(rows.into_iter().map(|r| (r.run.outcome.clone(), r)).collect())
            })
            .await
    }

    /// The runs on a task's branch, oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn proof_runs_of_task(&self, task: &str) -> Result<Vec<ProofRunRow>, StoreError> {
        let task = task.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {RUN_COLS} FROM proof_runs WHERE task = ?1 ORDER BY id"),
                    [task],
                    run_row,
                    ("prepare a task's proof runs", "list a task's proof runs"),
                )
            })
            .await
    }

    /// The runs of an outcome on main after `since`, oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn proof_runs_on_main(
        &self,
        project: &str,
        outcome: &str,
        since: i64,
    ) -> Result<Vec<ProofRunRow>, StoreError> {
        let (project, outcome) = (project.to_owned(), outcome.to_owned());
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {RUN_COLS} FROM proof_runs
                         WHERE project = ?1 AND outcome = ?2 AND task IS NULL AND at > ?3 ORDER BY id"
                    ),
                    params![project, outcome, since],
                    run_row,
                    ("prepare an outcome's proof runs", "list an outcome's proof runs"),
                )
            })
            .await
    }

    /// The last run of an outcome on main that found at least `green` of its steps working.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn last_good_run(
        &self,
        project: &str,
        outcome: &str,
        green: u32,
    ) -> Result<Option<ProofRunRow>, StoreError> {
        let (project, outcome) = (project.to_owned(), outcome.to_owned());
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!(
                        "SELECT {RUN_COLS} FROM proof_runs
                         WHERE project = ?1 AND outcome = ?2 AND task IS NULL AND green >= ?3 AND result != 'broken'
                         ORDER BY id DESC LIMIT 1"
                    ),
                    params![project, outcome, green],
                    run_row,
                    "read an outcome's last good run",
                )
            })
            .await
    }

    /// The last run of an outcome on main that says something about the product: it started, and the proof
    /// did not fail by itself.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn last_telling_run(&self, project: &str, outcome: &str) -> Result<Option<ProofRunRow>, StoreError> {
        let (project, outcome) = (project.to_owned(), outcome.to_owned());
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!(
                        "SELECT {RUN_COLS} FROM proof_runs
                         WHERE project = ?1 AND outcome = ?2 AND task IS NULL AND result NOT IN ('not_started', 'broken')
                         ORDER BY id DESC LIMIT 1"
                    ),
                    params![project, outcome],
                    run_row,
                    "read what an outcome's proof said last",
                )
            })
            .await
    }

    /// Who worked on the tasks of an outcome in a run: each task's id with an agent, once.
    ///
    /// # Errors
    /// The read failed.
    pub async fn outcome_agents(&self, run_id: i64, outcome: &str) -> Result<Vec<(String, String)>, StoreError> {
        let outcome = outcome.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT DISTINCT task_id, agent_id FROM agent_sessions
                     WHERE task_id IN (SELECT id FROM tasks WHERE outcome = ?1 AND run_id = ?2)
                     ORDER BY task_id, agent_id",
                    params![outcome, run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare an outcome's agents", "list an outcome's agents"),
                )
            })
            .await
    }

    /// The tasks of a run that work on outcomes, by outcome, each list as [`Store::outcome_tasks`].
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn tasks_by_outcome(&self, run_id: i64) -> Result<HashMap<String, Vec<TaskRow>>, StoreError> {
        let all = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS}, outcome FROM tasks WHERE outcome IS NOT NULL AND run_id = ?1 ORDER BY seq"
                    ),
                    [run_id],
                    |r| Ok((r.get::<_, String>("outcome")?, task_from_row(r)?)),
                    ("prepare the outcomes' tasks", "list the outcomes' tasks"),
                )
            })
            .await?;
        let mut by: HashMap<String, Vec<TaskRow>> = HashMap::new();
        for (outcome, task) in all {
            by.entry(outcome).or_default().push(task);
        }
        Ok(by)
    }

    /// The tasks of a run that work on an outcome, oldest first, without their dependencies.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn outcome_tasks(&self, run_id: i64, outcome: &str) -> Result<Vec<TaskRow>, StoreError> {
        let outcome = outcome.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE outcome = ?1 AND run_id = ?2 ORDER BY seq"),
                    params![outcome, run_id],
                    task_from_row,
                    ("prepare an outcome's tasks", "list an outcome's tasks"),
                )
            })
            .await
    }
}

/// The outcome the tasks a batch replaces work on, if any.
pub(crate) fn outcome_of(c: &Connection, tasks: &[String]) -> Result<Option<String>, StoreError> {
    for id in tasks {
        let found: Option<Option<String>> =
            query_one(c, "SELECT outcome FROM tasks WHERE id = ?1", [id], |r| r.get(0), "read a task's outcome")?;
        if let Some(outcome) = found.flatten() {
            return Ok(Some(outcome));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{BatchOptions, NewAgent, NewTask, TaskData};
    use serde_json::json;

    fn data(says: &str, steps: &[&str]) -> OutcomeData {
        let step = |s: &&str| OutcomeStep { says: (*s).into(), door: "front".into(), ..OutcomeStep::default() };
        OutcomeData {
            says: says.into(),
            kind: "journey".into(),
            steps: steps.iter().map(step).collect(),
            ..OutcomeData::default()
        }
    }

    fn found(outcome: &str, task: Option<&str>, result: ProofResult, green: u32) -> NewProofRun {
        NewProofRun {
            project: "p".into(),
            outcome: outcome.into(),
            proof: 1,
            recipe: 1,
            commit: "c1".into(),
            worker: "w-1".into(),
            task: task.map(str::to_owned),
            result,
            green,
            detail: String::new(),
            log: "listening".into(),
            began: 1,
            ms: 5,
        }
    }

    #[tokio::test]
    async fn outcomes_come_in_order_and_new_steps_start_the_count_over() {
        let (_dir, s) = store().await;
        s.put_outcome("p", "B", 2, data("b", &["one"])).await.unwrap();
        s.put_outcome("p", "A", 1, data("a", &["one", "two"])).await.unwrap();
        s.put_outcome("q", "A", 1, data("another project's", &["one"])).await.unwrap();
        s.outcome_reached("p", "A", 1).await.unwrap();
        s.outcome_new_approach("p", "A").await.unwrap();
        // New words for the sentence keep what was reached; new steps do not.
        let mut better = data("a, better said", &["one", "two"]);
        better.steps[1].needs = vec!["B".into()];
        s.put_outcome("p", "A", 3, better).await.unwrap();
        let all = s.outcomes("p").await.unwrap();
        assert_eq!(all.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["B", "A"]);
        assert_eq!((all[1].best, all[1].approach, all[1].data.says.as_str()), (1, 2, "a, better said"));
        assert_eq!(all[1].data.all_needs().collect::<Vec<_>>(), ["B"]);
        assert_eq!(all[1].data.needs_of(1).count(), 0, "its first step can start");
        s.put_outcome("p", "A", 3, data("a", &["one", "three"])).await.unwrap();
        let a = s.outcomes("p").await.unwrap().remove(1);
        assert_eq!((a.best, a.approach, a.steps()), (0, 1, 2));
    }

    #[tokio::test]
    async fn the_owners_answer_ends_the_wait_and_stays_with_the_outcome() {
        let (_dir, s) = store().await;
        s.put_outcome("p", "A", 1, data("a", &["one"])).await.unwrap();
        assert!(!s.answer_outcome("p", "A", "5 euro").await.unwrap(), "it waits for nothing");
        s.set_outcome_state("p", "A", OutcomeState::Waits, "It needs your prices").await.unwrap();
        assert!(!s.answer_outcome("p", "B", "5 euro").await.unwrap(), "there is no such outcome");
        assert!(s.answer_outcome("p", "A", "5 euro").await.unwrap());
        let a = s.outcomes("p").await.unwrap().remove(0);
        assert_eq!((a.state, a.why.as_str(), a.data.answer.as_str()), (OutcomeState::Active, "", "5 euro"));
        // Better words leave the answer alone.
        s.put_outcome("p", "A", 1, data("a, better said", &["one"])).await.unwrap();
        assert_eq!(s.outcomes("p").await.unwrap()[0].data.answer, "5 euro");
    }

    #[tokio::test]
    async fn what_the_owner_said_of_its_looks_holds_until_its_words_change() {
        let (_dir, s) = store().await;
        let looks = |steps: &[&str]| OutcomeData { kind: APPROVAL.into(), ..data("it looks finished", steps) };
        let look = async || s.outcomes("p").await.unwrap().remove(0).data.look;
        s.put_outcome("p", "A", 1, looks(&["the page /pricing"])).await.unwrap();
        assert!(!look().await.is_open(), "nobody asked yet");
        let asked = OwnerLook { asked: 5, ..OwnerLook::default() };
        assert!(asked.is_open() && s.set_owner_look("p", "A", asked.clone()).await.unwrap());
        let yes = OwnerLook { yes: Some("c1".into()), ..asked };
        assert!(!yes.is_open() && s.set_owner_look("p", "A", yes.clone()).await.unwrap());
        // It never comes with the words, and stays with them.
        let forged = OwnerLook { yes: Some("c9".into()), ..OwnerLook::default() };
        s.put_outcome("p", "A", 2, OutcomeData { look: forged.clone(), ..looks(&["the page /pricing"]) })
            .await
            .unwrap();
        assert_eq!(look().await, yes);
        s.put_outcome("p", "A", 2, OutcomeData { look: forged.clone(), ..looks(&["the page /plans"]) }).await.unwrap();
        assert_eq!(look().await, OwnerLook::default());

        assert!(s.set_owner_look("p", "A", yes).await.unwrap());
        s.put_outcome("p", "A", 2, data("it looks finished", &["the page /plans"])).await.unwrap();
        assert_eq!(look().await, OwnerLook::default(), "a test says whether that works");
        assert!(!s.set_owner_look("p", "A", forged.clone()).await.unwrap());
        assert!(!s.set_owner_look("p", "B", forged).await.unwrap(), "there is no such outcome");
    }

    #[tokio::test]
    async fn an_outcome_made_active_again_gets_a_first_approach() {
        let (_dir, s) = store().await;
        s.put_outcome("p", "A", 1, data("a", &["one"])).await.unwrap();
        assert!(!s.set_outcome_state("p", "A", OutcomeState::Active, "").await.unwrap(), "it is active");
        s.outcome_new_approach("p", "A").await.unwrap();
        assert!(s.set_outcome_state("p", "A", OutcomeState::Stuck, "step 1 never worked").await.unwrap());
        let a = s.outcomes("p").await.unwrap().remove(0);
        assert_eq!((a.state, a.why.as_str(), a.approach), (OutcomeState::Stuck, "step 1 never worked", 2));
        assert!(s.set_outcome_state("p", "A", OutcomeState::Active, "").await.unwrap());
        let b = s.outcomes("p").await.unwrap().remove(0);
        assert_eq!((b.state, b.why.as_str(), b.approach), (OutcomeState::Active, "", 1));
        assert!(b.mark_at >= a.mark_at);
        assert!(!s.set_outcome_state("p", "Z", OutcomeState::Stuck, "").await.unwrap(), "no such outcome");
    }

    #[tokio::test]
    async fn an_outcome_taken_up_again_goes_on_counting_its_approaches() {
        let (_dir, s) = store().await;
        s.put_outcome("p", "A", 1, data("a", &["one"])).await.unwrap();
        assert!(!s.take_up_outcome("p", "A", true).await.unwrap(), "it is not stuck");
        s.outcome_new_approach("p", "A").await.unwrap();
        for (another, approach) in [(true, 3), (false, 3)] {
            s.set_outcome_state("p", "A", OutcomeState::Stuck, "no").await.unwrap();
            assert!(s.take_up_outcome("p", "A", another).await.unwrap());
            let a = s.outcomes("p").await.unwrap().remove(0);
            assert_eq!((a.state, a.why.as_str(), a.approach), (OutcomeState::Active, "", approach));
        }
    }

    #[tokio::test]
    async fn the_last_good_run_is_one_on_main_with_as_many_steps() {
        let (_dir, s) = store().await;
        assert_eq!(s.last_good_run("p", "A", 1).await.unwrap(), None);
        for (commit, task, result, green) in [
            ("c1", None, ProofResult::Green, 2),
            ("c2", None, ProofResult::Wrong, 1),
            ("c3", None, ProofResult::Broken, 2),
            ("c4", Some("T-1"), ProofResult::Green, 2),
            ("c5", None, ProofResult::Wrong, 0),
        ] {
            let run = NewProofRun { commit: commit.into(), ..found("A", task, result, green) };
            s.add_proof_run(run).await.unwrap();
        }
        let commit = async |green| s.last_good_run("p", "A", green).await.unwrap().map(|r| r.run.commit);
        assert_eq!(commit(2).await.as_deref(), Some("c1"));
        assert_eq!(commit(1).await.as_deref(), Some("c2"));
        assert_eq!(commit(3).await, None);
    }

    #[tokio::test]
    async fn a_proof_gains_a_version_only_when_it_changes() {
        let (_dir, s) = store().await;
        assert_eq!(s.proof("p", Some("A")).await.unwrap(), None);
        assert_eq!(s.put_proof("p", Some("A"), json!({"run": "a"}), "owner").await.unwrap(), 1);
        assert_eq!(s.put_proof("p", Some("A"), json!({"run": "a"}), "owner").await.unwrap(), 1);
        assert_eq!(s.put_proof("p", Some("A"), json!({"run": "b"}), "owner").await.unwrap(), 2);
        assert_eq!(s.put_proof("p", None, json!({"build": "make"}), "owner").await.unwrap(), 1, "the recipe's own");
        assert_eq!(s.proof("p", Some("A")).await.unwrap(), Some((2, json!({"run": "b"}))));
        assert_eq!(s.proof("p", None).await.unwrap(), Some((1, json!({"build": "make"}))));
        assert_eq!(s.put_proof("p", None, json!({"build": "just"}), "owner").await.unwrap(), 2);
        assert_eq!(s.recipe_at("p", 1).await.unwrap(), Some(json!({"build": "make"})), "an exam goes on with it");
        assert_eq!(s.recipe_at("p", 3).await.unwrap(), None);
        // One that is taken away is not there; the next one goes on counting.
        assert_eq!(s.dropped_proof("p", "A").await.unwrap(), None);
        s.drop_proof("p", "A", "list").await.unwrap();
        s.drop_proof("p", "A", "list").await.unwrap();
        assert_eq!(s.proof("p", Some("A")).await.unwrap(), None);
        assert_eq!(
            s.dropped_proof("p", "A").await.unwrap().unwrap().1,
            json!({"run": "b"}),
            "who writes the next has it"
        );
        assert_eq!(s.put_proof("p", Some("A"), json!({"run": "b"}), "owner").await.unwrap(), 4);
        assert_eq!(s.dropped_proof("p", "A").await.unwrap(), None);
        assert!(s.proof("p", None).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_last_run_on_main_says_how_an_outcome_stands_and_old_logs_go() {
        let (_dir, s) = store().await;
        s.add_proof_run(found("A", None, ProofResult::Wrong, 1)).await.unwrap();
        s.add_proof_run(found("B", None, ProofResult::NotStarted, 0)).await.unwrap();
        s.add_proof_run(found("A", None, ProofResult::Green, 2)).await.unwrap();
        s.add_proof_run(found("A", Some("T-1"), ProofResult::Wrong, 0)).await.unwrap();
        let last = s.last_proof_runs("p").await.unwrap();
        assert_eq!((last["A"].run.result, last["A"].run.green), (ProofResult::Green, 2), "a branch counts for nothing");
        assert_eq!(last["B"].run.result, ProofResult::NotStarted);
        // One that could not be started, or whose proof failed, says nothing of what worked before.
        for silent in [ProofResult::NotStarted, ProofResult::Broken] {
            s.add_proof_run(found("C", None, silent, 0)).await.unwrap();
            assert!(s.last_telling_run("p", "C").await.unwrap().is_none());
        }
        s.add_proof_run(found("C", None, ProofResult::Wrong, 1)).await.unwrap();
        s.add_proof_run(found("C", None, ProofResult::NotStarted, 0)).await.unwrap();
        s.add_proof_run(found("C", Some("T-1"), ProofResult::Green, 2)).await.unwrap();
        assert_eq!(s.last_telling_run("p", "C").await.unwrap().unwrap().run.result, ProofResult::Wrong);
        let own = s.proof_runs_of_task("T-1").await.unwrap();
        assert_eq!((own.len(), own[0].run.log.as_str()), (2, "listening"));
        for _ in 0..LOGS_KEPT {
            s.add_proof_run(found("A", None, ProofResult::Green, 2)).await.unwrap();
        }
        assert_eq!(s.proof_runs_of_task("T-1").await.unwrap()[0].run.log, "");
        assert_eq!(s.last_proof_runs("p").await.unwrap()["A"].run.log, "listening");
        assert_eq!(s.last_proof_runs("p").await.unwrap()["B"].run.log, "listening", "another outcome's log stays");
        s.put_proof("p", Some("B"), json!({"run": "b"}), "owner").await.unwrap();
        assert!(s.last_proof_runs("p").await.unwrap().contains_key("B"));
        s.drop_proof("p", "B", "owner").await.unwrap();
        assert!(!s.last_proof_runs("p").await.unwrap().contains_key("B"), "that proof is gone");
        assert!(s.last_proof_runs("p").await.unwrap().contains_key("A"));
    }

    /// Every page and every pass of the prover asks for these: no row of the thousands of runs, and no
    /// proof that is still there, may be read for them.
    #[tokio::test]
    async fn the_last_runs_are_found_in_their_index_alone() {
        let (_dir, s) = store().await;
        let plan =
            s.db.read(|c| {
                let sql = format!("EXPLAIN QUERY PLAN {}", LAST_RUNS.replace("{RUN_COLS}", RUN_COLS));
                query_all(c, &sql, ["p"], |r| r.get::<_, String>(3), ("prepare", "explain"))
            })
            .await
            .unwrap();
        let of_runs = plan.iter().filter(|l| l.contains("COVERING INDEX proof_runs_on_main")).count();
        assert_eq!(of_runs, 2, "{plan:#?}");
        assert!(plan.iter().any(|l| l.contains("COVERING INDEX proofs_taken_away")), "{plan:#?}");
        assert!(plan.iter().any(|l| l.contains("SEARCH proof_runs USING INTEGER PRIMARY KEY")), "{plan:#?}");
    }

    /// One read for the whole list says the same as one for each outcome.
    #[tokio::test]
    async fn the_proofs_and_tasks_of_all_outcomes_come_at_once() {
        let (_dir, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let faults = |n: usize| json!({"pretend": {"faults": vec!["a wrong one"; n]}});
        s.put_proof("p", None, json!({"build": "make"}), "owner").await.unwrap();
        for (outcome, n) in [("A", 2), ("A", 3), ("B", 1), ("C", 0)] {
            s.put_proof("p", Some(outcome), faults(n), "owner").await.unwrap();
        }
        s.put_proof("p", Some("D"), json!({"run": "d"}), "owner").await.unwrap();
        s.put_proof("other", Some("A"), faults(9), "owner").await.unwrap();
        s.drop_proof("p", "B", "owner").await.unwrap();
        let now = s.proofs_now("p").await.unwrap();
        let of = |id: &str| now.get(id).map(|p| (p.version, p.faults));
        assert_eq!(
            [of("A"), of("B"), of("C"), of("D"), of("")],
            [Some((2, 3)), None, Some((1, 0)), Some((1, 0)), Some((1, 0))]
        );

        let task = |key: &str, outcome: Option<&str>| NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
        };
        let tasks = vec![task("one", Some("A")), task("two", None), task("three", Some("A")), task("four", Some("B"))];
        s.add_tasks(run, tasks).await.unwrap().unwrap();
        let by = s.tasks_by_outcome(run).await.unwrap();
        assert_eq!(by.len(), 2);
        for id in ["A", "B"] {
            assert_eq!(by[id], s.outcome_tasks(run, id).await.unwrap());
        }
        assert_eq!(by["A"].len(), 2);
    }

    #[tokio::test]
    async fn work_on_an_outcome_stays_its_work_when_it_is_split() {
        let (_dir, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let task = |key: &str, outcome: Option<&str>| NewTask {
            key: key.into(),
            cluster: "c".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
        };
        let ids = s.add_tasks(run, vec![task("slice", Some("A")), task("other", None)]).await.unwrap().unwrap();
        let split = BatchOptions { replaces: Some(ids[0].clone()), marker: None };
        let pieces = s.add_tasks_with(run, vec![task("x", None), task("y", None)], split).await.unwrap().unwrap();
        let of: Vec<_> = s.outcome_tasks(run, "A").await.unwrap();
        assert_eq!(of.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), [vec![ids[0].clone()], pieces].concat());
        assert!(of.iter().all(|t| t.data.outcome.as_deref() == Some("A")));
        assert_eq!(of.iter().filter(|t| t.state.is_open()).count(), 2);

        // Who had which of them stays known, whoever has it now.
        for (n, agent) in ["b-1", "b-2", "b-1"].into_iter().enumerate() {
            let agent = NewAgent { id: agent.into(), run_id: run, cluster: "c".into(), role: "builder".into() };
            s.upsert_agent(agent.clone()).await.unwrap();
            let on = if n == 1 { &of[1].id } else { &of[0].id };
            s.start_agent_session(&agent.id, "task", Some(on), "packet").await.unwrap();
        }
        let had = [(of[0].id.clone(), "b-1".to_owned()), (of[1].id.clone(), "b-2".to_owned())];
        assert_eq!(s.outcome_agents(run, "A").await.unwrap(), had);
        assert!(s.outcome_agents(run, "B").await.unwrap().is_empty());
    }
}
