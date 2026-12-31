//! What is kept of a run's rounds over a restart.

use crate::run::RunCtx;
use andaime_store::{Store, StoreError};
use serde::{Deserialize, Serialize};

/// The round that runs now, as the store keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Round {
    pub commit: String,
    pub worker: String,
    pub dir: String,
    /// The start of its exec ids.
    pub(in crate::run::prove) ids: String,
    pub(in crate::run::prove) recipe: u32,
    pub since: i64,
    /// The outcome tried now, and since when.
    pub now: Option<(String, i64)>,
}

/// A round on main whose build did not end in its time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TimedOut {
    pub commit: String,
    pub recipe: u32,
    pub at: i64,
}

/// What the prover remembers over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Memory {
    /// Where main was when it looked last.
    pub main: String,
    /// When the last round started.
    pub(super) last: i64,
    pub round: Option<Round>,
    /// The last round on main whose build did not end in time.
    pub(in crate::run::prove) timed_out: Option<TimedOut>,
    /// Nothing can be done about what does not work, and that was said.
    pub(super) rests: bool,
}

pub(super) fn key(run_id: i64) -> String {
    format!("prove.{run_id}")
}

/// The key of the owner's wish to have the outcomes tried now.
pub(super) fn asked_key(run_id: i64) -> String {
    format!("prove.asked.{run_id}")
}

/// Has the outcomes tried at once instead of when main moves next.
///
/// # Errors
/// The store failed.
pub(crate) async fn ask_now(ctx: &RunCtx) -> Result<(), StoreError> {
    ctx.store.set_meta(&asked_key(ctx.run_id), "1").await
}

/// What the prover of a run does now.
///
/// # Errors
/// The store failed.
pub(crate) async fn memory(store: &Store, run_id: i64) -> Result<Memory, StoreError> {
    let text = store.meta(&key(run_id)).await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
}
