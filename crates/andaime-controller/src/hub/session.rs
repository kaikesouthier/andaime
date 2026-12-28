//! Worker control channels and their session loops.

use super::{Conn, Hub, HubEvent, SESSION_QUEUE, clean_name};
use crate::serve::Peer;
use andaime_proto::{Capabilities, ControllerMsg, Load, WorkerMsg};
use andaime_store::{ExecRow, ExecState, Level, NewEvent, WorkerState};
use axum::extract::ws::{Message, WebSocket};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;
use tracing::Instrument;

/// A new connection has this long to say who it is.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Results of one worker that are being stored at once; the rest wait on its connection.
const RESULTS_AT_ONCE: usize = 32;

struct Session {
    worker_id: String,
    name: String,
    capabilities: Capabilities,
    peer: Peer,
}

impl Hub {
    // ---- control channels -----------------------------------------------------------------------

    /// Runs one control channel to its end: an enrollment, or a worker's session.
    pub async fn control(self: Arc<Self>, socket: WebSocket, peer: Peer) {
        let hub = Arc::clone(&self);
        let span = tracing::info_span!("conn", addr = %peer.addr);
        self.sessions.track_future(hub.control_inner(socket, peer).instrument(span)).await;
    }

    async fn control_inner(self: Arc<Self>, socket: WebSocket, peer: Peer) {
        let (mut sink, mut stream) = socket.split();
        let first = tokio::select! {
            m = tokio::time::timeout(FIRST_MESSAGE_TIMEOUT, next_msg(&mut stream)) => m,
            () = self.shutdown.cancelled() => return,
        };
        let Ok(Some(first)) = first else { return };
        match first {
            WorkerMsg::Enroll { protocol, version, token, name, csr_pem, capabilities, .. } => {
                let reply = self.enroll(protocol, &version, &token, &name, csr_pem, &capabilities, &peer).await;
                send(&mut sink, &reply).await;
                if let Err(e) = sink.close().await {
                    tracing::debug!(error = %e, "closing an enrollment connection");
                }
            }
            WorkerMsg::Hello { protocol, version, name, capabilities, running, .. } => {
                match self.admit(protocol, &peer).await {
                    Ok(worker_id) => {
                        if !version.is_empty()
                            && let Err(e) = self.store.set_worker_version(&worker_id, &version).await
                        {
                            tracing::warn!(worker = %worker_id, error = %e, "could not record a worker's version");
                        }
                        let span = tracing::info_span!("worker", id = %worker_id);
                        let session = Session { worker_id, name: clean_name(&name, &capabilities), capabilities, peer };
                        self.session(session, running, sink, stream).instrument(span).await;
                    }
                    Err(reason) => {
                        // The refusal is all the worker gets; a failed send changes nothing.
                        let _ = send(&mut sink, &ControllerMsg::Refused { reason }).await;
                    }
                }
            }
            other => tracing::warn!(message = ?other, "unexpected first message on the control channel"),
        }
    }

    async fn session(
        self: Arc<Self>,
        s: Session,
        running: Vec<String>,
        mut sink: SplitSink<WebSocket, Message>,
        mut stream: SplitStream<WebSocket>,
    ) {
        let worker_id = s.worker_id.clone();
        // Remember a durable quarantine (also across a controller restart) before deciding
        // whether this connection takes work; a quarantined worker is drained like an owner
        // drain, but stays connected for doctor and repair calls.
        self.refresh_quarantine(&worker_id).await;
        let quarantined = self.cached_quarantined(&worker_id);
        // A drain outlives the connection: the owner asked for it, not this session.
        let draining = match self.store.worker(&worker_id).await {
            Ok(Some(w)) => w.draining || quarantined,
            Ok(None) => quarantined,
            Err(e) => {
                tracing::warn!(error = %e, "could not read the worker's state");
                quarantined
            }
        };
        let (tx, mut rx) = mpsc::channel::<ControllerMsg>(SESSION_QUEUE);
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let conn = Conn {
            conn_id,
            tx: Some(tx),
            name: s.name.clone(),
            address: s.peer.addr.to_string(),
            connected: now,
            last_seen: now,
            silent: false,
            draining,
            capabilities: s.capabilities.clone(),
            load: Load::default(),
        };
        if self.conns().insert(worker_id.clone(), conn).is_some() {
            tracing::info!("a new connection replaces the old one");
        }
        let left = self.is_back(&worker_id);
        // A revoke between admission and the insert above found no connection to drop: look again.
        if let Err(reason) = self.worker_of(&s.peer).await {
            tracing::warn!(%reason, "the worker was revoked while connecting");
            let _ = send(&mut sink, &ControllerMsg::Refused { reason }).await;
            self.drop_connection_if(&worker_id, conn_id);
            self.end_session(&s, conn_id).await;
            return;
        }
        let caps = encode_state("capabilities", &s.capabilities);
        if let Err(e) = self.store.worker_connected(&worker_id, &s.peer.addr.to_string(), &caps).await {
            tracing::warn!(error = %e, "could not record the connection");
        }
        let heartbeat_secs = u32::try_from(self.heartbeat.as_secs()).unwrap_or(u32::MAX);
        if !send(&mut sink, &ControllerMsg::Welcome { worker_id: worker_id.clone(), heartbeat_secs }).await {
            self.end_session(&s, conn_id).await;
            return;
        }
        // The worker keeps its drain across reconnects, so tell it either way: an undrain sent
        // while it was away reaches it now.
        let state = if draining { ControllerMsg::Drain } else { ControllerMsg::Undrain };
        if !send(&mut sink, &state).await {
            self.end_session(&s, conn_id).await;
            return;
        }
        if draining && let Err(e) = self.store.set_worker_state(&worker_id, WorkerState::Draining).await {
            tracing::warn!(error = %e, "could not record the drain");
        }
        tracing::info!(name = %s.name, "worker connected");
        self.event(NewEvent {
            level: Level::Info,
            kind: "worker",
            subject: worker_id.clone(),
            title: format!("Worker {worker_id} connected"),
            detail: format!("{} from {}", s.name, s.peer.addr.ip()),
            link: "fleet",
        })
        .await;
        self.emit(HubEvent::Workers);

        let mut writer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if !send(&mut sink, &msg).await {
                    break;
                }
            }
            if let Err(e) = sink.close().await {
                tracing::debug!(error = %e, "closing a session");
            }
        });

        self.cancel_given_up(&worker_id, conn_id, &running).await;
        self.clear_left(&worker_id, left).await;
        // Re-send what it never answered, except what it says it is still running.
        self.resend_open(&worker_id, &running, false).await;
        let results = Arc::new(Semaphore::new(RESULTS_AT_ONCE));
        // The worker turned an exec away for being too busy: send open ones again after a call ends.
        let mut waiting = false;

        loop {
            let msg = tokio::select! {
                m = next_msg(&mut stream) => m,
                // The writer ends when the hub dropped the connection (replaced, reaped, stuck).
                _ = &mut writer => break,
                () = self.shutdown.cancelled() => break,
            };
            let Some(msg) = msg else { break };
            self.touch(&worker_id, conn_id, None);
            match msg {
                WorkerMsg::Heartbeat { load } => {
                    self.touch(&worker_id, conn_id, Some(load));
                    let load = encode_state("load", &load);
                    if let Err(e) = self.store.worker_heartbeat(&worker_id, &load).await {
                        tracing::warn!(error = %e, "could not record a heartbeat");
                    }
                    self.emit(HubEvent::Workers);
                }
                WorkerMsg::Capabilities { capabilities } => {
                    self.capabilities_changed(&worker_id, conn_id, capabilities).await;
                }
                WorkerMsg::ExecWaits { exec_id, up_to_secs } => {
                    self.exec_waits(&worker_id, &exec_id, up_to_secs).await;
                }
                WorkerMsg::ExecOutput { exec_id, chunk } => {
                    let mut live = self.live();
                    if !live.owned_by(&exec_id, &worker_id) {
                        drop(live);
                        tracing::debug!(exec = %exec_id, "output for an exec this worker was not sent; dropped");
                        continue;
                    }
                    live.push(&exec_id, &chunk);
                    drop(live);
                    self.emit(HubEvent::ExecOutput { exec_id, chunk });
                }
                WorkerMsg::ExecRefused { exec_id, reason } => {
                    tracing::info!(exec = %exec_id, %reason, "the worker did not take an exec; it waits");
                    match self.store.requeue_exec(&exec_id, &worker_id).await {
                        Ok(true) => waiting = true,
                        Ok(false) => {}
                        Err(e) => tracing::warn!(error = %e, "could not requeue an exec"),
                    }
                }
                WorkerMsg::ExecDone { exec_id, output, duration_ms } => {
                    // Beside the session: the next result is of another call, whose agent must not
                    // wait until this one is on the disk.
                    let Ok(permit) = Arc::clone(&results).acquire_owned().await else { break };
                    // A call finished, so there is room again for what it turned away.
                    let room = std::mem::take(&mut waiting);
                    let (hub, worker_id) = (Arc::clone(&self), worker_id.clone());
                    let store = async move {
                        hub.exec_done(&worker_id, exec_id, output, duration_ms).await;
                        drop(permit);
                        if room {
                            hub.resend_open(&worker_id, &[], true).await;
                        }
                    };
                    self.sessions.spawn(store.in_current_span());
                }
                WorkerMsg::Drained => {
                    if let Err(e) = self.store.set_worker_state(&worker_id, WorkerState::Drained).await {
                        tracing::warn!(error = %e, "could not record the drain");
                    }
                    self.emit(HubEvent::Workers);
                }
                WorkerMsg::Renew { csr_pem } => {
                    let answer = self.renew(&worker_id, &s.peer, &csr_pem).await;
                    self.answer(&worker_id, conn_id, answer).await;
                }
                WorkerMsg::Update { request, status } => {
                    self.update_said(&worker_id, conn_id, request, status).await;
                }
                other @ (WorkerMsg::Enroll { .. } | WorkerMsg::Hello { .. }) => {
                    tracing::warn!(message = ?other, "unexpected message in a session");
                }
            }
        }
        // Dropping the sender lets the writer close the socket.
        self.drop_connection_if(&worker_id, conn_id);
        if !writer.is_finished() && tokio::time::timeout(Duration::from_secs(2), &mut writer).await.is_err() {
            writer.abort();
        }
        self.end_session(&s, conn_id).await;
    }

    /// Session `conn_id` of `worker_id` says what the worker can do now, as when it has built its
    /// sandbox image.
    async fn capabilities_changed(&self, worker_id: &str, conn_id: u64, capabilities: Capabilities) {
        let stored = encode_state("capabilities", &capabilities);
        {
            let mut conns = self.conns();
            let Some(conn) = conns.get_mut(worker_id).filter(|c| c.conn_id == conn_id) else { return };
            tracing::info!(
                sandboxes = capabilities.sandbox.ready,
                problem = capabilities.sandbox.problem.as_deref(),
                "what the worker can do changed"
            );
            conn.capabilities = capabilities;
        }
        if let Err(e) = self.store.set_worker_capabilities(worker_id, &stored).await {
            tracing::warn!(error = %e, "could not record what a worker can do");
        }
        self.emit(HubEvent::Workers);
    }

    /// Cancels the calls in `running` that nobody waits for any more: they were given up while
    /// the worker was away, so their cancel could not reach it, and they would hold its slots
    /// until they end on their own. The answer to a cancelled call is dropped: it has one already.
    pub(super) async fn cancel_given_up(&self, worker_id: &str, conn_id: u64, running: &[String]) {
        if running.is_empty() {
            return;
        }
        let open = match self.store.open_execs(worker_id).await {
            Ok(open) => open,
            Err(e) => {
                tracing::warn!(error = %e, "could not read open execs; cancelling none");
                return;
            }
        };
        for exec_id in running.iter().filter(|id| !open.iter().any(|r| r.id == **id)) {
            tracing::info!(exec = %exec_id, "the worker still runs a call that was given up; cancelling it");
            self.answer(worker_id, conn_id, ControllerMsg::Cancel { exec_id: exec_id.clone() }).await;
        }
    }

    /// Sends a worker its open execs again (only those it never took, with `only_queued`),
    /// except those in `running`. Sending one twice is harmless: the worker answers a known id
    /// from its journal.
    pub(super) async fn resend_open(&self, worker_id: &str, running: &[String], only_queued: bool) {
        match self.store.open_execs(worker_id).await {
            Ok(open) => {
                let wanted = |r: &&ExecRow| !running.contains(&r.id) && (!only_queued || r.state == ExecState::Queued);
                for row in open.iter().filter(wanted) {
                    self.dispatch(row).await;
                }
                // What it still runs from before a reconnect streams its output to this session.
                let mine: Vec<&ExecRow> = open.iter().filter(|r| running.contains(&r.id)).collect();
                let mut live = self.live();
                for row in mine {
                    live.sent(Arc::new(row.clone()), None);
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not read open execs"),
        }
    }

    /// Records the end of a session, unless a newer connection of the same worker took over.
    async fn end_session(&self, s: &Session, conn_id: u64) {
        let mine = {
            let mut conns = self.conns();
            let mine = conns.get(&s.worker_id).is_some_and(|c| c.conn_id == conn_id);
            if mine {
                conns.remove(&s.worker_id);
            }
            mine
        };
        if !mine {
            return;
        }
        if let Err(e) = self.store.set_worker_state(&s.worker_id, WorkerState::Offline).await {
            tracing::warn!(error = %e, "could not record the disconnection");
        }
        // A worker that restarts for an update is no news. Seen live: the owner read that four workers "keep dropping",
        // and each time it had been the next version.
        if self.installs(&s.worker_id).await {
            tracing::info!("the worker restarts for its update");
        } else if !self.shutdown.is_cancelled() {
            tracing::warn!("worker disconnected");
            self.event(NewEvent {
                level: Level::Warn,
                kind: "worker",
                subject: s.worker_id.clone(),
                title: format!("Worker {} went offline", s.worker_id),
                detail: format!("{} closed its control channel or stopped answering.", s.name),
                link: "fleet",
            })
            .await;
        }
        self.emit(HubEvent::Workers);
    }

    fn touch(&self, worker_id: &str, conn_id: u64, load: Option<Load>) {
        if let Some(c) = self.conns().get_mut(worker_id).filter(|c| c.conn_id == conn_id) {
            c.last_seen = Instant::now();
            if let Some(load) = load {
                if load.disk_total_mb > 0 {
                    c.capabilities.disk_free_mb = load.disk_free_mb;
                }
                c.load = load;
            }
        }
    }

    pub(super) fn drop_connection_if(&self, worker_id: &str, conn_id: u64) {
        if let Some(c) = self.conns().get_mut(worker_id).filter(|c| c.conn_id == conn_id) {
            c.tx = None;
        }
    }
}

/// Encodes a worker's capabilities or load for the store. A value that cannot be encoded is an
/// error in the log, never a silent `null`; `null` is still stored so the session goes on.
fn encode_state<T: serde::Serialize + ?Sized>(what: &'static str, value: &T) -> Value {
    match serde_json::to_value(value) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, what, "could not encode worker state");
            Value::Null
        }
    }
}

/// Sends one message. Returns whether it went out.
async fn send(sink: &mut SplitSink<WebSocket, Message>, msg: &ControllerMsg) -> bool {
    match msg.to_json() {
        Ok(text) => sink.send(Message::Text(text.into())).await.is_ok(),
        Err(e) => {
            tracing::error!(error = %e, "could not encode a control message");
            true
        }
    }
}

async fn next_msg(stream: &mut SplitStream<WebSocket>) -> Option<WorkerMsg> {
    while let Some(frame) = stream.next().await {
        match frame.ok()? {
            Message::Text(text) => match WorkerMsg::from_json(text.as_str()) {
                Ok(msg) => return Some(msg),
                Err(e) => tracing::warn!(error = %e, "an unreadable message from a worker"),
            },
            Message::Close(_) => return None,
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Broken;

    impl serde::Serialize for Broken {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("boom"))
        }
    }

    #[test]
    fn state_that_cannot_be_encoded_is_logged_and_kept_as_null() {
        assert_eq!(encode_state("test", &Broken), Value::Null);
        let load = encode_state("load", &Load::default());
        assert!(load.is_object());
        assert_eq!(load["running"], 0);
    }
}
