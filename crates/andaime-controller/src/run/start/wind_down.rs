//! A run begins once the workers of its checks are back, and ends within a limit.

use super::{ABORT_GRACE, LOOPS_GRACE, STOP_GRACE};
use crate::hub::HubEvent;
use crate::run::RunCtx;
use crate::run::gate::HubExec;
use crate::run::models::ProviderModels;
use crate::run::supervisor::Supervisor;
use crate::run::tidy::run_tidier;
use andaime_store::{AttemptState, BatchState, StoreError};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Waits until the workers whose gate checks the last stop left running are connected again, at
/// most `patience`. The gate starts a check over when its worker is away, and right after a start
/// they all are: without this wait no check would survive a restart.
pub(super) async fn gate_workers_back(ctx: &RunCtx, patience: Duration) {
    // Subscribed before looking, so a worker that connects in between is heard.
    let mut hubs = ctx.hub.subscribe();
    let mut away = match gate_workers(ctx).await {
        Ok(workers) => workers,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the merge gate's running checks");
            return;
        }
    };
    let back = async {
        loop {
            for w in ctx.hub.live_workers() {
                away.remove(&w.id);
            }
            if away.is_empty() {
                return;
            }
            loop {
                match hubs.recv().await {
                    Ok(HubEvent::Workers) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    };
    tokio::select! {
        () = ctx.shutdown.cancelled() => {}
        waited = tokio::time::timeout(patience, back) => if waited.is_err() {
            tracing::info!("a merge gate worker did not come back in time: its checks start over");
        }
    }
}

/// The workers that run a check of the merge gate, by the store.
async fn gate_workers(ctx: &RunCtx) -> Result<HashSet<String>, StoreError> {
    let attempts = ctx.store.active_gate_attempts(ctx.run_id).await?;
    let mut workers: HashSet<String> =
        attempts.into_iter().filter(|a| a.state == AttemptState::Running).filter_map(|a| a.worker_id).collect();
    for batch in ctx.store.active_gate_batches(ctx.run_id).await? {
        if matches!(batch.state, BatchState::Constructing | BatchState::Checking) {
            workers.extend(batch.worker_id);
        }
    }
    workers.remove("");
    Ok(workers)
}

/// Waits for the project's shutdown or the controller's, then stops the run cleanly.
pub(super) async fn wind_down(
    ctx: RunCtx,
    shutdown: CancellationToken,
    stop: CancellationToken,
    supervisor: Supervisor,
    loops: TaskTracker,
    models: Arc<ProviderModels>,
) {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => {}
        // The run is done, and stays only to be shown: the other projects get its reserve.
        () = stop.cancelled() => {
            models.give_up_reserve();
            tidy_after(ctx.clone(), shutdown).await;
        }
    }
    tracing::info!(project = %supervisor.project(), "the run winds down");
    if tokio::time::timeout(STOP_GRACE.saturating_add(ABORT_GRACE), supervisor.wind_down(STOP_GRACE)).await.is_err() {
        // Their journals are on disk: they resume like after a crash.
        tracing::warn!("some of the run's sessions did not stop in time");
    }
    stop.cancel();
    if tokio::time::timeout(LOOPS_GRACE, loops.wait()).await.is_err() {
        tracing::warn!(left = loops.len(), "some of the run's loops did not stop in time");
    }
    ctx.hub.detach_supervisor(supervisor.run_id());
    // Its context outlives it (the panel): the accounts must not wait for that.
    models.close();
    models.budget().flush().await;
    tracing::info!(project = %supervisor.project(), "the run stopped");
}

/// Clears the finished tasks of a run that is done away from its workers, until `shutdown` fires.
///
/// Seen live: a project of 968 tasks was done, and a tenth of all files that a worker's disk has room for were
/// theirs. Nobody was left to clear them away.
async fn tidy_after(mut ctx: RunCtx, shutdown: CancellationToken) {
    // Its own stop has fired, and would end this at once.
    ctx.shutdown = shutdown;
    let exec = Arc::new(HubExec::of_run(&ctx));
    run_tidier(ctx, exec).await;
}

#[cfg(test)]
#[path = "wind_down_tests.rs"]
mod tests;
