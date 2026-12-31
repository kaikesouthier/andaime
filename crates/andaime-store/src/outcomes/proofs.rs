//! The proofs of a project's outcomes and its recipe, each in versions.

use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, json_column, now_ms};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::HashMap;

/// The outcome a project's recipe is kept under, among the proofs.
const RECIPE: &str = "";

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

impl Store {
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

    /// When the proof that an outcome has was kept.
    ///
    /// # Errors
    /// The read failed.
    pub async fn proof_kept_at(&self, project: &str, outcome: &str) -> Result<Option<i64>, StoreError> {
        let (project, outcome) = (project.to_owned(), outcome.to_owned());
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT at FROM proofs WHERE project = ?1 AND outcome = ?2 ORDER BY version DESC LIMIT 1",
                    params![project, outcome],
                    |r| r.get(0),
                    "read when a proof was kept",
                )
            })
            .await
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
}
