//! Containers go: with their agent, past the most there may be, and when the worker starts or stops.

use super::folder::placeholder;
use super::{LABEL_AGENT, LABEL_WORKER, SandboxError, Sandboxes, USERS_DIR, lock};
use andaime_proto::Sandbox;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

impl Sandboxes {
    /// Whether the sandbox `name` is a gate checkout's.
    pub(crate) fn is_gate(&self, name: &str) -> bool {
        lock(&self.gates).contains_key(name)
    }

    /// Removes the containers of gate checkouts that are gone, and those without a call for
    /// `idle`. One with a call running stays. Returns how many went.
    pub async fn sweep_gate_containers(&self, idle: Duration) -> usize {
        let gates: Vec<(String, PathBuf)> = lock(&self.gates).iter().map(|(n, d)| (n.clone(), d.clone())).collect();
        let mut removed = 0;
        for (name, dir) in gates {
            let quiet = lock(&self.used).get(&name).is_none_or(|used| used.elapsed() >= idle);
            if dir.is_dir() && !quiet {
                continue;
            }
            let Ok(held) = self.lock_of(&name).try_write_owned() else { continue };
            match self.docker.remove(&self.container_name(&name)).await {
                Ok(()) => {
                    self.forget(&name);
                    lock(&self.gates).remove(&name);
                    removed += 1;
                }
                Err(e) => tracing::warn!(sandbox = %name, error = %e, "could not remove a gate checkout's sandbox"),
            }
            drop(held);
        }
        removed
    }

    /// Removes the containers of agents that have had no call for `idle`. A gate checkout's, one
    /// whose cleanup is not confirmed, and one whose agent's lock is held stay. The agents'
    /// folders stay, and the next call makes a container again. Returns how many went.
    pub async fn sweep_idle_agents(&self, idle: Duration) -> usize {
        let ours = match self.list().await {
            Ok(ours) => ours,
            Err(e) => {
                tracing::warn!(error = %e, "could not list the agent sandboxes");
                return 0;
            }
        };
        let quiet = |name: &str| lock(&self.used).get(name).is_none_or(|used| used.elapsed() >= idle);
        let mut removed = 0;
        for name in ours {
            if self.is_gate(&name) || self.is_dirty(&name) || !quiet(&name) {
                continue;
            }
            let Ok(held) = self.lock_of(&name).try_write_owned() else { continue };
            // A call that used the container while it was looked at has just touched it.
            if !quiet(&name) {
                continue;
            }
            match self.docker.remove(&self.container_name(&name)).await {
                Ok(()) => {
                    self.forget(&name);
                    removed += 1;
                }
                Err(e) => tracing::warn!(agent = %name, error = %e, "could not remove an idle agent's sandbox"),
            }
            drop(held);
        }
        removed
    }

    /// The container of `name` is gone, and with it every process in it.
    fn forget(&self, name: &str) {
        lock(&self.used).remove(name);
        lock(&self.dirty).remove(name);
        lock(&self.packaged).remove(name);
        self.egress.stop(name);
    }

    /// Removes the least recently used container whose agent has no call running.
    pub(super) async fn evict_one(&self, ours: &[String], except: &str) -> Result<(), SandboxError> {
        let mut candidates: Vec<(Option<Instant>, &String)> = {
            let used = lock(&self.used);
            ours.iter().filter(|a| *a != except).map(|a| (used.get(a).copied(), a)).collect()
        };
        // Never used since this worker started first, then the oldest use.
        candidates.sort();
        for (_, agent) in candidates {
            let Ok(held) = self.lock_of(agent).try_write_owned() else { continue };
            tracing::info!(agent = %agent, "too many sandboxes: removing the least recently used");
            self.docker.remove(&self.container_name(agent)).await?;
            self.forget(agent);
            drop(held);
            return Ok(());
        }
        Err(SandboxError::Full(ours.len()))
    }

    /// Removes the agent's container, and stops its egress proxy, once its running call, if
    /// any, has finished. The agent's folder stays.
    ///
    /// # Errors
    /// The name is not valid, or Docker failed.
    pub async fn remove(&self, name: &str) -> Result<(), SandboxError> {
        Sandbox { name: name.to_owned(), ..placeholder() }.validate()?;
        let held = self.lock_of(name).write_owned().await;
        self.docker.remove(&self.container_name(name)).await?;
        self.forget(name);
        drop(held);
        Ok(())
    }

    /// For when the worker starts and stops: removes every container this worker made (with
    /// whatever ran in them: a worker that stopped part way may have left processes) and, at
    /// start, the egress folders a previous run left. Returns how many containers it removed.
    ///
    /// # Errors
    /// Docker could not list the containers.
    pub async fn reset(&self, starting: bool) -> Result<usize, SandboxError> {
        let removed = self.remove_all().await;
        if starting {
            self.egress.remove_stale_dirs();
            let _ = std::fs::remove_dir_all(self.data_dir.join(USERS_DIR));
            self.tools.reset().await;
        }
        removed
    }

    /// Removes every container this worker made, one agent at a time. Returns how many it
    /// removed; one that cannot be removed is logged and skipped.
    ///
    /// # Errors
    /// Docker could not list them.
    pub async fn remove_all(&self) -> Result<usize, SandboxError> {
        let mut removed = 0;
        for agent in self.list().await? {
            match self.remove(&agent).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!(%agent, error = %e, "could not remove a sandbox"),
            }
        }
        Ok(removed)
    }

    /// The agents whose containers this worker made, from Docker.
    pub(super) async fn list(&self) -> Result<Vec<String>, SandboxError> {
        let args = [
            "ps".to_owned(),
            "--all".to_owned(),
            "--filter".to_owned(),
            format!("label={LABEL_WORKER}={}", self.settings.worker),
            "--format".to_owned(),
            format!("{{{{.Label \"{LABEL_AGENT}\"}}}}"),
        ];
        self.docker.list("ps", &args).await
    }
}
