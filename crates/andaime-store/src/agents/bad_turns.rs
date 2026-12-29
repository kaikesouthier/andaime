//! Answers of a model that were thrown away, counted by kind.

use crate::query::{query_all, query_value};
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::params;
use serde::Serialize;

/// Bad turns of one agent, counted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct BadTurnCount {
    pub kind: String,
    pub resolution: String,
    pub n: u32,
}

impl Store {
    // ---- bad turns ----------------------------------------------------------------------------

    /// Records the bad attempts of one turn and how they ended.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_bad_turns(
        &self,
        agent: &str,
        bad: Vec<(String, String)>,
        resolution: &str,
    ) -> Result<(), StoreError> {
        let (agent, resolution) = (agent.to_owned(), resolution.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let mut st = c
                    .prepare_cached(
                        "INSERT INTO bad_turns (at, agent_id, kind, detail, resolution) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .ctx("prepare bad turns")?;
                for (kind, detail) in bad {
                    st.execute(params![now, agent, kind, detail, resolution]).ctx("record a bad turn")?;
                }
                Ok(())
            })
            .await
    }

    /// An agent's bad turns since `since_ms`, by kind and resolution.
    ///
    /// # Errors
    /// The read failed.
    pub async fn bad_turn_counts(&self, agent: &str, since_ms: i64) -> Result<Vec<BadTurnCount>, StoreError> {
        let agent = agent.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT kind, resolution, COUNT(*) FROM bad_turns WHERE agent_id = ?1 AND at >= ?2
                     GROUP BY kind, resolution ORDER BY COUNT(*) DESC, kind",
                    params![agent, since_ms],
                    |r| Ok(BadTurnCount { kind: r.get(0)?, resolution: r.get(1)?, n: r.get(2)? }),
                    ("prepare bad turn counts", "count bad turns"),
                )
            })
            .await
    }

    /// Bad turns of every agent since `since_ms`, and how many of the turns' runs parked.
    ///
    /// # Errors
    /// The read failed.
    pub async fn bad_turns_since(&self, since_ms: i64) -> Result<(u32, u32), StoreError> {
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*), COALESCE(SUM(resolution = 'parked'), 0) FROM bad_turns WHERE at >= ?1",
                    [since_ms],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "count recent bad turns",
                )
            })
            .await
    }

    /// The bad turns of every agent of run `run_id` since `since_ms`, by kind and resolution.
    ///
    /// # Errors
    /// The read failed.
    pub async fn run_bad_turn_counts(&self, run_id: i64, since_ms: i64) -> Result<Vec<BadTurnCount>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT b.kind, b.resolution, COUNT(*) FROM bad_turns b JOIN agents a ON a.id = b.agent_id
                     WHERE a.run_id = ?1 AND b.at >= ?2
                     GROUP BY b.kind, b.resolution ORDER BY COUNT(*) DESC, b.kind",
                    params![run_id, since_ms],
                    |r| Ok(BadTurnCount { kind: r.get(0)?, resolution: r.get(1)?, n: r.get(2)? }),
                    ("prepare the run's bad turn counts", "count the run's bad turns"),
                )
            })
            .await
    }
}

#[cfg(test)]
#[path = "bad_turns_tests.rs"]
mod tests;
