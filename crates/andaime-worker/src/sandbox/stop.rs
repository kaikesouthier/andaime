//! A call is stopped: its processes in the container are seen, told to end, and gone.

use super::exec_args::{signal_args, web_kill_args};
use super::settle::Settled;
use super::{INIT_UID, Running, Sandboxes, lock};
use crate::docker::{Docker, QUICK};
use andaime_tools::RemoteStop;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The same for what ran when a command's time was over: for how long, how much of that it computed, and what it is.
const RAN_COLUMNS: &str = "pid,uid,etimes,times,args";
/// So long the look at them may take, while the command goes on.
const LOOK: Duration = Duration::from_secs(5);
/// So much of each of them is named, and about so many bytes in all: a shell call keeps room for them.
const RAN_CHARS: usize = 60;
pub(super) const RAN_BYTES: usize = 800;

/// What a sandbox runs beside its own processes and the shells that only carry others, by `docker top`'s list with
/// [`RAN_COLUMNS`]: `python3 -m unittest tests.test_a (1203 s, computing for 4), …`, the oldest first, for what
/// everybody waits for has run the longest.
pub(super) fn what_ran(listing: &str) -> Option<String> {
    let mut lines = listing.lines();
    let header: Vec<&str> = lines.next()?.split_whitespace().collect();
    if header != ["PID", "UID", "ELAPSED", "TIME", "COMMAND"] {
        return None;
    }
    let mut ran: Vec<(u64, u64, &str)> = lines.filter_map(of_the_agent).collect();
    ran.sort_by_key(|(age, ..)| std::cmp::Reverse(*age));
    let (mut named, mut bytes) = (Vec::new(), 0);
    for (age, busy, what) in &ran {
        let what: String = what.chars().map(|c| if c.is_control() { ' ' } else { c }).take(RAN_CHARS).collect();
        let one = format!("{} ({age} s, computing for {busy})", what.trim());
        bytes += one.len() + 2;
        if bytes > RAN_BYTES {
            named.push(format!("and {} more", ran.len() - named.len()));
            break;
        }
        named.push(one);
    }
    (!named.is_empty()).then(|| named.join(", "))
}

/// A line of [`what_ran`]'s list: age, time of the processor, command.
fn of_the_agent(line: &str) -> Option<(u64, u64, &str)> {
    let mut rest = line;
    let mut next = || {
        let (word, more) = rest.trim_start().split_once(char::is_whitespace)?;
        rest = more;
        Some(word)
    };
    let (_pid, uid, age, busy) = (next()?, next()?, next()?, next()?);
    let what = rest.trim();
    let mut words = what.split_whitespace();
    let program = words.next()?.rsplit('/').next()?;
    let carries = matches!(program, "sh" | "bash" | "dash" | "ash") && words.next().is_some_and(|w| w.starts_with('-'));
    // A name in brackets is a process that has ended, or one of the system's.
    let one = uid.parse() != Ok(INIT_UID) && !carries && !what.starts_with('[');
    one.then_some((age.parse().ok()?, busy.parse().ok()?, what))
}

/// Stops a shell call's processes in the container, or a web tool's program's.
pub(super) struct DockerStop {
    sandboxes: Arc<Sandboxes>,
    agent: String,
    running: Running,
    /// Signals on their way.
    pending: Vec<tokio::task::JoinHandle<()>>,
    /// Over once [`RemoteStop::look`] has its answer: no signal goes out before.
    looked: Option<CancellationToken>,
    seen: Arc<Mutex<Option<String>>>,
    killed: bool,
    finished: bool,
    /// Whether [`RemoteStop::finish`] checks the container ([`Sandboxes::settle`]). A web
    /// tool's program only has its own session stopped, and waited for: one call may run
    /// several, and the worker checks the container once after the call.
    pub(super) settle: bool,
    /// The web program's pid file, when this stops a web program.
    pidfile: Option<String>,
}

impl DockerStop {
    pub(super) fn new(sandboxes: Arc<Sandboxes>, agent: &str, running: Running) -> Self {
        Self {
            sandboxes,
            agent: agent.to_owned(),
            running,
            pending: Vec::new(),
            looked: None,
            seen: Arc::default(),
            killed: false,
            finished: false,
            settle: true,
            pidfile: None,
        }
    }

    pub(super) fn new_web(sandboxes: Arc<Sandboxes>, agent: &str, running: Running, pidfile: String) -> Self {
        Self {
            sandboxes,
            agent: agent.to_owned(),
            running,
            pending: Vec::new(),
            looked: None,
            seen: Arc::default(),
            killed: false,
            finished: false,
            settle: false,
            pidfile: Some(pidfile),
        }
    }
}

#[async_trait]
impl RemoteStop for DockerStop {
    fn look(&mut self) {
        let docker = self.sandboxes.docker.clone();
        let args = ["top", &self.running.container, "-e", "-o", RAN_COLUMNS].map(str::to_owned);
        let (seen, looked) = (Arc::clone(&self.seen), CancellationToken::new());
        self.looked = Some(looked.clone());
        let looked = looked.drop_guard();
        self.pending.push(tokio::spawn(async move {
            match docker.run("top", &args, LOOK).await {
                Ok(ran) if ran.ok() => *lock(&seen) = what_ran(&ran.stdout),
                Ok(ran) => tracing::debug!(error = %ran.detail(), "could not look at what still runs"),
                Err(e) => tracing::debug!(error = %e, "could not look at what still runs"),
            }
            drop(looked);
        }));
    }

    fn signal(&mut self, kill: bool) {
        if self.killed {
            return;
        }
        self.killed = kill;
        let (docker, running) = (self.sandboxes.docker.clone(), self.running.clone());
        let (looked, pidfile) = (self.looked.clone(), self.pidfile.clone());
        self.pending.push(tokio::spawn(async move {
            if let Some(looked) = looked {
                looked.cancelled().await;
            }
            match pidfile {
                Some(pidfile) => kill_web(docker, running, pidfile).await,
                None => signal_container(docker, running, kill).await,
            }
        }));
    }

    async fn finish(&mut self) -> Result<bool, String> {
        for task in self.pending.drain(..) {
            if let Err(e) = task.await {
                tracing::warn!(error = %e, "a signal to a sandbox failed");
            }
        }
        self.finished = true;
        if !self.settle {
            return Ok(false);
        }
        // However the `docker exec` client ended: the agent can make it end at once and leave
        // processes behind.
        let settled = self.sandboxes.settle(&self.agent, &self.running).await.map_err(|e| e.to_string())?;
        if let Settled::Stopped(why) = settled {
            lock(&self.sandboxes.stopped).insert(self.agent.clone(), why);
        }
        Ok(settled == Settled::Killed)
    }

    fn ran(&mut self) -> Option<String> {
        lock(&self.seen).take()
    }
}

impl Drop for DockerStop {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // The call was dropped part way. The agent stays marked, so its lock goes to no one
        // before `settle` confirms the container clean; meanwhile its processes are told to die.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let docker = self.sandboxes.docker.clone();
            match &self.pidfile {
                Some(pidfile) => {
                    runtime.spawn(kill_web(docker, self.running.clone(), pidfile.clone()));
                }
                None => {
                    runtime.spawn(signal_container(docker, self.running.clone(), true));
                }
            }
        }
    }
}

/// Stops the web program recorded in `pidfile` (its own session and process group), as that
/// user, so other web programs running for the same agent are left alone.
async fn kill_web(docker: Docker, running: Running, pidfile: String) {
    let failure = match docker.run("exec", &web_kill_args(&running, &pidfile), QUICK).await {
        Ok(ran) if ran.ok() => return,
        Ok(ran) => ran.detail(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(container = %running.container, error = %failure, "could not stop a web tool's processes");
}

/// Sends SIGTERM (or SIGKILL) to every agent process in the container, as the agent's user: the
/// quick way, which the agent could dodge; [`Sandboxes::settle`] checks after it. If SIGKILL
/// cannot be delivered (the container may have no room for one more process), the container
/// itself is killed; the next call makes it again.
async fn signal_container(docker: Docker, running: Running, kill: bool) {
    let container = running.container.as_str();
    let failure = match docker.run("exec", &signal_args(&running, kill), QUICK).await {
        Ok(ran) if ran.ok() => return,
        Ok(ran) => ran.detail(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(%container, kill, error = %failure, "could not signal the processes in a sandbox");
    if kill {
        let args = ["kill".to_owned(), container.to_owned()];
        match docker.run("kill", &args, QUICK).await {
            Ok(ran) if ran.ok() => tracing::info!(%container, "killed the sandbox instead"),
            Ok(ran) => tracing::warn!(%container, error = %ran.detail(), "could not kill the sandbox"),
            Err(e) => tracing::warn!(%container, error = %e, "could not kill the sandbox"),
        }
    }
}
