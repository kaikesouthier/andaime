//! The way to the workers, and why a call on it got no answer.

use crate::hub::{Hub, HubError, HubEvent};
use crate::run::{RunCtx, RunSettings, reads};
use andaime_core::ToolOutput;
use andaime_proto::{Sandbox, SandboxCaps};
use andaime_store::{Abandoned, NewExec};
use async_trait::async_trait;
use futures::stream::BoxStream;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How long a result may take past the exec's own timeout before the call is answered with an
/// error: the worker enforces the timeout, so this only covers an exec stuck in a queue.
const WAIT_GRACE: Duration = Duration::from_secs(300);

/// What a call that a move to another worker cut off is answered with, unless it only read.
pub(super) const CUT_OFF: &str = "Error: you were moved to another worker while this call ran, so its result is \
                                  lost. What it had changed in your checkout by then came along. Check its effects \
                                  before you run it again.";

/// The same where the worker is gone: what the call changed did not come along.
const CUT_OFF_FOR_GOOD: &str = "Error: the worker that ran this call is gone, so its result is lost, and so is \
                                whatever it changed: you are on another worker now, and your checkout is at what was \
                                last pushed. Look at what is there before you run it again.";

/// Why a call is given up on the worker an agent leaves ([`crate::hub::Hub::abandon_exec`]).
pub(crate) fn evacuated_from(worker: &str) -> String {
    format!("{EVACUATED}{worker}")
}

/// The same for an agent that leaves without what it had there: its worker is gone.
pub(crate) fn gone_with(worker: &str) -> String {
    format!("{EVACUATED}{worker}{GONE}")
}

const EVACUATED: &str = "the agent was evacuated from worker ";
const GONE: &str = ", which is gone";

/// What the agent is told of a call with this answer, if it was given up because the agent left the
/// worker.
pub(super) fn cut_off(out: &ToolOutput) -> Option<&'static str> {
    let why = out.content.strip_prefix("Error: ").filter(|why| out.is_error && why.starts_with(EVACUATED))?;
    Some(if why.ends_with(GONE) { CUT_OFF_FOR_GOOD } else { CUT_OFF })
}

/// Why a worker call has no result.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// The hub refused the call before it was queued: it did not run.
    #[error("the call was refused, so it did not run: {0}")]
    Refused(HubError),
    /// The result could not be read: the call may have run.
    #[error("its result could not be read, so it may have run: {0}")]
    Hub(HubError),
    /// No result came in time, and the call was given up. `ran` says whether it can have run.
    #[error("{}", no_result(*.secs, *.ran))]
    NoResult { secs: u64, ran: MayHaveRun },
    #[error("cancelled")]
    Cancelled,
}

/// Whether a call given up for want of a result can have run on its worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MayHaveRun {
    /// It was withdrawn before it was sent: it did not run, and never will.
    No,
    /// It went to its worker (or that is not known): it may have run, in part or in full.
    Maybe,
}

fn no_result(secs: u64, ran: MayHaveRun) -> String {
    match ran {
        MayHaveRun::No => {
            format!(
                "the worker did not answer within {secs} s, so the call was withdrawn before it was sent: it did not run"
            )
        }
        MayHaveRun::Maybe => format!(
            "the worker did not answer within {secs} s, so the call was given up (and cancelled on its worker), but \
             it may still have run, in part or in full"
        ),
    }
}

impl LinkError {
    /// Whether the call can have run on its worker.
    #[must_use]
    pub fn may_have_run(&self) -> bool {
        match self {
            Self::Refused(_) | Self::NoResult { ran: MayHaveRun::No, .. } => false,
            Self::Hub(_) | Self::NoResult { ran: MayHaveRun::Maybe, .. } | Self::Cancelled => true,
        }
    }
}

/// How the run reaches workers. The hub in the controller; a fake in tests.
#[async_trait]
pub trait WorkerLink: Send + Sync {
    /// The workers that are connected and take work, by id.
    fn online(&self) -> Vec<String>;
    /// The online workers with what their sandboxes can do, in the order of
    /// [`WorkerLink::online`]. By default none can run sandboxes, so no sandboxed agent is
    /// placed on them.
    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.online().into_iter().map(|w| (w, SandboxCaps::default())).collect()
    }
    /// What the worker reported, if it is connected. Default: not known (legacy fakes).
    fn worker_caps(&self, _worker: &str) -> Option<andaime_proto::Capabilities> {
        None
    }
    /// Runs one exec (its id makes it idempotent) in `sandbox`, or as the worker with `None`,
    /// and waits for its result.
    ///
    /// # Errors
    /// The hub refused it, no result came in time, or `cancel` fired.
    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError>;
    /// Gives up an exec whose result nobody waits for any more (best effort). By default
    /// nothing: a link without cancellation leaves it to its worker.
    async fn cancel_exec(&self, _exec_id: &str) {}
    /// Asks `worker` to remove `agent`'s sandbox, if it is connected and runs sandboxes. By
    /// default nothing: a link without sandboxes has none to remove.
    async fn remove_sandbox(&self, worker: &str, agent: &str) {
        let _ = (worker, agent);
    }
    fn connected(&self, worker: &str) -> bool {
        self.online().iter().any(|w| w == worker)
    }
    /// Yields whenever the set of online workers may have changed.
    fn changes(&self) -> BoxStream<'static, ()>;
}

/// The hub as a [`WorkerLink`].
pub struct HubLink {
    hub: Arc<Hub>,
    /// The run whose calls go through it, and what holds for them.
    run: Option<(i64, Arc<RunSettings>)>,
}

impl HubLink {
    /// A link whose calls are of no run.
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub, run: None }
    }

    /// The link of `ctx`'s run.
    #[must_use]
    pub fn of_run(ctx: &RunCtx) -> Self {
        Self { hub: Arc::clone(&ctx.hub), run: Some((ctx.run_id, Arc::clone(&ctx.settings))) }
    }
}

#[async_trait]
impl WorkerLink for HubLink {
    fn online(&self) -> Vec<String> {
        self.hub.live_workers().into_iter().filter(|w| !w.draining && !w.short_of_disk()).map(|w| w.id).collect()
    }

    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.hub
            .live_workers()
            .into_iter()
            .filter(|w| !w.draining && !w.short_of_disk())
            .map(|w| (w.id, w.capabilities.sandbox))
            .collect()
    }

    fn worker_caps(&self, worker: &str) -> Option<andaime_proto::Capabilities> {
        self.hub.live_workers().into_iter().find(|w| w.id == worker).map(|w| w.capabilities)
    }

    fn connected(&self, worker: &str) -> bool {
        self.hub.is_connected(worker)
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        if let Some(why) = self.run.as_ref().and_then(|(_, own)| reads::held_back(own, &exec.tool, &exec.input)) {
            return Ok(ToolOutput::error(why));
        }
        let wait = Duration::from_secs(u64::from(exec.timeout_secs)) + WAIT_GRACE;
        let row =
            self.hub.exec_of(self.run.as_ref().map(|(id, _)| *id), exec, sandbox).await.map_err(LinkError::Refused)?;
        let open = row.is_open();
        if let Some(out) = row.output.filter(|_| !open) {
            return Ok(out);
        }
        // A cancel leaves the exec open: the session asks for it again, by its id, when it
        // resumes, and the worker's journal answers.
        let waited = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LinkError::Cancelled),
            r = self.hub.wait_exec(&row.id, wait) => r.map_err(LinkError::Hub)?,
        };
        if let Some(out) = waited.and_then(|r| r.output) {
            return Ok(out);
        }
        // Nobody waits for it any more: it must not run later, unseen.
        let secs = wait.as_secs();
        let maybe = LinkError::NoResult { secs, ran: MayHaveRun::Maybe };
        match self.hub.cancel_exec(&row.id).await {
            Ok(Some(Abandoned::Done(row))) => row.output.ok_or(maybe),
            Ok(Some(Abandoned::NotSent)) => Err(LinkError::NoResult { secs, ran: MayHaveRun::No }),
            Ok(Some(Abandoned::Sent { .. }) | None) => Err(maybe),
            Err(e) => {
                tracing::warn!(exec = %row.id, error = %e, "could not give up an exec");
                Err(maybe)
            }
        }
    }

    async fn cancel_exec(&self, exec_id: &str) {
        match self.hub.cancel_exec(exec_id).await {
            Ok(_) => {}
            Err(e) => tracing::warn!(exec = %exec_id, error = %e, "could not cancel an exec"),
        }
    }

    async fn remove_sandbox(&self, worker: &str, agent: &str) {
        if self.hub.remove_sandbox(worker, agent).await {
            tracing::info!(%worker, %agent, "asked the worker to remove the agent's sandbox");
        }
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        let rx = self.hub.subscribe();
        let hub = Arc::clone(&self.hub);
        let seen = usable_workers(&hub);
        Box::pin(futures::stream::unfold((rx, hub, seen), |(mut rx, hub, seen)| async move {
            loop {
                match rx.recv().await {
                    // Every heartbeat says so too; only a worker that came, went, drains or can
                    // do something else is a change.
                    Ok(HubEvent::Workers) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        let now = usable_workers(&hub);
                        if now != seen {
                            return Some(((), (rx, hub, now)));
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }))
    }
}

/// The connected workers as the scheduler sees them: which there are, which take new work, and
/// what each can do. Their load is left out but for a full disk, which takes a worker out of new
/// work and back in when the disk has room again: every heartbeat changes load, but only that
/// boundary is a change.
fn usable_workers(hub: &Hub) -> Vec<(String, bool, bool, andaime_proto::Capabilities)> {
    hub.live_workers()
        .into_iter()
        .map(|w| {
            let short = w.short_of_disk();
            (w.id, w.draining, short, w.capabilities)
        })
        .collect()
}
