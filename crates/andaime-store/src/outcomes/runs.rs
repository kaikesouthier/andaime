//! What the runs of the proofs found.

use crate::query::{query_all, query_one, query_value};
use crate::{Sql, Store, StoreError, UnknownValue, now_ms};
use rusqlite::params;
use std::collections::HashMap;

/// The runs of an outcome that keep the product's output; older ones keep their result.
pub(super) const LOGS_KEPT: i64 = 40;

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
        /// The product could not be built within its time: it says nothing about the product.
        TimedOut = "timed_out",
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

pub(super) const RUN_COLS: &str =
    "id, project, outcome, proof, recipe, commit_sha, worker, task, result, green, detail, log, began, ms, at";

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

/// For each outcome, its last run on main. The runs are read in their index alone, where only the end
/// of each outcome's part is looked at, and of the proofs only those that were taken away.
pub(super) const LAST_RUNS: &str = "SELECT {RUN_COLS} FROM proof_runs WHERE id IN (
     SELECT (SELECT r.id FROM proof_runs r INDEXED BY proof_runs_on_main
             WHERE r.project = ?1 AND r.outcome = o.outcome AND r.task IS NULL
               AND r.proof > coalesce((SELECT MAX(version) FROM proofs
                                       WHERE project = ?1 AND outcome = o.outcome AND body = 'null'), 0)
             ORDER BY r.id DESC LIMIT 1)
     FROM (SELECT DISTINCT outcome FROM proof_runs INDEXED BY proof_runs_on_main
           WHERE project = ?1 AND task IS NULL) o)";

impl Store {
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
                         WHERE project = ?1 AND outcome = ?2 AND task IS NULL AND green >= ?3
                           AND result NOT IN ('broken', 'timed_out')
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
                         WHERE project = ?1 AND outcome = ?2 AND task IS NULL
                           AND result NOT IN ('not_started', 'broken', 'timed_out')
                         ORDER BY id DESC LIMIT 1"
                    ),
                    params![project, outcome],
                    run_row,
                    "read what an outcome's proof said last",
                )
            })
            .await
    }
}
