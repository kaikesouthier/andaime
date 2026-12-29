//! One call on a worker, from the question whether it may run to its answer.

use super::HubExec;
use crate::hub::{HubEvent, clears_tasks};
use crate::run::gate::exec::{AWAY_LOOK, ExecCall, GateError, GateExec as _};
use crate::run::gate::sealed::SEALED_ID;
use crate::run::reads;
use andaime_core::ToolOutput;
use andaime_proto::{Network, Sandbox};
use andaime_store::{ExecRow, NewExec};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// A sent exec gets this long past its timeout before the gate gives up on it.
const EXEC_GRACE: Duration = Duration::from_secs(120);

impl HubExec {
    /// Runs one call: in its checkout's sealed sandbox, or as everything of the gate's.
    pub(super) async fn send(
        &self,
        call: ExecCall,
        sealed: bool,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, GateError> {
        // A stopping controller asks for nothing more (and creates no open exec row).
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(why) = self.run.as_ref().and_then(|(_, own)| reads::held_back(own, &call.tool, &call.input)) {
            return Ok(ToolOutput::error(why));
        }
        // Subscribed before the call goes out, so a drain or a disconnect in between is heard.
        let hubs = self.hub.subscribe();
        let tidying = clears_tasks(&call.tool, &call.input);
        let host = Host { exec: self, worker: call.worker.clone(), tidying };
        // What it can do, a sandbox for one, is known again once it is back.
        if self.away(&host.worker) {
            tokio::select! {
                () = cancel.cancelled() => return Err(GateError::Stopped),
                _ = self.hosts_yet(&host.worker) => {}
            }
        }
        let sandbox = self.sandbox_for(&call, sealed)?;
        let wait = call.timeout.saturating_add(EXEC_GRACE);
        let row = self.ask(call, sandbox, sealed).await?;
        if !row.is_open() {
            return host.said(row.output);
        }
        if !host.can_host() {
            return self.leave(&row.id, &host.worker).await;
        }
        if let Some(out) = host.answer(&row.id, wait, hubs, cancel).await? {
            return Ok(out);
        }
        // The round is given up, so the call must not run on in (or later reach) the gate
        // checkout while the next round uses it.
        let why = format!("the merge gate gave up on it after {} s", wait.as_secs());
        self.hub.abandon_exec(&row.id, &why).await?;
        Err(GateError::NoAnswer(wait.as_secs()))
    }

    /// The sandbox of a call. Where a sealed one ran, nothing else ever does.
    fn sandbox_for(&self, call: &ExecCall, sealed: bool) -> Result<Option<Sandbox>, GateError> {
        if sealed {
            let sandbox = self.seal(&call.worker, &call.tool, call.cwd.as_deref())?;
            self.sealed_dirs().insert(sandbox.dir.clone());
            return Ok(Some(sandbox));
        }
        if let Some(dir) = self.was_sealed(call) {
            return Err(GateError::Worker(format!("{dir} was sealed, so nothing runs there with a network")));
        }
        if call.id.ends_with(SEALED_ID) {
            return Err(GateError::Worker(format!("{} is the id of a sealed call", call.id)));
        }
        self.sandbox_of(&call.worker, &call.tool, call.cwd.as_deref())
    }

    /// Sends the call, or finds the one that was sent with its id before.
    async fn ask(&self, call: ExecCall, sandbox: Option<Sandbox>, sealed: bool) -> Result<ExecRow, GateError> {
        let worker = call.worker.clone();
        let expected = (call.tool.clone(), call.input.clone(), call.cwd.clone());
        let new = NewExec {
            id: Some(call.id),
            worker_id: call.worker,
            tool: call.tool,
            input: call.input,
            cwd: call.cwd,
            timeout_secs: u32::try_from(call.timeout.as_secs()).unwrap_or(u32::MAX),
            requested_by: "gate".into(),
        };
        let row = self.hub.exec_of(self.run.as_ref().map(|(id, _)| *id), new, sandbox).await?;
        // Defence in depth for an edited or corrupt store row: the id must name this exact call
        // on this worker, never another worker's or another payload's result.
        let open = sealed && !row.sandbox.as_ref().is_some_and(|s| s.network == Network::Sealed);
        if open || row.worker_id != worker || row.tool != expected.0 || row.input != expected.1 || row.cwd != expected.2
        {
            return Err(GateError::Worker(format!(
                "the exec id {} is already bound to another worker or payload",
                row.id
            )));
        }
        Ok(row)
    }
}

/// The worker of a call, as long as that lasts.
struct Host<'a> {
    exec: &'a HubExec,
    worker: String,
    /// The call clears finished tasks away: a worker does so as it drains, too.
    tidying: bool,
}

impl Host<'_> {
    fn can_host(&self) -> bool {
        if self.tidying { self.exec.tidied().contains(&self.worker) } else { self.exec.can_host(&self.worker) }
    }

    /// What a call that ended said. A failed call whose worker can no longer host the gate is the worker
    /// going away, not the task or the command: classify it as WorkerGone. A
    /// successful result stands even if the worker drains just after.
    fn said(&self, output: Option<ToolOutput>) -> Result<ToolOutput, GateError> {
        let out = output.unwrap_or_else(|| ToolOutput::error("Error: the exec finished without an output."));
        if out.is_error && !self.can_host() {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", self.worker)));
        }
        Ok(out)
    }

    /// Waits until the call `id` ended, for as long as its worker is there or may come back. `None` when that took
    /// longer than `wait`. What happens to the workers since the call was made is in `hubs`.
    async fn answer(
        &self,
        id: &str,
        wait: Duration,
        mut hubs: broadcast::Receiver<HubEvent>,
        cancel: &CancellationToken,
    ) -> Result<Option<ToolOutput>, GateError> {
        let waiting = self.exec.hub.wait_exec(id, wait);
        tokio::pin!(waiting);
        let mut events_open = true;
        let mut away = false;
        loop {
            tokio::select! {
                biased;
                // Left open: after the restart the same id is asked for again.
                () = cancel.cancelled() => return Err(GateError::Stopped),
                done = &mut waiting => return done?.map(|done| self.said(done.output)).transpose(),
                ev = hubs.recv(), if events_open => {
                    let watch = match ev {
                        Ok(HubEvent::Workers) | Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Ok(_) => false,
                        Err(broadcast::error::RecvError::Closed) => {
                            events_open = false;
                            true
                        }
                    };
                    if watch && !self.can_host() {
                        away = self.exec.away(&self.worker);
                        if !away {
                            return self.exec.leave(id, &self.worker).await.map(Some);
                        }
                    }
                }
                // Nothing is said when it does not come back.
                () = tokio::time::sleep(AWAY_LOOK), if away => {
                    away = !self.can_host();
                    if away && !self.exec.away(&self.worker) {
                        return self.exec.leave(id, &self.worker).await.map(Some);
                    }
                }
            }
        }
    }
}
