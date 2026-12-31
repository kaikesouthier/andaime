//! `apply-update`: installs a staged release as root, or puts back what was there.
//!
//! The machine must be left with a working binary whatever happens, so:
//!
//! - The installed binary changes only by a rename inside its own folder: at every moment it is
//!   the whole old one or the whole new one.
//! - The old one is kept beside it as a second name of the same file. Putting it back is one more
//!   rename, which needs no free disk space and copies nothing.
//! - A journal says what is under way. A run that was cut short (power loss, a stop, a crash) is
//!   finished or undone by the next one, which systemd starts because the journal is there.
//! - The program that does all this is a copy of its own ([`Paths::updater`]), never the installed
//!   binary: a new version too broken to start could not undo itself. The copy is replaced only by
//!   a version that has proven itself.

mod health;
mod journal;
mod machine;
mod prepare;
mod result;
mod undo;

pub use health::Limits;
pub use machine::{Machine, Paths, UnitState};
pub use result::{Outcome, Report, read_report};

use crate::ReleaseError;
use crate::files::{self, beside};
use crate::stage::Staged;
use journal::{Journal, Phase, Swap};
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

const LOCK_FILE: &str = "lock";
const MAX_STATE: u64 = 64 << 10;

/// Installs staged releases on this machine.
#[derive(Debug)]
pub struct Updater<'a, M> {
    pub paths: &'a Paths,
    pub limits: Limits,
    pub machine: &'a mut M,
    /// The user who must own the public key: root, 0. (Tests are not root.)
    pub key_owner: u32,
}

impl<M: Machine> Updater<'_, M> {
    /// Finishes or undoes an update that was cut short, then installs a release if one is staged.
    /// `None` when there was nothing to do. A resumed update that failed stays failed: a release
    /// staged meanwhile waits, so the journal and rollback record are not overwritten.
    ///
    /// # Errors
    /// The machine's own files cannot be used. How an update ended is no error but the report.
    pub fn run(&mut self) -> Result<Option<Report>, ReleaseError> {
        fs::create_dir_all(&self.paths.state).map_err(ReleaseError::io(&self.paths.state))?;
        let _lock = self.lock()?;
        let resumed = match self.read_journal()? {
            Some(journal) => Some(self.resume(journal)?),
            None => None,
        };
        if resumed.as_ref().is_some_and(|report| report.outcome == Outcome::Failed) {
            return Ok(resumed);
        }
        let Some(staged) = Staged::open(&self.paths.worker_data)? else { return Ok(resumed) };
        let Some(request) = staged.request() else { return Ok(resumed) };
        if request.as_deref().is_some_and(|id| self.was_tried(id)) {
            tracing::info!("this request was carried out before: its result stands");
            staged.take_request().map_err(ReleaseError::io(&self.paths.worker_data))?;
            return Ok(resumed);
        }
        self.install(&staged, request).map(Some)
    }

    /// Whether the last update was for this request and changed something. While root still watches
    /// the version it has put back, that worker is connected again, is offered the same update and
    /// stages it anew: installing it would only take the worker away a second time.
    fn was_tried(&self, request: &str) -> bool {
        match read_report(&self.paths.state) {
            Ok(report) => report.is_some_and(|r| r.request == request && r.outcome != Outcome::Refused),
            Err(e) => {
                tracing::warn!(error = %e, "the last update's result could not be read");
                false
            }
        }
    }

    /// Two runs at once would undo each other's work. systemd never starts two; a person might.
    fn lock(&self) -> Result<File, ReleaseError> {
        let path = self.paths.state.join(LOCK_FILE);
        let file =
            File::options().write(true).create(true).truncate(false).open(&path).map_err(ReleaseError::io(&path))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(ReleaseError::refused("another update is running on this machine")),
            Err(TryLockError::Error(e)) => Err(ReleaseError::io(&path)(e)),
        }
    }

    fn install(&mut self, staged: &Staged, request: Option<String>) -> Result<Report, ReleaseError> {
        let id = request.clone().unwrap_or_default();
        let mut journal = Journal { request: id, resumes: 0, phase: Phase::Checking };
        let noted = self.write_journal(&journal);
        // Taken away in any case: it starts this unit again for as long as it is there.
        self.machine
            .before("take the request")
            .and_then(|()| staged.take_request())
            .map_err(ReleaseError::io(&self.paths.worker_data))?;
        let checked = match (noted, request) {
            (Err(e), _) => Err(e),
            (Ok(()), None) => Err(ReleaseError::refused("the update request has no usable id")),
            (Ok(()), Some(_)) => self.prepare(staged),
        };
        let (manifest, swap) = match checked {
            Ok(ready) => ready,
            Err(e) => return self.finish(&journal, None, Outcome::Refused, e.to_string()),
        };
        tracing::info!(version = %manifest.version, build = manifest.build, "the staged release is good: installing it");
        journal.phase = Phase::Swapping(swap.clone());
        if let Err(e) = self.write_journal(&journal).and_then(|()| self.swap()) {
            let reason = format!("the new version could not be put in place: {e}");
            // The rename may have happened before the error: then the old binary comes back.
            return if self.installed_sha256()?.as_deref() == Some(swap.old_sha256.as_str()) {
                self.finish(&journal, Some(&swap), Outcome::Refused, reason)
            } else {
                self.undo(journal, &swap, reason)
            };
        }
        self.try_new_version(journal, &swap, false)
    }

    fn swap(&mut self) -> Result<(), ReleaseError> {
        let (new, old, binary) = (self.candidate(), self.previous(), &self.paths.binary);
        let mut change = |what, path: &Path, change: &dyn Fn() -> io::Result<()>| {
            self.machine.before(what).and_then(|()| change()).map_err(ReleaseError::io(path))
        };
        change("drop the last kept binary", &old, &|| files::remove_if_there(&old))?;
        change("keep the running binary", &old, &|| fs::hard_link(binary, &old))?;
        change("sync the kept binary", &old, &|| files::sync_folder_of(&old))?;
        change("swap in the new binary", binary, &|| fs::rename(&new, binary))?;
        change("sync the new binary", binary, &|| files::sync_folder_of(binary))
    }

    /// The new version is installed: runs it and waits for it to prove itself.
    fn try_new_version(&mut self, journal: Journal, swap: &Swap, resumed: bool) -> Result<Report, ReleaseError> {
        // A run cut short may have come far enough that the new version is up and at work.
        let up = resumed && self.machine.worker_state().is_ok_and(|state| self.is_healthy(&state, swap));
        let started = if up { Ok(()) } else { self.machine.restart_worker() };
        match started.and_then(|()| self.wait_for_health(swap)) {
            Ok(()) => {
                let report = self.finish(&journal, Some(swap), Outcome::Installed, String::new())?;
                self.renew_updater();
                Ok(report)
            }
            Err(reason) => self.undo(journal, swap, reason),
        }
    }

    /// The version that proved itself does the next update. The one before can do it as well, so a
    /// failure here is only logged.
    fn renew_updater(&mut self) {
        let (binary, updater) = (&self.paths.binary, &self.paths.updater);
        let new = beside(updater, "new");
        let renewed = self.machine.before("copy the updater").and_then(|()| {
            files::remove_if_there(&new)?;
            let mut to = files::create_new(&new, 0o755)?;
            io::copy(&mut File::open(binary)?, &mut to)?;
            to.sync_all()?;
            drop(to);
            self.machine.before("swap in the updater")?;
            fs::rename(&new, updater)?;
            files::sync_folder_of(updater)
        });
        if let Err(e) = renewed {
            tracing::warn!(error = %e, "the updater stays the version it was");
            let _ = files::remove_if_there(&new);
        }
    }

    fn installed_sha256(&self) -> Result<Option<String>, ReleaseError> {
        files::sha256_if_there(&self.paths.binary).map_err(ReleaseError::io(&self.paths.binary))
    }

    /// The checked copy, in the binary's folder: a rename does not reach across file systems, and
    /// under the unit's sandbox every writable folder is one of its own.
    fn candidate(&self) -> PathBuf {
        beside(&self.paths.binary, "new")
    }

    fn previous(&self) -> PathBuf {
        beside(&self.paths.binary, "previous")
    }
}

#[cfg(test)]
mod tests;
