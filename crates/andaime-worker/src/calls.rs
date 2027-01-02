//! What the controller asks of the worker: the calls it runs, and everything between them.

use crate::executor::{Call, Start};
use crate::{Shared, WorkerError, executor};
use andaime_proto::{ControllerMsg, WorkerMsg};
use andaime_tools::OutputSink;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Live output chunks of one call waiting to be forwarded.
const OUTPUT_QUEUE: usize = 64;
/// Calls running or waiting for a slot; more are refused.
const MAX_ACCEPTED: u32 = 1024;

/// Acts on one controller message; returns what to answer right away, if anything.
pub(crate) fn handle(shared: &Arc<Shared>, msg: ControllerMsg) -> Result<Option<WorkerMsg>, WorkerError> {
    use std::sync::atomic::Ordering;
    let executor = &shared.executor;
    match msg {
        ControllerMsg::Exec { exec_id, tool, input, cwd, timeout_secs, sandbox, web_proxy, services } => {
            // A call it already has is answered first: draining or full, it still owns it.
            match executor.seen(&exec_id) {
                Some(executor::Seen::Running) => return Ok(None),
                Some(executor::Seen::Done(output, duration_ms)) => {
                    return Ok(Some(WorkerMsg::ExecDone { exec_id, output, duration_ms }));
                }
                None => {}
            }
            if shared.draining.load(Ordering::Relaxed) {
                // Maintenance reads, repairs and evacuation checkpoints of the worker's own
                // workspace are safe while it drains and are what the controller uses to move
                // agents off and repair a quarantined worker before undraining it. So is giving
                // back the room of finished tasks. Agent and gate work is still refused.
                let maintenance = tool == "repo"
                    && matches!(
                        input.get("action").and_then(serde_json::Value::as_str),
                        Some(
                            "doctor"
                                | "repair_workspace"
                                | "commit"
                                | "task_checkouts"
                                | "tidy_checkouts"
                                | "clean_checkout"
                                | "clean_gate"
                                | "gate_checkouts"
                                | "sweep_gates"
                                | "forget"
                        )
                    );
                if !maintenance {
                    tracing::info!(%exec_id, "not taking an exec while draining");
                    return Ok(Some(WorkerMsg::ExecRefused { exec_id, reason: "the worker is draining".into() }));
                }
            }
            if executor.running_count() >= MAX_ACCEPTED {
                return Ok(Some(WorkerMsg::ExecRefused { exec_id, reason: "the worker has too many calls".into() }));
            }
            match executor.begin(&exec_id)? {
                Start::AlreadyRunning => Ok(None),
                Start::AlreadyDone(output, duration_ms) => {
                    Ok(Some(WorkerMsg::ExecDone { exec_id, output, duration_ms }))
                }
                Start::New(cancel) => {
                    let timeout = Duration::from_secs(u64::from(timeout_secs.clamp(1, 24 * 3600)));
                    let call = Call {
                        exec_id,
                        tool,
                        input,
                        cwd,
                        timeout,
                        sandbox,
                        web_proxy: web_proxy.as_deref().map(str::to_owned),
                        services,
                    };
                    executor.spawn(run_call(Arc::clone(shared), call, cancel));
                    Ok(None)
                }
            }
        }
        ControllerMsg::Cancel { exec_id } => {
            executor.cancel(&exec_id);
            Ok(None)
        }
        ControllerMsg::Drain => {
            shared.draining.store(true, Ordering::Relaxed);
            // A drain comes before an update or a repair, and a quarantined worker is drained when
            // its disk is full: give back room in the background before anything is checkpointed.
            let house = Arc::clone(&shared.executor);
            let inside = Arc::clone(&house);
            house.spawn(async move {
                let aggressive = inside.pressure() != crate::disk::Pressure::Ok;
                let _ = inside.hygiene(aggressive).await;
            });
            Ok((executor.running_count() == 0).then(|| drained(shared)))
        }
        ControllerMsg::Undrain => {
            shared.draining.store(false, Ordering::Relaxed);
            Ok(None)
        }
        ControllerMsg::RemoveSandbox { name } => {
            let sandboxes = Arc::clone(executor.sandboxes());
            executor.spawn(async move {
                if let Err(e) = sandboxes.remove(&name).await {
                    tracing::warn!(agent = %name, error = %e, "could not remove a sandbox");
                }
            });
            Ok(None)
        }
        ControllerMsg::Update { request, manifest, signature } => {
            Ok(shared.updates.offer(request, manifest, signature))
        }
        ControllerMsg::CancelUpdate { request } => {
            shared.updates.cancel(&request);
            Ok(None)
        }
        // Renewals are the session's: see `session`.
        ControllerMsg::Enrolled { .. }
        | ControllerMsg::Refused { .. }
        | ControllerMsg::Welcome { .. }
        | ControllerMsg::Renewed { .. }
        | ControllerMsg::RenewRefused { .. }
        | ControllerMsg::Rekey => {
            tracing::warn!("ignored an out-of-place controller message");
            Ok(None)
        }
    }
}

/// The worker has drained: its sandboxes are removed in the background, and the controller is
/// told.
pub(crate) fn drained(shared: &Arc<Shared>) -> WorkerMsg {
    let sandboxes = Arc::clone(shared.executor.sandboxes());
    shared.executor.spawn(async move {
        match sandboxes.remove_all().await {
            Ok(0) => {}
            Ok(n) => tracing::info!(removed = n, "drained: removed the agent sandboxes"),
            // Expected where Docker is not installed.
            Err(e) => tracing::debug!(error = %e, "drained: could not list the agent sandboxes"),
        }
    });
    WorkerMsg::Drained
}

/// Runs one call when a slot is free, forwarding its live output, then queues its result.
async fn run_call(shared: Arc<Shared>, call: Call, cancel: CancellationToken) {
    let exec_id = call.exec_id.clone();
    // Cancelled while waiting: the executor then records it as cancelled without running it.
    let _slot = tokio::select! {
        permit = Arc::clone(&shared.slots).acquire_owned() => permit.ok(),
        () = cancel.cancelled() => None,
    };
    let (chunks, mut chunk_rx) = mpsc::channel::<String>(OUTPUT_QUEUE);
    let mut token = call.services.as_deref().map(executor::token_mask);
    let forward = {
        let (out, exec_id) = (shared.out.clone(), exec_id.clone());
        let send = move |chunk: String| {
            // Live output is best effort: dropped while the queue is full or offline.
            if !chunk.is_empty() && out.try_send(WorkerMsg::ExecOutput { exec_id: exec_id.clone(), chunk }).is_err() {
                tracing::trace!("dropped a live output chunk");
            }
        };
        async move {
            while let Some(chunk) = chunk_rx.recv().await {
                send(match &mut token {
                    Some(token) => token.push_text(&chunk),
                    None => chunk,
                });
            }
            if let Some(mut token) = token {
                send(token.finish_text());
            }
        }
    };
    tracing::info!(%exec_id, tool = %call.tool, "running");
    let waits = |up_to_secs| {
        tracing::info!(%exec_id, "waiting for the tools the checkout declares");
        // Best effort too: an older controller does not know it, and gives the call less time.
        if shared.out.try_send(WorkerMsg::ExecWaits { exec_id: exec_id.clone(), up_to_secs }).is_err() {
            tracing::debug!(%exec_id, "could not say that the call waits");
        }
    };
    // The sink is dropped when the call ends, which ends the forwarding.
    let ((output, duration_ms), ()) =
        tokio::join!(shared.executor.run_telling(call, cancel, Some(OutputSink::new(chunks)), &waits), forward);
    tracing::info!(%exec_id, is_error = output.is_error, duration_ms, "finished");
    // Waits for room, across a reconnect if need be. If the worker stops first, the result is
    // still in the journal, and the controller gets it when it sends the exec again.
    if shared.out.send(WorkerMsg::ExecDone { exec_id, output, duration_ms }).await.is_err() {
        tracing::debug!("the outbound queue is closed");
    }
}
