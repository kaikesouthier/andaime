//! After a call: nothing of the agent's may run on, or its container goes.

use super::container::{Found, Stopped};
use super::exec_args::top_args;
use super::{INIT_UID, Running, SandboxError, Sandboxes, lock};
use crate::docker::MAX_OUTPUT;

/// What `docker top` asks `ps` for, per process: its effective uid, its thread count and its
/// state. Every process (`-e`): Docker keeps those its container's cgroup holds.
pub(super) const TOP_COLUMNS: &str = "pid,uid,nlwp,stat";

/// How a container was found after a shell call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// Nothing of the agent's was left.
    Clean,
    /// Something was, and is killed: the container is gone.
    Killed,
    /// It had stopped by then.
    Stopped(Stopped),
}

impl Sandboxes {
    pub(super) fn is_dirty(&self, name: &str) -> bool {
        lock(&self.dirty).contains_key(name)
    }

    /// Marks the agent's container as holding a shell call's processes. The caller holds the
    /// agent's lock alone.
    pub(super) fn mark_dirty(&self, name: &str, running: &Running) {
        lock(&self.dirty).insert(name.to_owned(), running.clone());
    }

    /// If the agent is marked, kills what its shell call left and clears the mark. The caller
    /// holds the agent's lock alone.
    ///
    /// # Errors
    /// What is left could not be confirmed gone; the agent stays marked.
    pub(crate) async fn settle_dirty(&self, name: &str) -> Result<(), SandboxError> {
        let marked = lock(&self.dirty).get(name).cloned();
        match marked {
            Some(running) => self.settle(name, &running).await.map(drop),
            None => Ok(()),
        }
    }

    /// Checks that no process of the agent's is left in `running`'s container
    /// ([`Sandboxes::agents_left`]). If one is, or that cannot be told, the container is
    /// removed, which kills everything in it, and checked gone. (Docker thaws a frozen container
    /// as it kills it, so what was left may run a moment longer, but never past the removal, and
    /// the caller holds the agent's lock throughout.) Clears the agent's mark on success.
    /// Returns how the container was found.
    ///
    /// # Errors
    /// Neither could be confirmed.
    pub(crate) async fn settle(&self, name: &str, running: &Running) -> Result<Settled, SandboxError> {
        let problem = match self.agents_left(&running.container).await {
            Ok(None) => {
                lock(&self.dirty).remove(name);
                self.mark_used(name);
                return Ok(Settled::Clean);
            }
            Ok(Some(left)) => format!("the agent's processes were left running: {left}"),
            Err(e) => e.to_string(),
        };
        // A container that is not running holds no process.
        if let Ok(found @ (None | Some(Found { running: false, .. }))) = self.container(&running.container).await {
            lock(&self.dirty).remove(name);
            self.mark_used(name);
            return Ok(Settled::Stopped(self.why_stopped(&running.container, found).await));
        }
        tracing::warn!(container = %running.container, problem = %problem, "removing a sandbox to kill what a shell call left");
        match self.docker.remove(&running.container).await {
            Ok(()) => match self.container(&running.container).await {
                Ok(None) => {
                    lock(&self.dirty).remove(name);
                    lock(&self.used).remove(name);
                    Ok(Settled::Killed)
                }
                Ok(Some(_)) => Err(SandboxError::Leftovers(format!("{problem}; the container is still there"))),
                Err(e) => Err(SandboxError::Leftovers(format!("{problem}; {e}"))),
            },
            Err(e) => Err(SandboxError::Leftovers(format!("{problem}; {e}"))),
        }
    }

    /// The agent's processes in the container, `None` if it holds none. The container is frozen
    /// through its cgroup first (`docker pause`: no process in it runs or forks until it is
    /// thawed, and no signal or tracer changes that), so the list is complete: what its cgroup
    /// holds (`docker top`, from `cgroup.procs`, which keeps a process whose main thread exited
    /// while others run). It is thawed only if none is the agent's; otherwise it stays frozen
    /// for the caller to remove.
    ///
    /// # Errors
    /// Docker could not freeze, list or thaw the container, or its list was not as asked or was
    /// cut off.
    async fn agents_left(&self, container: &str) -> Result<Option<String>, SandboxError> {
        self.docker.run_ok("pause", &["pause".to_owned(), container.to_owned()]).await?;
        let listed = self.docker.run_ok("top", &top_args(container)).await?;
        if listed.stdout.len() >= MAX_OUTPUT {
            // Its end was cut off, and with it maybe a process of the agent's.
            return Err(SandboxError::Docker { what: "top", detail: "the list is too long to read whole".to_owned() });
        }
        if let Some(left) = agents_processes(&listed.stdout)? {
            return Ok(Some(left));
        }
        self.docker.run_ok("unpause", &["unpause".to_owned(), container.to_owned()]).await?;
        Ok(None)
    }
}

/// The agent's processes in `docker top`'s list ([`top_args`]) of a frozen container, one
/// `pid <pid> uid <uid> <state>` each (host pids), or `None`: every process that does not run
/// as [`INIT_UID`], but the dead (a zombie with no thread left, which runs nothing). A process
/// whose main thread exited while others run shows as a zombie with more than one thread, and
/// counts. The list must show the container's own processes too, or it is not trusted.
///
/// # Errors
/// The list is not as [`TOP_COLUMNS`] asked.
pub(crate) fn agents_processes(listing: &str) -> Result<Option<String>, SandboxError> {
    let unexpected = |what: &str| SandboxError::Docker { what: "top", detail: format!("unexpected output: {what}") };
    let mut lines = listing.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<&str> = lines.next().map(|l| l.split_whitespace().collect()).unwrap_or_default();
    if header != ["PID", "UID", "NLWP", "STAT"] {
        return Err(unexpected(&format!("the columns {header:?}")));
    }
    let mut own = 0_usize;
    let mut left = Vec::new();
    for line in lines {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [pid, uid, threads, state] = fields.as_slice() else { return Err(unexpected(line)) };
        let (Ok(uid), Ok(threads)) = (uid.parse::<u32>(), threads.parse::<u32>()) else {
            return Err(unexpected(line));
        };
        if uid == INIT_UID {
            own += 1;
            continue;
        }
        let dead = state.starts_with(['Z', 'X']) && threads <= 1;
        if !dead {
            left.push(format!("pid {pid} uid {uid} {state}"));
        }
    }
    if own == 0 {
        return Err(unexpected("not even the container's own processes"));
    }
    Ok(if left.is_empty() { None } else { Some(left.join(", ")) })
}
