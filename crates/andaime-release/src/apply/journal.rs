//! The journal of what is under way, for the run after one that was cut short.

use super::{MAX_STATE, Machine, Updater};
use crate::ReleaseError;
use crate::files;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;

/// `andaime-update.path` starts a run while this exists.
pub(super) const JOURNAL_FILE: &str = "journal.json";
/// A journal nothing could be done with, set aside for a person to look at.
pub(super) const ABANDONED_FILE: &str = "journal.abandoned.json";

/// What is under way.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Journal {
    pub(super) request: String,
    /// Runs that found this journal, and so were cut short or failed before.
    pub(super) resumes: u32,
    pub(super) phase: Phase,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    /// The staged files are being copied and checked. Nothing has changed yet.
    Checking,
    /// The binary is being swapped, or was and is on trial. The installed file says which.
    Swapping(Swap),
    Undoing(Swap, String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Swap {
    pub(super) version: String,
    pub(super) build: u64,
    pub(super) new_sha256: String,
    pub(super) old_sha256: String,
}

impl<M: Machine> Updater<'_, M> {
    pub(super) fn read_journal(&self) -> Result<Option<Journal>, ReleaseError> {
        let path = self.paths.state.join(JOURNAL_FILE);
        let Some(bytes) = files::read_if_there(&path, MAX_STATE).map_err(ReleaseError::io(&path))? else {
            return Ok(None);
        };
        match serde_json::from_slice(&bytes) {
            Ok(journal) => Ok(Some(journal)),
            Err(e) => {
                // It is written whole or not at all, so this is no half-written one, and there is
                // nothing in it to act on. Left in place it would start this unit for ever.
                tracing::error!(error = %e, "the update journal makes no sense and was set aside");
                fs::rename(&path, self.paths.state.join(ABANDONED_FILE)).map_err(ReleaseError::io(&path))?;
                Ok(None)
            }
        }
    }

    pub(super) fn write_journal(&mut self, journal: &Journal) -> Result<(), ReleaseError> {
        let path = self.paths.state.join(JOURNAL_FILE);
        serde_json::to_vec(journal)
            .map_err(io::Error::other)
            .and_then(|bytes| {
                self.machine.before("write the journal")?;
                files::replace(&path, &bytes, 0o600)
            })
            .map_err(ReleaseError::io(&path))
    }
}
