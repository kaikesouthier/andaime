//! [`ShellHost`]: where `shell` runs its commands, and the web tools their programs. Without one,
//! they run on this machine as the worker's user. The worker's sandboxes run them in an agent's
//! container instead.
//!
//! Either way, `shell` keeps the same behavior: output streams as it arrives and is capped, the
//! timeout and cancellation stop the command and everything it started, and the exit code is
//! reported.

use async_trait::async_trait;
use std::fmt;
use std::path::Path;

/// Runs `shell` commands somewhere other than this machine's own process table.
#[async_trait]
pub trait ShellHost: Send + Sync + fmt::Debug {
    /// The local process that runs `script` (bash, or sh) with `cwd` as its working directory.
    /// `cwd` is a directory on this machine that the path guard has resolved. The caller adds
    /// the pipes, an empty stdin and a process group of its own, then spawns it.
    ///
    /// # Errors
    /// The command cannot run there; the message is for the model.
    async fn prepare(&self, script: &str, cwd: &Path) -> Result<Prepared, String>;

    /// The local process that runs `argv` for a web tool (`web_fetch`'s curl, `browse`'s
    /// browser) where this host runs them: the worker's sandboxes run it in the agent's
    /// container, with its network, as a user of its own that cannot touch the agent's files.
    /// The caller adds the pipes and spawns it; its [`Prepared::remote`] is told to kill
    /// everything left once the process has ended.
    ///
    /// `proxy` is the web tools' proxy URL, when the controller configured one and this
    /// host's network does not already go through its own egress proxy.
    ///
    /// # Errors
    /// Web tools cannot run here; the message is for the model.
    async fn prepare_web(&self, _argv: &[String], _proxy: Option<&str>) -> Result<Prepared, String> {
        Err("the web tools cannot run where this agent's commands run".to_owned())
    }

    /// The tools and packages the repository declares, which this host brings for its commands,
    /// such as `node 22.12.0`; `None` where declaring them changes nothing.
    fn declared(&self) -> Option<Vec<String>> {
        None
    }

    /// Like [`ShellHost::prepare_web`], for a browser that only shows pages served where it runs
    /// (`look`): it needs no network and gets no proxy.
    ///
    /// # Errors
    /// A browser cannot run here; the message is for the model.
    async fn prepare_viewer(&self, _argv: &[String]) -> Result<Prepared, String> {
        Err("a browser cannot run where this agent's commands run".to_owned())
    }
}

/// A command ready to spawn, and how to stop what it starts beyond its local process group.
pub struct Prepared {
    pub command: tokio::process::Command,
    /// `None` when signalling the local process group stops everything.
    pub remote: Option<Box<dyn RemoteStop>>,
}

impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prepared")
            .field("command", self.command.as_std())
            .field("remote", &self.remote.is_some())
            .finish()
    }
}

/// Stops the processes a command started where local signals do not reach, such as in a
/// container.
#[async_trait]
pub trait RemoteStop: Send {
    /// The command's time is over, and [`RemoteStop::signal`] comes next: notes what runs, for
    /// [`RemoteStop::ran`]. Like `signal` it returns at once.
    fn look(&mut self) {}

    /// Asks every process the command started to stop: SIGTERM, or SIGKILL when `kill`. It must
    /// return at once; the work it starts is awaited by [`RemoteStop::finish`].
    fn signal(&mut self, kill: bool);

    /// The command has ended, by itself or not. Kills whatever it left running, from where the
    /// command's own processes cannot interfere, and checks that nothing is left. Returns
    /// whether anything had to be killed.
    ///
    /// # Errors
    /// What the command left could not be confirmed gone; the message is for the model. The
    /// call then fails.
    async fn finish(&mut self) -> Result<bool, String>;

    /// What [`RemoteStop::look`] saw, in one line for whoever wrote the command: where it stood when its time was
    /// over. Known once [`RemoteStop::finish`] returned.
    fn ran(&mut self) -> Option<String> {
        None
    }
}
