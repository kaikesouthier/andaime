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

use crate::files::{self, beside};
use crate::manifest::{BINARY_FILE, MANIFEST_FILE, MAX_MANIFEST, MAX_SIGNATURE, SIGNATURE_FILE};
use crate::stage::Staged;
use crate::{Identity, Manifest, PublicKey, ReleaseError, TARGET};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RESULT_FILE: &str = "result.json";
/// `andaime-update.path` starts a run while this exists.
const JOURNAL_FILE: &str = "journal.json";
/// A journal nothing could be done with, set aside for a person to look at.
const ABANDONED_FILE: &str = "journal.abandoned.json";
const LOCK_FILE: &str = "lock";
const MAX_STATE: u64 = 64 << 10;

/// Runs cut short before a release is undone rather than waited for once more.
const RESUMES_BEFORE_UNDO: u32 = 3;
/// Runs cut short, or failed, before nothing more is tried without a person.
const RESUMES_BEFORE_GIVING_UP: u32 = 6;
/// Crashes of the new version after which it is not given more time.
const MAX_CRASHES: u32 = 3;
/// How long the old version has to be up again.
const OLD_VERSION_TIME: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(1);

/// The machine's files.
#[derive(Clone, Debug)]
pub struct Paths {
    /// What the worker's unit runs.
    pub binary: PathBuf,
    /// The copy that runs `apply-update`.
    pub updater: PathBuf,
    /// Only root may be able to write it.
    pub public_key: PathBuf,
    /// The worker's data directory, with the staged release.
    pub worker_data: PathBuf,
    /// Root's own: the journal, the lock and the result.
    pub state: PathBuf,
}

impl Default for Paths {
    /// As `install-worker.sh` and the units lay them out.
    fn default() -> Self {
        Self {
            binary: "/usr/local/bin/andaime".into(),
            updater: "/usr/local/lib/andaime/updater".into(),
            public_key: "/etc/andaime/release.pub".into(),
            worker_data: "/var/lib/andaime-worker".into(),
            state: "/var/lib/andaime-update".into(),
        }
    }
}

/// How long the new version is given.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// To reach the controller and be welcomed, once it is started.
    pub health: Duration,
    /// To stay up after that.
    pub settle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { health: Duration::from_secs(180), settle: Duration::from_secs(10) }
    }
}

/// The worker's unit as systemd sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitState {
    pub active: bool,
    /// systemd gave up on it.
    pub failed: bool,
    /// Automatic restarts so far: each one was a crash.
    pub crashes: u32,
    /// systemd's id of this start.
    pub invocation: String,
}

/// What an update needs from the machine besides files. [`crate::Systemd`] is the real one.
pub trait Machine {
    /// Restarts the worker, so that it runs the installed binary.
    ///
    /// # Errors
    /// It could not be started, in words for the owner.
    fn restart_worker(&mut self) -> Result<(), String>;

    /// The worker's unit now.
    ///
    /// # Errors
    /// systemd did not answer, in words for the owner.
    fn worker_state(&mut self) -> Result<UnitState, String>;

    /// Runs `<binary> apply-update --self-test`: whether this binary starts on this machine, and
    /// could later do what the running one is doing.
    ///
    /// # Errors
    /// It did not, in words for the owner.
    fn try_out(&mut self, binary: &Path) -> Result<(), String>;

    /// Time since some fixed moment.
    fn now(&self) -> Duration;

    fn sleep(&mut self, time: Duration);

    /// Called before each change to the disk, which fails with the error this returns. Tests stop
    /// or break an update here, at every point there is.
    ///
    /// # Errors
    /// Never, on a real machine.
    fn before(&mut self, _change: &'static str) -> io::Result<()> {
        Ok(())
    }
}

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

/// The last update's result, as root left it in `state` ([`Paths::state`]). `None` when there was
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

/// What is under way.
#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    request: String,
    /// Runs that found this journal, and so were cut short or failed before.
    resumes: u32,
    phase: Phase,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// The staged files are being copied and checked. Nothing has changed yet.
    Checking,
    /// The binary is being swapped, or was and is on trial. The installed file says which.
    Swapping(Swap),
    Undoing(Swap, String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Swap {
    version: String,
    build: u64,
    new_sha256: String,
    old_sha256: String,
}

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
    /// `None` when there was nothing to do.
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

    /// Copies what is staged to a file only root can write, and checks the copy. What the worker's
    /// user does to the staged files from then on changes nothing.
    fn prepare(&mut self, staged: &Staged) -> Result<(Manifest, Swap), ReleaseError> {
        let key = self.public_key()?;
        let read = |name: &str, max| {
            staged.read(name, max).map_err(|e| ReleaseError::Refused(format!("the staged {name}: {e}")))
        };
        let bytes = read(MANIFEST_FILE, MAX_MANIFEST)?;
        let signature = read(SIGNATURE_FILE, MAX_SIGNATURE)?;
        let manifest = key.open(&bytes, &String::from_utf8_lossy(&signature))?;
        if manifest.target != TARGET {
            return Err(ReleaseError::Refused(format!(
                "the release is for {}, and this machine runs {TARGET}",
                manifest.target
            )));
        }
        let binary = &self.paths.binary;
        // A binary from before build marks counts as older than every release.
        let installed = Identity::of_file(binary)?.map_or(0, |i| i.build);
        if manifest.build <= installed {
            return Err(ReleaseError::Refused(format!(
                "the release is build {}, not newer than the installed build {installed}; to go back, sign the old \
                 code as a new build",
                manifest.build
            )));
        }
        let old_sha256 = self
            .installed_sha256()?
            .ok_or_else(|| ReleaseError::Refused(format!("{}: no binary is installed", binary.display())))?;

        let new = self.candidate();
        self.machine
            .before("copy the new binary")
            .and_then(|()| {
                files::remove_if_there(&new)?;
                let mut to = files::create_new(&new, 0o600)?;
                // One byte more than the manifest says is enough to know it for another file.
                let mut from = io::Read::take(staged.file(BINARY_FILE)?, manifest.size + 1);
                io::copy(&mut from, &mut to)?;
                to.sync_all()
            })
            .map_err(|e| ReleaseError::Refused(format!("the staged binary could not be copied: {e}")))?;
        manifest.check_binary(&new)?;
        self.machine
            .before("make the new binary executable")
            .and_then(|()| files::set_mode(&new, 0o755))
            .map_err(ReleaseError::io(&new))?;
        self.machine
            .try_out(&new)
            .map_err(|e| ReleaseError::Refused(format!("the new version does not start on this machine: {e}")))?;
        let swap = Swap {
            version: manifest.version.clone(),
            build: manifest.build,
            new_sha256: manifest.sha256.clone(),
            old_sha256,
        };
        Ok((manifest, swap))
    }

    /// The owner's public key, from a file that nobody but root can have written.
    fn public_key(&self) -> Result<PublicKey, ReleaseError> {
        let path = &self.paths.public_key;
        let file = File::open(path).map_err(ReleaseError::io(path))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata().map_err(ReleaseError::io(path))?;
            if meta.uid() != self.key_owner || meta.mode() & 0o022 != 0 {
                let reason = "others than root can change this file, so it proves nothing".into();
                return Err(ReleaseError::Key { path: path.clone(), reason });
            }
        }
        PublicKey::read(path, file)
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

    /// Whether the running process is the new version and the controller has welcomed it.
    fn is_healthy(&self, state: &UnitState, swap: &Swap) -> bool {
        let health = Staged::open(&self.paths.worker_data).ok().flatten().and_then(|staged| staged.health());
        // The invocation tells this process from one before it that left its mark and crashed.
        state.active && health.is_some_and(|h| h.build == swap.build && h.invocation == state.invocation)
    }

    fn wait_for_health(&mut self, swap: &Swap) -> Result<(), String> {
        let started = self.machine.now();
        let crashes_before = self.machine.worker_state().map_or(0, |s| s.crashes);
        let mut healthy: Option<(Duration, String)> = None;
        loop {
            let now = self.machine.now();
            // An answer that does not come is waited for like the health mark.
            let state = self.machine.worker_state().unwrap_or_default();
            if state.failed || state.crashes.saturating_sub(crashes_before) >= MAX_CRASHES {
                return Err("the new version keeps crashing".into());
            }
            if !self.is_healthy(&state, swap) {
                healthy = None;
            } else if let Some((since, _)) = healthy.as_ref().filter(|(_, of)| *of == state.invocation) {
                if now.saturating_sub(*since) >= self.limits.settle {
                    return Ok(());
                }
            } else {
                healthy = Some((now, state.invocation));
            }
            // One that connected at the last moment still gets the time to settle.
            let limit = self.limits.health + healthy.as_ref().map_or(Duration::ZERO, |_| self.limits.settle);
            if now.saturating_sub(started) >= limit {
                let secs = self.limits.health.as_secs();
                return Err(format!("the new version did not reach the controller, and stay up, within {secs} s"));
            }
            self.machine.sleep(POLL);
        }
    }

    /// Puts the old binary back and runs it.
    fn undo(&mut self, mut journal: Journal, swap: &Swap, reason: String) -> Result<Report, ReleaseError> {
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

    /// The old version may be from before health marks, so running for a while is all it has to do.
    fn wait_for_old_version(&mut self) -> Result<(), String> {
        let started = self.machine.now();
        let mut up: Option<(Duration, String)> = None;
        loop {
            let now = self.machine.now();
            let state = self.machine.worker_state().unwrap_or_default();
            match &up {
                Some((since, invocation)) if state.active && *invocation == state.invocation => {
                    if now.saturating_sub(*since) >= self.limits.settle {
                        return Ok(());
                    }
                }
                _ if state.active => up = Some((now, state.invocation)),
                _ => up = None,
            }
            if now.saturating_sub(started) >= OLD_VERSION_TIME {
                return Err(format!("it was not up within {} s", OLD_VERSION_TIME.as_secs()));
            }
            self.machine.sleep(POLL);
        }
    }

    /// Goes on with an update that was cut short. What is installed says how far it came.
    fn resume(&mut self, mut journal: Journal) -> Result<Report, ReleaseError> {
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

    /// The update is over: writes the result, then removes the traces.
    fn finish(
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
    fn report(&mut self, journal: &Journal, swap: Option<&Swap>, outcome: Outcome, reason: String) -> Report {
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

    fn read_journal(&self) -> Result<Option<Journal>, ReleaseError> {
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

    fn write_journal(&mut self, journal: &Journal) -> Result<(), ReleaseError> {
        let path = self.paths.state.join(JOURNAL_FILE);
        serde_json::to_vec(journal)
            .map_err(io::Error::other)
            .and_then(|bytes| {
                self.machine.before("write the journal")?;
                files::replace(&path, &bytes, 0o600)
            })
            .map_err(ReleaseError::io(&path))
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
