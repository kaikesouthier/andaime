//! Looking after the sandboxes for as long as the worker runs.

use crate::STOP_GRACE;
use crate::executor::Executor;
use crate::sandbox::{AGENT_IDLE, GATE_IDLE, Sandboxes};
use andaime_proto::SandboxCaps;
use std::time::Duration;
use tokio::sync::watch;

/// How often the worker looks whether its sandboxes work, and which gate checkouts are unused.
pub(crate) const SANDBOXES_EVERY: Duration = Duration::from_secs(60);
/// How often it looks again, and how long it waits before each, until it believes that sandboxes
/// that worked no longer do: Docker can be slow to answer on a busy machine, and the controller
/// moves the agents off a worker without sandboxes.
pub(crate) const DOUBTS: u32 = 3;
pub(crate) const DOUBT_EVERY: Duration = Duration::from_secs(10);

/// Removes the agents' containers, when the worker starts and when it stops, giving up after a
/// minute. Where Docker is not installed there is nothing to do.
pub(crate) async fn reset_sandboxes(executor: &Executor, starting: bool) {
    let sandboxes = executor.sandboxes();
    match tokio::time::timeout(STOP_GRACE * 6, sandboxes.reset(starting)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(n)) => tracing::info!(removed = n, starting, "removed the agent sandboxes"),
        Ok(Err(e)) => tracing::debug!(error = %e, "could not list the agent sandboxes"),
        Err(_) => tracing::warn!("removing the agent sandboxes took too long"),
    }
}

/// What the sandboxes can do now, `before` being what they could at the last look.
pub(crate) async fn look_at_sandboxes(sandboxes: &Sandboxes, before: &SandboxCaps) -> SandboxCaps {
    let mut caps = sandboxes.probe().await;
    for _ in 0..DOUBTS {
        // A missing image is no slow answer.
        if caps.ready || caps.preparing || !before.ready {
            break;
        }
        tracing::warn!(problem = caps.problem.as_deref(), "the sandboxes do not work; looking again");
        tokio::time::sleep(DOUBT_EVERY).await;
        caps = sandboxes.probe().await;
    }
    caps
}

/// Looks after the sandboxes for as long as the worker runs: builds their image when it is
/// missing, removes the containers of gate checkouts nobody uses and of agents idle for
/// [`AGENT_IDLE`], and says in `known` what the sandboxes can do now.
pub(crate) async fn keep_sandboxes(sandboxes: &Sandboxes, known: &watch::Sender<SandboxCaps>) {
    loop {
        // A build gives an answer to tell at once; there is nothing to wait for.
        if !look_after_sandboxes(sandboxes, known).await {
            tokio::time::sleep(SANDBOXES_EVERY).await;
        }
    }
}

/// One look after the sandboxes: probes them, says in `known` what they can do, builds the image
/// when it is missing, and removes containers nobody uses. Returns whether a build was tried.
pub(crate) async fn look_after_sandboxes(sandboxes: &Sandboxes, known: &watch::Sender<SandboxCaps>) -> bool {
    let tell = |caps: &SandboxCaps| {
        known.send_if_modified(|known| {
            let changed = known != caps;
            if changed {
                known.clone_from(caps);
            }
            changed
        });
    };
    let before = known.borrow().clone();
    let caps = look_at_sandboxes(sandboxes, &before).await;
    tell(&caps);
    if sandboxes.build_missing_image(&caps, async || tell(&sandboxes.probe().await)).await {
        return true;
    }
    let removed = sandboxes.sweep_gate_containers(GATE_IDLE).await;
    if removed > 0 {
        tracing::info!(removed, "removed the sandboxes of gate checkouts nobody uses");
    }
    // Where Docker does not answer there is nothing to list, and no container to remove.
    if !caps.docker.is_empty() {
        let removed = sandboxes.sweep_idle_agents(AGENT_IDLE).await;
        if removed > 0 {
            tracing::info!(removed, "removed the sandboxes of idle agents");
        }
    }
    false
}
