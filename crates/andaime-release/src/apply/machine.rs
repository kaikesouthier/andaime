//! What an update has to do with: the files of the machine, and the unit it restarts.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
