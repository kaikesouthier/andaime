//! Putting the version before back, and going on with an update that was cut short.

use super::journal::{ABANDONED_FILE, JOURNAL_FILE, Journal, Phase, Swap};
use super::{Machine, Outcome, Report, Updater};
use crate::ReleaseError;
use crate::files;
use std::fs;

/// Runs cut short before a release is undone rather than waited for once more.
const RESUMES_BEFORE_UNDO: u32 = 3;
/// Runs cut short, or failed, before nothing more is tried without a person.
const RESUMES_BEFORE_GIVING_UP: u32 = 6;

impl<M: Machine> Updater<'_, M> {
    /// Puts the old binary back and runs it.
    pub(super) fn undo(&mut self, mut journal: Journal, swap: &Swap, reason: String) -> Result<Report, ReleaseError> {
        let installed = self.installed_sha256()?;
        if installed.is_some_and(|sha| sha != swap.old_sha256 && sha != swap.new_sha256) {
            let reason = "another binary was installed by hand during the update, and was left alone";
            return self.finish(&journal, Some(swap), Outcome::Refused, reason.into());
        }
        tracing::warn!(%reason, "undoing the update");
        // First the binary, then the notes: this must work on a full disk.
        let back = self.put_back(swap);
        journal.phase = Phase::Undoing(swap.clone(), reason.clone());
        if let Err(e) = back {
            // The journal stays, so the next run tries again.
            if let Err(e) = self.write_journal(&journal) {
                tracing::warn!(error = %e, "the journal could not be brought up to date");
            }
            let reason = format!("{reason}; and the version before could not be put back: {e}");
            return Ok(self.report(&journal, Some(swap), Outcome::Failed, reason));
        }
        match self.machine.restart_worker().and_then(|()| self.wait_for_old_version()) {
            Ok(()) => self.finish(&journal, Some(swap), Outcome::RolledBack, reason),
            Err(e) => {
                let reason = format!("{reason}; the version before is back in place, but does not run: {e}");
                self.finish(&journal, Some(swap), Outcome::Failed, reason)
            }
        }
    }

    fn put_back(&mut self, swap: &Swap) -> Result<(), ReleaseError> {
        if self.installed_sha256()?.as_deref() == Some(swap.old_sha256.as_str()) {
            return Ok(());
        }
        let (old, binary) = (self.previous(), &self.paths.binary);
        let kept = files::sha256_if_there(&old).map_err(ReleaseError::io(&old))?;
        if kept.as_deref() != Some(swap.old_sha256.as_str()) {
            return Err(ReleaseError::Refused(format!("{}: missing or damaged", old.display())));
        }
        self.machine
            .before("put the old binary back")
            .and_then(|()| fs::rename(&old, binary))
            .and_then(|()| self.machine.before("sync the old binary"))
            .and_then(|()| files::sync_folder_of(binary))
            .map_err(ReleaseError::io(binary))
    }

    /// Goes on with an update that was cut short. What is installed says how far it came.
    pub(super) fn resume(&mut self, mut journal: Journal) -> Result<Report, ReleaseError> {
        journal.resumes = journal.resumes.saturating_add(1);
        tracing::warn!(resumes = journal.resumes, "an update was cut short: finishing or undoing it");
        // Without this count an update that hangs each time is still ended, only later.
        if let Err(e) = self.write_journal(&journal) {
            tracing::warn!(error = %e, "the journal could not be brought up to date");
        }
        let installed = self.installed_sha256()?;
        let once_more = journal.resumes <= RESUMES_BEFORE_UNDO;
        match journal.phase {
            Phase::Checking => {
                let reason = "the update was cut short before anything was changed";
                self.finish(&journal, None, Outcome::Refused, reason.into())
            }
            Phase::Swapping(ref swap) if once_more && installed.as_ref() == Some(&swap.new_sha256) => {
                let swap = swap.clone();
                self.try_new_version(journal, &swap, true)
            }
            Phase::Swapping(ref swap) => {
                // The old binary may be in place because the new one never was, or because it is
                // back already while the process still runs the new one. Undoing is right for both.
                let swap = swap.clone();
                self.undo_or_give_up(journal, &swap, "the update was cut short and could not be finished".into())
            }
            Phase::Undoing(ref swap, ref reason) => {
                let (swap, reason) = (swap.clone(), reason.clone());
                self.undo_or_give_up(journal, &swap, reason)
            }
        }
    }

    fn undo_or_give_up(&mut self, journal: Journal, swap: &Swap, reason: String) -> Result<Report, ReleaseError> {
        let give_up = journal.resumes >= RESUMES_BEFORE_GIVING_UP;
        let report = self.undo(journal, swap, reason)?;
        let journal = self.paths.state.join(JOURNAL_FILE);
        if give_up && journal.exists() {
            // Out of the way, or it would start a run that fails like this one for ever.
            fs::rename(&journal, self.paths.state.join(ABANDONED_FILE)).map_err(ReleaseError::io(&journal))?;
            tracing::error!("giving up on undoing the update: this machine needs a person");
        }
        Ok(report)
    }
}
