//! How an update ended, for the worker to read and report.

use super::journal::{JOURNAL_FILE, Journal, Swap};
use super::{MAX_STATE, Machine, Updater};
use crate::ReleaseError;
use crate::files;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const RESULT_FILE: &str = "result.json";

/// How an update ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The new version runs and has reached the controller.
    Installed,
    /// Nothing was changed.
    Refused,
    /// The new version was tried; the one before is back and runs.
    RolledBack,
    /// The worker needs a person. `reason` says what is wrong.
    Failed,
}

/// The result of an update, which the worker reads and reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The id the request came with; empty when it had none that could be used.
    pub request: String,
    pub outcome: Outcome,
    /// The release, once its signature was found good.
    pub version: Option<String>,
    pub build: Option<u64>,
    /// For the owner, in plain words; empty for an update without anything to say.
    pub reason: String,
    /// Unix seconds.
    pub at: u64,
}

/// The last update's result, as root left it in `state` ([`Paths::state`](super::Paths::state)). `None` when there was
/// none yet.
///
/// # Errors
/// It is there but cannot be read.
pub fn read_report(state: &Path) -> Result<Option<Report>, ReleaseError> {
    let path = state.join(RESULT_FILE);
    let Some(bytes) = files::read_if_there(&path, MAX_STATE).map_err(ReleaseError::io(&path))? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| ReleaseError::Io { path, source: io::Error::other(e) })
}

impl<M: Machine> Updater<'_, M> {
    /// The update is over: writes the result, then removes the traces.
    pub(super) fn finish(
        &mut self,
        journal: &Journal,
        swap: Option<&Swap>,
        outcome: Outcome,
        reason: String,
    ) -> Result<Report, ReleaseError> {
        let report = self.report(journal, swap, outcome, reason);
        let new = self.candidate();
        if let Err(e) = self.machine.before("remove the copy").and_then(|()| files::remove_if_there(&new)) {
            // The next update writes over it.
            tracing::warn!(error = %e, path = %new.display(), "a leftover could not be removed");
        }
        let path = self.paths.state.join(JOURNAL_FILE);
        self.machine
            .before("remove the journal")
            .and_then(|()| files::remove_if_there(&path))
            .and_then(|()| files::sync_folder_of(&path))
            .map_err(ReleaseError::io(&path))?;
        Ok(report)
    }

    /// Writes the result for the worker to read. An update is not undone because its result could
    /// not be written: it is also in this unit's log, and the worker says which build it runs.
    pub(super) fn report(
        &mut self,
        journal: &Journal,
        swap: Option<&Swap>,
        outcome: Outcome,
        reason: String,
    ) -> Report {
        let report = Report {
            request: journal.request.clone(),
            outcome,
            version: swap.map(|s| s.version.clone()),
            build: swap.map(|s| s.build),
            reason,
            at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        };
        tracing::info!(?outcome, version = ?report.version, build = ?report.build, reason = %report.reason, "update over");
        let path = self.paths.state.join(RESULT_FILE);
        let written = serde_json::to_vec(&report).map_err(io::Error::other).and_then(|bytes| {
            self.machine.before("write the result")?;
            files::replace(&path, &bytes, 0o644)
        });
        if let Err(e) = written {
            tracing::warn!(error = %e, "the result could not be written");
        }
        report
    }
}
