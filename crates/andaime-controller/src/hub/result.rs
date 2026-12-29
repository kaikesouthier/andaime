//! A call comes back: its result is stored once and handed to whoever waits, or it is given up.

use super::faults::{classify_fault, informative_line};
use super::{Flight, Hub, HubError, HubEvent};
use crate::pictures;
use andaime_core::ToolOutput;
use andaime_proto::{ControllerMsg, EGRESS_METADATA, EgressUse, Sandbox};
use andaime_store::{Abandoned, ExecRow, ExecState, Level, NewBlocked, NewEvent};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The longest a worker may put off a call to install the tools it needs, and what is added for its
/// answer to arrive.
const MAX_EXEC_DELAY: Duration = Duration::from_secs(3600);
const DELAY_GRACE: Duration = Duration::from_secs(60);
/// How long after its last word a worker that went silent is expected back. Seen live: 80 to 145 s.
pub(super) const COMES_BACK: Duration = Duration::from_secs(240);

/// Who waits for an exec looks in the store this often as well, whatever happened to its word.
const LOOKS_AGAIN: Duration = Duration::from_secs(120);

impl Hub {
    /// An exec ended, and the store has how: hands `row`, if it is at hand, to those who wait for it
    /// (they look for themselves otherwise), and tells the panel.
    pub(super) fn ended(&self, exec_id: &str, row: impl FnOnce(Option<Flight>) -> Option<ExecRow>) {
        let (flight, mut waiting) = self.live().remove(exec_id);
        if let Some(last) = waiting.pop() {
            let row = row(flight);
            for tell in waiting {
                let _ = tell.send(row.clone());
            }
            let _ = last.send(row);
        }
        self.emit(HubEvent::ExecDone { exec_id: exec_id.to_owned() });
    }

    /// `worker_id` says that an exec it was sent must first wait for the tools its repository
    /// declares, and ends within `up_to_secs`: whoever waits for it waits that long.
    pub(super) async fn exec_waits(&self, worker_id: &str, exec_id: &str, up_to_secs: u32) {
        let row = match self.store.exec(exec_id).await {
            Ok(Some(row)) if row.worker_id == worker_id && row.state == ExecState::Sent => row,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(exec = %exec_id, error = %e, "could not read an exec");
                return;
            }
        };
        let own = Duration::from_secs(u64::from(row.timeout_secs));
        let delay = Duration::from_secs(u64::from(up_to_secs)).saturating_sub(own).min(MAX_EXEC_DELAY);
        tracing::info!(exec = %exec_id, worker = %worker_id, up_to_secs = delay.as_secs(), "an exec waits for its tools");
        self.live().ends_by.insert(exec_id.to_owned(), Instant::now() + delay + own + DELAY_GRACE);
        let ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        if let Err(e) = self.store.delay_exec(exec_id, worker_id, ms).await {
            tracing::warn!(exec = %exec_id, error = %e, "could not record that an exec waits");
        }
    }

    /// Waits up to `timeout` for an exec's result, or longer if its worker says that it must first
    /// install what the exec needs. `None` means it is still open.
    ///
    /// # Errors
    /// The store failed.
    pub async fn wait_exec(&self, exec_id: &str, timeout: Duration) -> Result<Option<ExecRow>, HubError> {
        let mut deadline = Instant::now() + timeout;
        let mut looked = false;
        loop {
            // Listened for before looking, so a result that lands in between is not missed.
            let _listening = GaveUp { hub: self, exec_id };
            let (told, on_its_way) = self.live().wait_for(exec_id);
            if (looked || !on_its_way)
                && let Some(row) = self.store.exec(exec_id).await?.filter(|r| !r.is_open())
            {
                return Ok(Some(row));
            }
            looked = true;
            tokio::pin!(told);
            loop {
                let next = deadline.min(Instant::now() + LOOKS_AGAIN);
                match tokio::time::timeout_at(next, &mut told).await {
                    Ok(Ok(Some(row))) => return Ok(Some(row)),
                    // It ended, or nothing is known of it any more: look in the store.
                    Ok(Ok(None) | Err(_)) => break,
                    Err(_) if next < deadline => break,
                    Err(_) => match self.live().ends_by.get(exec_id) {
                        Some(later) if *later > deadline => deadline = *later,
                        _ => return Ok(None),
                    },
                }
            }
        }
    }

    /// The open execs of `worker` requested by the gate whose id starts with `prefix` (to abandon
    /// when an attempt is superseded or its worker goes away).
    ///
    /// # Errors
    /// The store failed.
    pub async fn open_gate_execs(&self, worker: &str, prefix: &str) -> Result<Vec<ExecRow>, HubError> {
        let open = self.store.open_execs(worker).await?;
        Ok(open.into_iter().filter(|r| r.requested_by == "gate" && r.id.starts_with(prefix)).collect())
    }

    /// Gives up on an exec that is still open: it fails with `reason`, so it is never sent
    /// again (not even after a reconnect), and the worker running it is asked to stop it. A
    /// result that comes later is ignored. Does nothing to an exec that already ended.
    ///
    /// # Errors
    /// The store failed.
    pub async fn abandon_exec(&self, exec_id: &str, reason: &str) -> Result<(), HubError> {
        let Some(row) = self.store.exec(exec_id).await?.filter(ExecRow::is_open) else { return Ok(()) };
        if !self.store.finish_exec(exec_id, &ToolOutput::error(format!("Error: {reason}")), 0).await? {
            return Ok(());
        }
        tracing::warn!(exec = %exec_id, worker = %row.worker_id, %reason, "gave up on an exec");
        let tx = self.conns().get(&row.worker_id).and_then(|c| c.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.try_send(ControllerMsg::Cancel { exec_id: exec_id.to_owned() });
        }
        self.ended(exec_id, |_| None);
        Ok(())
    }

    pub(super) async fn exec_done(&self, worker_id: &str, exec_id: String, output: ToolOutput, duration_ms: u64) {
        let known = self.live().flights.get(&exec_id).map(|f| (Arc::clone(&f.row), f.run));
        let (row, run) = match known {
            Some(known) => known,
            // From before a restart, or a repeat.
            None => match self.store.exec(&exec_id).await {
                Ok(Some(row)) => (Arc::new(row), None),
                Ok(None) => {
                    tracing::warn!(exec = %exec_id, "a result for an unknown exec");
                    return;
                }
                Err(e) => {
                    tracing::warn!(exec = %exec_id, error = %e, "could not read an exec");
                    return;
                }
            },
        };
        if row.worker_id != worker_id {
            tracing::warn!(exec = %exec_id, worker = %worker_id, "a result from a worker the exec was not sent to");
            return;
        }
        // Before the result is stored: the store gets the pictures' names, never their bytes.
        let output = pictures::keep(self.pictures.get(), output).await;
        match self.store.finish_exec(&exec_id, &output, duration_ms).await {
            Ok(true) => {}
            Ok(false) => {
                // A repeat: stored already. Whoever still waits for it finds it there.
                self.ended(&exec_id, |_| None);
                return;
            }
            Err(e) => {
                tracing::warn!(exec = %exec_id, error = %e, "could not store an exec result");
                return;
            }
        }
        tracing::info!(exec = %exec_id, tool = %row.tool, is_error = output.is_error, duration_ms, "exec finished");
        if let Some(sandbox) = &row.sandbox {
            self.record_egress(&exec_id, sandbox, &output).await;
        }
        if output.is_error {
            let fault = classify_fault(&output, &row.tool);
            let line = informative_line(&output.content);
            let detail = match fault {
                Some(f) if f.code != "repo_failed" => format!("{line} [{}]", f.code),
                _ => line,
            };
            if let Some(f) = fault
                && (f.worker_fault || f.code != "repo_failed")
            {
                self.record_worker_fault(worker_id, f.code, f.worker_fault, &row.requested_by, &detail).await;
            }
            // An agent's call names the agent: the desk's rules resolve it once the agent goes on.
            let event = match row.requested_by.as_str() {
                "" | "owner" | "gate" | "test" | "controller" => NewEvent {
                    level: Level::Note,
                    kind: "exec",
                    subject: worker_id.to_owned(),
                    title: format!("{} on {worker_id} failed", row.tool),
                    detail,
                    link: "fleet",
                },
                agent => NewEvent {
                    level: Level::Note,
                    kind: "exec",
                    subject: agent.to_owned(),
                    title: format!("{} of {agent} failed on {worker_id}", row.tool),
                    detail,
                    link: "agents",
                },
            };
            let run = match run {
                Some(run) => Some(run),
                None => self.store.run_of_exec(&exec_id).await.unwrap_or_else(|e| {
                    tracing::warn!(exec = %exec_id, error = %e, "could not read whose a call is");
                    None
                }),
            };
            self.event_of(run, event).await;
        }
        self.ended(&exec_id, move |flight| {
            drop(flight);
            Some(ExecRow {
                state: if output.is_error { ExecState::Failed } else { ExecState::Done },
                done_at: Some(andaime_store::now_ms()),
                duration_ms: Some(duration_ms),
                output: Some(output),
                ..Arc::unwrap_or_clone(row)
            })
        });
    }

    /// Records the requests a sandboxed call's network profile refused, if any. The agent is
    /// the one whose sandbox the exec was sent with, not what the worker says.
    async fn record_egress(&self, exec_id: &str, sandbox: &Sandbox, output: &ToolOutput) {
        let Some(used) = output.metadata.get(EGRESS_METADATA) else { return };
        let used: EgressUse = match serde_json::from_value(used.clone()) {
            Ok(used) => used,
            Err(e) => {
                tracing::warn!(exec = %exec_id, error = %e, "unreadable egress counts in a result");
                return;
            }
        };
        if used.blocked == 0 {
            return;
        }
        tracing::info!(exec = %exec_id, agent = %sandbox.name, profile = %used.profile, blocked = used.blocked, "the network profile refused requests");
        let new = NewBlocked {
            exec_id: exec_id.to_owned(),
            agent_id: sandbox.name.clone(),
            profile: used.profile,
            allowed: used.allowed,
            blocked: used.blocked,
            hosts: used.blocked_hosts,
        };
        if let Err(e) = self.store.record_blocked(new).await {
            tracing::warn!(exec = %exec_id, error = %e, "could not record blocked requests");
        }
    }

    /// Gives up an exec its caller stopped waiting for (see [`Store::abandon_exec`]): it fails,
    /// never goes out if it has not yet, and is cancelled on its worker if it went. Returns how
    /// it was given up; `None` if there is no such exec.
    ///
    /// # Errors
    /// The store failed.
    pub async fn cancel_exec(&self, exec_id: &str) -> Result<Option<Abandoned>, HubError> {
        let Some(how) = self.store.abandon_exec(exec_id).await? else { return Ok(None) };
        let worker = match &how {
            Abandoned::Done(_) => return Ok(Some(how)),
            Abandoned::NotSent => None,
            Abandoned::Sent { worker_id } => Some(worker_id.as_str()),
        };
        tracing::warn!(exec = %exec_id, sent = worker.is_some(), "an exec got no result in time; gave it up");
        let tx = worker.and_then(|w| self.conns().get(w).and_then(|c| c.tx.clone()));
        if let Some(tx) = tx {
            let _ = tx.try_send(ControllerMsg::Cancel { exec_id: exec_id.to_owned() });
        }
        self.ended(exec_id, |_| None);
        Ok(Some(how))
    }

    /// Fails open execs that will not get a result (see [`Store::expire_execs`]): sent to a
    /// connected worker more than twice their timeout plus `grace` ago (and cancels them there),
    /// or never sent to a worker that has been away longer than `offline`.
    ///
    /// # Errors
    /// The store failed.
    pub async fn expire_execs(&self, grace: Duration, offline: Duration) -> Result<usize, HubError> {
        let connected: Vec<String> =
            self.conns().iter().filter(|(_, c)| c.tx.is_some()).map(|(id, _)| id.clone()).collect();
        let ms = |d: Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        let expired = self.store.expire_execs(&connected, ms(grace), ms(offline)).await?;
        for (exec_id, worker_id) in &expired {
            tracing::warn!(exec = %exec_id, worker = %worker_id, "an exec got no result in time; failed it");
            // So it does not run later, when nobody waits for it.
            let tx = self.conns().get(worker_id).and_then(|c| c.tx.clone());
            if let Some(tx) = tx {
                let _ = tx.try_send(ControllerMsg::Cancel { exec_id: exec_id.clone() });
            }
            self.ended(exec_id, |_| None);
        }
        Ok(expired.len())
    }
}

/// Those who stopped waiting for an exec are forgotten with it.
struct GaveUp<'a> {
    hub: &'a Hub,
    exec_id: &'a str,
}

impl Drop for GaveUp<'_> {
    fn drop(&mut self) {
        self.hub.live().gave_up(self.exec_id);
    }
}

#[cfg(test)]
#[path = "result_tests.rs"]
mod tests;
