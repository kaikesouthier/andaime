//! What is kept of a run's trials, so that they go on after a restart and main is not asked twice.

use crate::run::RunCtx;
use andaime_store::StoreError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What is kept of a run's trials over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Book {
    /// The trials that go on, by their batch.
    pub(super) open: BTreeMap<i64, At>,
    /// The batches whose trial is over and broke nothing, with their commit: their checks may go on over a restart.
    pub(super) over: BTreeMap<i64, String>,
    /// The outcomes that a batch broke, and when.
    pub(super) broke: BTreeMap<String, i64>,
    /// What main said, the newest last.
    pub(super) said: Vec<Said>,
    /// The outcomes that worked on main and failed there while a batch was tried, and when.
    pub(super) doubted: BTreeMap<String, i64>,
}

/// Where a trial goes on. After a restart it asks for the same calls again, and the worker's journal answers
/// those that ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct At {
    pub(super) worker: String,
    pub(super) dir: String,
    /// The checkout of main beside it.
    pub(super) main_dir: String,
    /// The checkout for one outcome alone. Nothing: the trial began before there was one.
    pub(super) alone_dir: String,
    /// The start of its exec ids.
    pub(super) ids: String,
    /// The combined tree it tries.
    pub(super) commit: String,
    pub(super) recipe: u32,
    /// The version of each outcome's test.
    pub(super) tests: BTreeMap<String, u32>,
    /// The places on other workers that help with it.
    pub(super) beside: Vec<Beside>,
}

/// A place on another worker that helps with a trial.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Beside {
    pub(super) worker: String,
    pub(super) dir: String,
    pub(super) ids: String,
}

/// What a main said of an outcome, or of being built ([`NOTHING`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Said {
    pub(super) commit: String,
    pub(super) recipe: u32,
    pub(super) outcome: String,
    pub(super) proof: u32,
    pub(super) works: bool,
}

/// Stands for no outcome: what main said of being built.
pub(super) const NOTHING: (&str, u32) = ("", 0);

/// Several batches write at once.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The outcomes that failed on main while a batch was tried, and when. A look at main that is newer says how it is.
pub(in crate::run::prove) async fn doubted(ctx: &RunCtx) -> Result<BTreeMap<String, i64>, StoreError> {
    Ok(Book::of(ctx).await?.doubted)
}

fn key(run_id: i64) -> String {
    format!("kept.{run_id}")
}

impl Book {
    pub(super) async fn of(ctx: &RunCtx) -> Result<Self, StoreError> {
        let text = ctx.store.meta(&key(ctx.run_id)).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    pub(super) async fn change<T>(ctx: &RunCtx, with: impl FnOnce(&mut Self) -> T) -> Result<T, StoreError> {
        let _one = WRITES.lock().await;
        let mut book = Self::of(ctx).await?;
        let before = book.clone();
        let out = with(&mut book);
        if book != before {
            let text = serde_json::to_string(&book).map_err(|_| StoreError::Encode("the trials of the batches"))?;
            ctx.store.set_meta(&key(ctx.run_id), &text).await?;
        }
        Ok(out)
    }

    pub(super) fn said(&self, commit: &str, recipe: u32, (outcome, proof): (&str, u32)) -> Option<bool> {
        let of =
            |s: &&Said| (s.commit.as_str(), s.recipe, s.outcome.as_str(), s.proof) == (commit, recipe, outcome, proof);
        self.said.iter().rfind(of).map(|s| s.works)
    }
}
