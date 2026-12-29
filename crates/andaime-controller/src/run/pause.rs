//! A paused run: whether it is, and what waits until it goes on.

use super::{RunCtx, RunEvent};
use async_trait::async_trait;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Whether the run is paused by the owner (`runs.paused`), the source of truth for every part
/// of the run: a paused run starts no work and calls no model.
pub(crate) async fn run_paused(ctx: &RunCtx) -> bool {
    match ctx.store.run_by_id(ctx.run_id).await {
        Ok(run) => run.is_some_and(|r| r.paused),
        Err(e) => {
            tracing::warn!(error = %e, "could not read whether the run is paused");
            false
        }
    }
}

/// Waits while the run is paused, waking on `RunEvent::Run`. `events` must be a receiver that
/// was subscribed before the pause was read, so a resume event is never missed. Returns false
/// when the run shuts down (or the events end) while waiting.
pub(crate) async fn wait_while_paused(ctx: &RunCtx, events: &mut broadcast::Receiver<RunEvent>) -> bool {
    loop {
        if ctx.shutdown.is_cancelled() {
            return false;
        }
        if !run_paused(ctx).await {
            return true;
        }
        tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return false,
            ev = events.recv() => match ev {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return false,
            },
        }
    }
}

/// Waits while the run is paused, stopping when `cancel` fires or the run shuts down. Returns
/// whether it may go on.
pub(crate) async fn wait_while_paused_cancel(ctx: &RunCtx, cancel: &CancellationToken) -> bool {
    let mut events = ctx.events.subscribe();
    loop {
        if cancel.is_cancelled() || ctx.shutdown.is_cancelled() {
            return false;
        }
        if !run_paused(ctx).await {
            return true;
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            () = ctx.shutdown.cancelled() => return false,
            ev = events.recv() => match ev {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return false,
            },
        }
    }
}

/// Holds a session at its turn boundaries while the owner has paused the run; it carries on
/// from the same journal and state when the run resumes. A turn that still waits for a stream is
/// held too, so a paused run takes nothing more from the accounts other projects use.
pub(crate) struct PauseGate {
    ctx: RunCtx,
}

impl PauseGate {
    pub(crate) fn new(ctx: RunCtx) -> Self {
        Self { ctx }
    }
}

#[async_trait]
impl andaime_agent::Gate for PauseGate {
    async fn is_closed(&self) -> bool {
        run_paused(&self.ctx).await
    }

    async fn wait(&self, stop: &CancellationToken, abort: &CancellationToken) -> bool {
        let mut events = self.ctx.events.subscribe();
        loop {
            if stop.is_cancelled() || abort.is_cancelled() || self.ctx.shutdown.is_cancelled() {
                return false;
            }
            if !run_paused(&self.ctx).await {
                return true;
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => return false,
                () = abort.cancelled() => return false,
                () = self.ctx.shutdown.cancelled() => return false,
                ev = events.recv() => match ev {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return false,
                },
            }
        }
    }
}
