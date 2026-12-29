//! A call goes out: to a worker that can run it, now or when it is there again, and never twice.

use super::{Hub, HubError, SEND_TIMEOUT, clears_tasks};
use crate::sandbox::{Unfit, fit, image_on};
use andaime_core::ToolOutput;
use andaime_proto::{ControllerMsg, Sandbox};
use andaime_store::{ExecRow, NewExec};
use std::sync::Arc;
use tokio::sync::mpsc;

impl Hub {
    // ---- execs ----------------------------------------------------------------------------------

    /// Stores a tool call and sends it if the worker is connected; otherwise it goes out when
    /// the worker connects. Returns at once; [`Hub::wait_exec`] waits for the result. It runs
    /// as the worker: the owner's calls and the merge gate's. An agent's go through
    /// [`Hub::exec_in`].
    ///
    /// An exec whose id already exists is not created again: a finished one is returned as it
    /// is, and an open one is sent again (the worker runs each id once, so a repeat only asks
    /// for its result).
    ///
    /// # Errors
    /// The worker does not exist, or the store failed.
    pub async fn exec(&self, new: NewExec) -> Result<ExecRow, HubError> {
        self.exec_in(new, None).await
    }

    /// As [`Hub::exec`], for a call that runs in `sandbox` (an agent's), or as the worker with
    /// `None`. The sandbox is stored with the exec and sent with it every time; a worker that
    /// cannot run it gets nothing, and the exec fails unrun.
    ///
    /// # Errors
    /// The worker does not exist, or the store failed.
    pub async fn exec_in(&self, new: NewExec, sandbox: Option<Sandbox>) -> Result<ExecRow, HubError> {
        self.exec_of(None, new, sandbox).await
    }

    /// The input of the exec `id`, if it is one of that worker, tool and folder. `None` also where the store failed.
    pub(crate) async fn asked_before(&self, id: &str, of: (&str, &str, Option<&str>)) -> Option<serde_json::Value> {
        let row = self.store.exec(id).await.ok()??;
        row.is_of(of).then_some(row.input)
    }

    /// As [`Hub::exec_in`], for a call of `run`: it counts as that run's, and its failure is that
    /// run's news.
    ///
    /// # Errors
    /// The worker does not exist, or the store failed.
    pub async fn exec_of(&self, run: Option<i64>, new: NewExec, sandbox: Option<Sandbox>) -> Result<ExecRow, HubError> {
        // A connected worker is enrolled and not revoked: revoking it ends its connection.
        if !self.is_connected(&new.worker_id) {
            match self.store.worker(&new.worker_id).await? {
                None => return Err(HubError::NoSuchWorker(new.worker_id)),
                Some(w) if w.revoked => return Err(HubError::Revoked(new.worker_id)),
                Some(_) => {}
            }
        }
        let route = self.route(&new.worker_id, &new.requested_by, &new.tool, &new.input, sandbox.as_ref());
        let store = self.store.for_run(run);
        if let Route::Goes(way) = route {
            // Stored as sent before it goes, in one write: one that then does not go, or that the
            // controller stops before it does, stays open and goes again on reconnect.
            let (row, created) = store.create_sent_exec(new, sandbox).await?;
            if created {
                let row = Arc::new(row);
                self.live().sent(Arc::clone(&row), run);
                self.send_exec(&row, way).await;
                return Ok(Arc::unwrap_or_clone(row));
            }
            return self.exec_again(row).await;
        }
        let (row, _created) = store.create_exec_in(new, sandbox).await?;
        self.exec_again(row).await
    }

    /// Sends a stored exec if it is still open.
    async fn exec_again(&self, row: ExecRow) -> Result<ExecRow, HubError> {
        if row.is_open() && self.dispatch(&row).await == Dispatch::Failed {
            // Its worker cannot run its sandbox: the row now says so.
            return Ok(self.store.exec(&row.id).await?.unwrap_or(row));
        }
        Ok(row)
    }

    /// How a call gets to `worker_id`, if that is connected and takes it.
    fn route(
        &self,
        worker_id: &str,
        requested_by: &str,
        tool: &str,
        input: &serde_json::Value,
        sandbox: Option<&Sandbox>,
    ) -> Route {
        // The controller's own maintenance of a worker's workspace is allowed while it drains or
        // is quarantined: diagnosing/repairing it and checkpointing an agent's work before
        // evacuation (a draining/quarantined worker would otherwise queue that commit forever).
        let maintenance = requested_by == "controller"
            && tool == "repo"
            && matches!(
                input.get("action").and_then(serde_json::Value::as_str),
                Some("doctor" | "repair_workspace" | "commit")
            );
        // The room of finished tasks is given back while a worker drains too, but nothing is
        // removed from one whose faults are still being looked into.
        let tidying = clears_tasks(tool, input);
        let quarantined = self.cached_quarantined(worker_id);
        let (tx, caps, relays) = {
            let conns = self.conns();
            let Some(c) = conns.get(worker_id).filter(|c| {
                let tidies = tidying && c.capabilities.task_cleanup_draining;
                c.tx.is_some() && (maintenance || (!quarantined && (tidies || !c.draining)))
            }) else {
                return Route::Waits;
            };
            let Some(tx) = c.tx.clone() else { return Route::Waits };
            (tx, c.capabilities.sandbox.clone(), c.capabilities.services)
        };
        // Never without its sandbox: a worker that cannot run it gets nothing.
        let mut sandbox = sandbox.cloned();
        if let Some(sandbox) = &mut sandbox {
            if let Err(why) = fit(&caps, sandbox) {
                return Route::Unfit(why);
            }
            if let Some(image) = image_on(&caps.image, &sandbox.image) {
                image.clone_into(&mut sandbox.image);
            }
        }
        Route::Goes(Way { tx, sandbox, relays })
    }

    /// Sends an open exec to its worker, if it is connected and takes work.
    pub(super) async fn dispatch(&self, row: &ExecRow) -> Dispatch {
        let way = match self.route(&row.worker_id, &row.requested_by, &row.tool, &row.input, row.sandbox.as_ref()) {
            Route::Goes(way) => way,
            Route::Waits => return Dispatch::Waits,
            Route::Unfit(why) => {
                self.unfit(row, &why).await;
                return Dispatch::Failed;
            }
        };
        // Marked before it goes, so a quick refusal (which puts it back in the queue) is not
        // overwritten, and an exec given up meanwhile ([`Hub::cancel_exec`]) never goes. One
        // that is not marked, or whose send fails, stays open and goes again on reconnect.
        // It counts as on its way before that: whatever ends it from then on finds it.
        self.live().sent(Arc::new(row.clone()), None);
        match self.store.mark_exec_sent(&row.id).await {
            Ok(true) => {}
            Ok(false) => {
                self.ended(&row.id, |_| None);
                return Dispatch::Waits;
            }
            Err(e) => {
                tracing::warn!(exec = %row.id, error = %e, "could not mark an exec sent; it waits");
                return Dispatch::Waits;
            }
        }
        self.send_exec(row, way).await
    }

    /// Sends an exec that is stored as sent.
    async fn send_exec(&self, row: &ExecRow, way: Way) -> Dispatch {
        let web_proxy = if matches!(row.tool.as_str(), "web_fetch" | "browse") {
            self.web_proxy.get().and_then(|p| p.for_call(&row.id)).map(String::into_boxed_str)
        } else {
            None
        };
        let services = match self.services.get() {
            Some(services) => services.access(row, way.relays).await,
            None => None,
        };
        let msg = ControllerMsg::Exec {
            exec_id: row.id.clone(),
            tool: row.tool.clone(),
            input: row.input.clone(),
            cwd: row.cwd.clone(),
            timeout_secs: row.timeout_secs,
            sandbox: way.sandbox,
            web_proxy,
            services,
        };
        // Given up since it was stored: its worker was told to stop what it never got.
        if !self.live().owned_by(&row.id, &row.worker_id) {
            return Dispatch::Waits;
        }
        match way.tx.send_timeout(msg, SEND_TIMEOUT).await {
            Ok(()) => Dispatch::Sent,
            Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                tracing::warn!(worker = %row.worker_id, "the worker does not take messages; dropping its connection");
                self.drop_connection(&row.worker_id);
                Dispatch::Waits
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => Dispatch::Waits,
        }
    }

    /// Fails an exec whose worker cannot run its sandbox: it was not sent, so it did not run.
    async fn unfit(&self, row: &ExecRow, why: &Unfit) {
        let text = format!(
            "Error: worker {} cannot run this agent's sandbox now ({why}), so the call was not run. The machine \
             moves agents only to workers that can; try again later.",
            row.worker_id
        );
        match self.store.finish_exec(&row.id, &ToolOutput::error(text), 0).await {
            Ok(true) => {
                tracing::warn!(exec = %row.id, worker = %row.worker_id, reason = %why, "a sandboxed exec was not sent");
                self.ended(&row.id, |_| None);
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(exec = %row.id, error = %e, "could not fail an exec its worker cannot run"),
        }
    }
}

/// The way to a worker that takes a call.
struct Way {
    tx: mpsc::Sender<ControllerMsg>,
    /// The call's sandbox, in the worker's own build of its image.
    sandbox: Option<Sandbox>,
    /// Whether the worker relays requests to the services with hidden keys.
    relays: bool,
}

/// What [`Hub::route`] found.
enum Route {
    Goes(Way),
    /// Its worker is away or takes no such call now.
    Waits,
    /// Its worker cannot run its sandbox.
    Unfit(Unfit),
}

/// What [`Hub::dispatch`] did with an exec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dispatch {
    Sent,
    /// Not sent now: it goes out when its worker takes work.
    Waits,
    /// Failed unrun: its worker cannot run its sandbox.
    Failed,
}

#[cfg(test)]
#[path = "exec_tests.rs"]
mod tests;
