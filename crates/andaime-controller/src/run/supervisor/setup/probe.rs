//! Whether the checkout is still there, and what is done when it is broken.

use crate::run::host::Place;
use crate::run::repo;
use crate::run::supervisor::{Supervisor, SupervisorError, WORKSPACES};
use andaime_agent::Ctl;
use andaime_store::{AgentRow, StoreError};
use serde_json::{Value, json};

/// What a `pwd` probe said about an agent's checkout.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Probe {
    Found(String),
    /// The worker says the working directory is gone or not a checkout: recover/re-checkout.
    Missing,
    /// No usable answer (a link/timeout/unrelated error): leave the checkout untouched.
    Transient(String),
}

fn classify_pwd_error(content: &str) -> Probe {
    let lower = content.to_ascii_lowercase();
    if lower.contains("does not exist")
        || lower.contains("no such file or directory")
        || lower.contains("not a checkout")
        || lower.contains("no git directory")
    {
        Probe::Missing
    } else {
        Probe::Transient(content.to_owned())
    }
}

/// The exec-id suffix for the Nth setup retry of one claim: empty for the first try (stable
/// ids), `.rN` afterwards so a failed or interrupted journal result never sticks.
pub(super) fn setup_retry_suffix(tries: u32) -> String {
    if tries == 0 { String::new() } else { format!(".r{tries}") }
}

impl Supervisor {
    /// Whether a call of the agent goes on on its worker, from before the controller restarted. It
    /// has the agent's checkout to itself: a look at the checkout would wait behind it, minutes for
    /// a long test run, and the call itself shows that the checkout is there.
    pub(super) async fn still_runs_a_call(&self, agent: &str, worker: &str) -> Result<bool, SupervisorError> {
        Ok(self.inner.ctx.store.open_execs(worker).await?.iter().any(|call| call.requested_by == agent))
    }

    /// Probes the checkout's absolute path with `pwd`, retrying a transient (non-missing) failure
    /// with fresh exec ids before giving up. The first try's id is `{base}.pwd`; retries add
    /// `.rN` so the worker journal's error for one attempt never answers the next.
    pub(super) async fn probe_workspace(
        &self,
        agent: &AgentRow,
        place: &Place,
        base: &str,
        ctl: &Ctl,
    ) -> Result<Probe, SupervisorError> {
        let mut attempt = 0u32;
        loop {
            let suffix = if attempt == 0 { String::new() } else { format!(".r{attempt}") };
            let exec = repo::pwd_exec(format!("{base}{suffix}.pwd"), &place.worker, &place.dir, &agent.id);
            let probe = match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
                Ok(out) => match repo::pwd_path(&out.content) {
                    Some(path) => return Ok(Probe::Found(path)),
                    None => Probe::Transient(format!(
                        "pwd answered without an absolute path: {}",
                        repo::first_line(&out.content)
                    )),
                },
                Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
                Err(repo::RepoRunError::Output { content, .. }) => classify_pwd_error(&content),
                Err(repo::RepoRunError::Link(e)) => Probe::Transient(e.to_string()),
            };
            match probe {
                Probe::Found(path) => return Ok(Probe::Found(path)),
                Probe::Missing => return Ok(Probe::Missing),
                Probe::Transient(why) => {
                    if attempt >= 2 {
                        tracing::warn!(
                            agent = %agent.id, why = %repo::first_line(&why),
                            "pwd got no usable answer; paths are checked as relative"
                        );
                        return Ok(Probe::Transient(why));
                    }
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(20 * u64::from(attempt))).await;
                }
            }
        }
    }

    /// Asks the worker to move stranded held checkouts back. `None` when the worker is older or
    /// gave no usable answer.
    pub(super) async fn recover_checkout(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: &str,
        ctl: &Ctl,
    ) -> Result<Option<Value>, SupervisorError> {
        let exec = repo::repo_exec(
            id.to_owned(),
            &place.worker,
            repo::recover_checkout_input(&place.dir),
            repo::CHECKOUT_TIMEOUT_SECS,
            &agent.id,
        );
        match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => Ok(serde_json::from_str::<Value>(&out.content).ok()),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            Err(repo::RepoRunError::Output { content, .. }) => {
                tracing::warn!(agent = %agent.id, output = %repo::first_line(&content), "recover_checkout got no answer");
                Ok(None)
            }
            Err(repo::RepoRunError::Link(e)) => {
                tracing::warn!(agent = %agent.id, error = %e, "recover_checkout got no answer");
                Ok(None)
            }
        }
    }

    /// Records a classified repo fault against the worker (never for bad input or normal task
    /// conflicts), so repeated corruption leads to quarantine and repair.
    pub(super) async fn record_repo_fault(&self, worker: &str, source: &str, error: &repo::RepoRunError) {
        let Some(code) = error.fault_code() else { return };
        if code == "repo_failed" || code == "bad_input" {
            return;
        }
        let worker_fault = error.is_worker_fault();
        self.inner.ctx.hub.record_worker_fault(worker, &code, worker_fault, source, &error.to_string()).await;
    }

    /// Records one more setup try for a claim, so its next setup uses fresh exec ids.
    pub(super) async fn bump_setup_retry(&self, key: &str, tries: u32) {
        if let Err(e) = self.inner.ctx.store.set_meta(key, &tries.saturating_add(1).to_string()).await {
            tracing::warn!(key, error = %e, "could not record a setup retry");
        }
    }

    /// Keeps the absolute path of the agent's checkout of `task`, for the sessions that carry
    /// its work on.
    pub(super) async fn remember_workspace(&self, agent: &AgentRow, task: &str, path: &str) -> Result<(), StoreError> {
        let mut all = agent.data.get(WORKSPACES).and_then(Value::as_object).cloned().unwrap_or_default();
        all.insert(task.to_owned(), json!(path));
        self.inner.ctx.store.set_agent_data(&agent.id, WORKSPACES, &Value::Object(all)).await
    }
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
