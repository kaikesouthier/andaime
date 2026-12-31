//! What a worker says in its session, one message after the other.

use super::{Session, encode_state};
use crate::hub::{Hub, HubEvent};
use andaime_core::ToolOutput;
use andaime_proto::{Load, WorkerMsg};
use andaime_store::WorkerState;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::Instrument;

/// Results of one worker that are being stored at once; the rest wait on its connection.
const RESULTS_AT_ONCE: usize = 32;

/// Hears the worker of one session.
pub(super) struct Listener<'a> {
    hub: &'a Arc<Hub>,
    s: &'a Session,
    conn_id: u64,
    /// One place for each result that is being stored.
    results: Arc<Semaphore>,
    /// The worker turned an exec away for being too busy: send open ones again after a call ends.
    waiting: bool,
}

impl<'a> Listener<'a> {
    pub(super) fn new(hub: &'a Arc<Hub>, s: &'a Session, conn_id: u64) -> Self {
        Self { hub, s, conn_id, results: Arc::new(Semaphore::new(RESULTS_AT_ONCE)), waiting: false }
    }

    /// Does what `msg` asks for. Returns whether the session goes on.
    pub(super) async fn hear(&mut self, msg: WorkerMsg) -> bool {
        let (hub, worker_id, conn_id) = (self.hub, self.s.worker_id.as_str(), self.conn_id);
        let _ = hub.touch(worker_id, conn_id, None);
        match msg {
            WorkerMsg::Heartbeat { load } => self.heartbeat(load).await,
            WorkerMsg::Capabilities { capabilities } => {
                hub.capabilities_changed(worker_id, conn_id, capabilities).await;
            }
            WorkerMsg::ExecWaits { exec_id, up_to_secs } => hub.exec_waits(worker_id, &exec_id, up_to_secs).await,
            WorkerMsg::ExecOutput { exec_id, chunk } => self.exec_output(exec_id, chunk),
            WorkerMsg::ExecRefused { exec_id, reason } => self.exec_refused(&exec_id, &reason).await,
            WorkerMsg::ExecDone { exec_id, output, duration_ms } => {
                return self.exec_done(exec_id, output, duration_ms).await;
            }
            WorkerMsg::Drained => self.drained().await,
            WorkerMsg::Renew { csr_pem } => {
                let answer = hub.renew(worker_id, &self.s.peer, &csr_pem).await;
                hub.answer(worker_id, conn_id, answer).await;
            }
            WorkerMsg::Update { request, status } => hub.update_said(worker_id, conn_id, request, status).await,
            other @ (WorkerMsg::Enroll { .. } | WorkerMsg::Hello { .. }) => {
                tracing::warn!(message = ?other, "unexpected message in a session");
            }
        }
        true
    }

    async fn heartbeat(&self, load: Load) {
        let recovered = self.hub.touch(&self.s.worker_id, self.conn_id, Some(load));
        let load = encode_state("load", &load);
        if let Err(e) = self.hub.store.worker_heartbeat(&self.s.worker_id, &load).await {
            tracing::warn!(error = %e, "could not record a heartbeat");
        }
        self.hub.emit(HubEvent::Workers);
        if recovered {
            // The disk has room again: let held agents go on or move here.
            let (hub, worker) = (std::sync::Arc::clone(self.hub), self.s.worker_id.clone());
            tokio::spawn(async move { hub.resume_evacuated(&worker).await });
        }
    }

    fn exec_output(&self, exec_id: String, chunk: String) {
        let mut live = self.hub.live();
        if !live.owned_by(&exec_id, &self.s.worker_id) {
            drop(live);
            tracing::debug!(exec = %exec_id, "output for an exec this worker was not sent; dropped");
            return;
        }
        live.push(&exec_id, &chunk);
        drop(live);
        self.hub.emit(HubEvent::ExecOutput { exec_id, chunk });
    }

    async fn exec_refused(&mut self, exec_id: &str, reason: &str) {
        tracing::info!(exec = %exec_id, %reason, "the worker did not take an exec; it waits");
        match self.hub.store.requeue_exec(exec_id, &self.s.worker_id).await {
            Ok(true) => self.waiting = true,
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "could not requeue an exec"),
        }
    }

    /// Has a result stored beside the session: the next result is of another call, whose agent must not
    /// wait until this one is on the disk. Returns whether the session goes on.
    async fn exec_done(&mut self, exec_id: String, output: ToolOutput, duration_ms: u64) -> bool {
        let Ok(permit) = Arc::clone(&self.results).acquire_owned().await else { return false };
        // A call finished, so there is room again for what it turned away.
        let room = std::mem::take(&mut self.waiting);
        let (hub, worker_id) = (Arc::clone(self.hub), self.s.worker_id.clone());
        let store = async move {
            hub.exec_done(&worker_id, exec_id, output, duration_ms).await;
            drop(permit);
            if room {
                hub.resend_open(&worker_id, &[], true).await;
            }
        };
        self.hub.sessions.spawn(store.in_current_span());
        true
    }

    async fn drained(&self) {
        if let Err(e) = self.hub.store.set_worker_state(&self.s.worker_id, WorkerState::Drained).await {
            tracing::warn!(error = %e, "could not record the drain");
        }
        self.hub.emit(HubEvent::Workers);
    }
}
