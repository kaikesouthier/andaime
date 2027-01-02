//! Worker control channels and their session loops.

mod listener;

use super::{Conn, Hub, HubEvent, SEND_TIMEOUT, SESSION_QUEUE, clean_name};
use crate::serve::Peer;
use andaime_proto::{Capabilities, ControllerMsg, Load, WorkerMsg};
use andaime_store::{ExecRow, ExecState, Level, NewEvent, WorkerState};
use axum::extract::ws::{Message, WebSocket};
use futures::stream::{SplitSink, SplitStream};
use futures::{Sink, SinkExt, StreamExt};
use listener::Listener;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// A new connection has this long to say who it is.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long closing a healthy session socket may take; a peer that stopped reading is dropped.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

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
        let worker_id = s.worker_id.as_str();
        let draining = self.is_draining(worker_id).await;
        let (tx, rx) = mpsc::channel::<ControllerMsg>(SESSION_QUEUE);
        let cancel = CancellationToken::new();
        let conn_id = self.enter(&s, tx, draining, cancel.clone());
        let left = self.is_back(worker_id);
        if !self.welcome(&s, conn_id, draining, &mut sink).await {
            self.end_session(&s, conn_id).await;
            return;
        }
        self.tell_connected(&s).await;
        if !draining {
            // A worker that took work again lets held agents go on or move here.
            let (hub, worker) = (Arc::clone(&self), s.worker_id.clone());
            tokio::spawn(async move { hub.resume_evacuated(&worker).await });
        }
        let mut writer = tokio::spawn(write_out(rx, sink, cancel));

        self.cancel_given_up(worker_id, conn_id, &running).await;
        self.clear_left(worker_id, left).await;
        // Re-send what it never answered, except what it says it is still running.
        self.resend_open(worker_id, &running, false).await;
        let mut listener = Listener::new(&self, &s, conn_id);
        loop {
            let msg = tokio::select! {
                m = next_msg(&mut stream) => m,
                // The writer ends when the hub dropped the connection (replaced, reaped, stuck).
                _ = &mut writer => break,
                () = self.shutdown.cancelled() => break,
            };
            let Some(msg) = msg else { break };
            if !listener.hear(msg).await {
                break;
            }
        }
        // Dropping the sender lets the writer close the socket.
        self.drop_connection_if(worker_id, conn_id);
        if !writer.is_finished() && tokio::time::timeout(Duration::from_secs(2), &mut writer).await.is_err() {
            writer.abort();
        }
        self.end_session(&s, conn_id).await;
    }

    /// Whether the worker takes no work for now, by the owner's word or a quarantine.
    async fn is_draining(&self, worker_id: &str) -> bool {
        // Remember a durable quarantine (also across a controller restart) before deciding
        // whether this connection takes work; a quarantined worker is drained like an owner
        // drain, but stays connected for doctor and repair calls.
        self.refresh_quarantine(worker_id).await;
        let quarantined = self.cached_quarantined(worker_id);
        // A drain outlives the connection: the owner asked for it, not this session.
        match self.store.worker(worker_id).await {
            Ok(Some(w)) => w.draining || quarantined,
            Ok(None) => quarantined,
            Err(e) => {
                tracing::warn!(error = %e, "could not read the worker's state");
                quarantined
            }
        }
    }

    /// Makes `s` the connection of its worker, whose messages go to `tx`. Returns the connection's id.
    fn enter(&self, s: &Session, tx: mpsc::Sender<ControllerMsg>, draining: bool, cancel: CancellationToken) -> u64 {
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let conn = Conn {
            conn_id,
            tx: Some(tx),
            cancel,
            name: s.name.clone(),
            address: s.peer.addr.to_string(),
            connected: now,
            last_seen: now,
            silent: false,
            draining,
            capabilities: s.capabilities.clone(),
            load: Load::default(),
            short_since: None,
        };
        if let Some(old) = self.conns().insert(s.worker_id.clone(), conn) {
            old.cancel.cancel();
            tracing::info!("a new connection replaces the old one");
        }
        conn_id
    }

    /// Welcomes the worker and tells it whether it drains. Whether the session goes on: not if the worker was
    /// revoked meanwhile, or is gone again.
    async fn welcome<S>(&self, s: &Session, conn_id: u64, draining: bool, sink: &mut S) -> bool
    where
        S: Sink<Message> + Unpin,
    {
        // A revoke between admission and the insert in `enter` found no connection to drop: look again.
        if let Err(reason) = self.worker_of(&s.peer).await {
            return self.refuse_welcome(s, conn_id, reason, sink).await;
        }
        self.welcome_unrevoked(s, conn_id, draining, sink).await
    }

    /// The rest of [`welcome`], once the certificate was read as unrevoked. A revocation may have
    /// committed since that read; it drops the connection after committing ([`Hub::revoke`]), so a
    /// connection that is no longer live must not be recorded online or welcomed.
    async fn welcome_unrevoked<S>(&self, s: &Session, conn_id: u64, draining: bool, sink: &mut S) -> bool
    where
        S: Sink<Message> + Unpin,
    {
        let worker_id = &s.worker_id;
        if !self.connection_live(worker_id, conn_id) {
            return self.refuse_welcome(s, conn_id, "this worker was revoked".into(), sink).await;
        }
        let caps = encode_state("capabilities", &s.capabilities);
        if let Err(e) = self.store.worker_connected(worker_id, &s.peer.addr.to_string(), &caps).await {
            tracing::warn!(error = %e, "could not record the connection");
        }
        if !self.connection_live(worker_id, conn_id) {
            return self.refuse_welcome(s, conn_id, "this worker was revoked".into(), sink).await;
        }
        let heartbeat_secs = u32::try_from(self.heartbeat.as_secs()).unwrap_or(u32::MAX);
        if !send(sink, &ControllerMsg::Welcome { worker_id: worker_id.clone(), heartbeat_secs }).await {
            return false;
        }
        // The worker keeps its drain across reconnects, so tell it either way: an undrain sent
        // while it was away reaches it now.
        let state = if draining { ControllerMsg::Drain } else { ControllerMsg::Undrain };
        if !send(sink, &state).await {
            return false;
        }
        if draining && let Err(e) = self.store.set_worker_state(worker_id, WorkerState::Draining).await {
            tracing::warn!(error = %e, "could not record the drain");
        }
        true
    }

    async fn refuse_welcome<S>(&self, s: &Session, conn_id: u64, reason: String, sink: &mut S) -> bool
    where
        S: Sink<Message> + Unpin,
    {
        tracing::warn!(%reason, "the worker was not welcomed");
        let _ = send(sink, &ControllerMsg::Refused { reason }).await;
        self.drop_connection_if(&s.worker_id, conn_id);
        false
    }

    /// Whether `conn_id` is still `worker_id`'s live connection: not replaced, dropped or cancelled.
    fn connection_live(&self, worker_id: &str, conn_id: u64) -> bool {
        self.conns().get(worker_id).is_some_and(|c| c.conn_id == conn_id && c.tx.is_some() && !c.cancel.is_cancelled())
    }

    async fn tell_connected(&self, s: &Session) {
        let worker_id = &s.worker_id;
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
            if mine && let Some(old) = conns.remove(&s.worker_id) {
                old.cancel.cancel();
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

    /// Records a word from the worker. Returns whether its disk stopped being full since (a
    /// heartbeat with room, or the end of a short disk-full hold), so waiting agents may go on.
    pub(super) fn touch(&self, worker_id: &str, conn_id: u64, load: Option<Load>) -> bool {
        let was_low = self.worker_disk_low(worker_id);
        let (old_short, now_load, heart) = {
            let mut conns = self.conns();
            let Some(c) = conns.get_mut(worker_id).filter(|c| c.conn_id == conn_id) else { return false };
            c.last_seen = Instant::now();
            let old_short = c.load.short_of_disk();
            let heart = load.is_some();
            if let Some(load) = load {
                if load.disk_total_mb > 0 {
                    c.capabilities.disk_free_mb = load.disk_free_mb;
                }
                c.load = load;
                c.short_since = if load.short_of_disk() { c.short_since.or(Some(c.last_seen)) } else { None };
            }
            (old_short, c.load, heart)
        };
        // A heartbeat reporting room clears the early hold a full-disk call set.
        if heart && now_load.disk_total_mb > 0 && !now_load.short_of_disk() {
            self.clear_disk_low(worker_id);
        }
        let new_short = now_load.short_of_disk() || self.worker_disk_low(worker_id);
        (old_short || was_low) && !new_short
    }

    pub(super) fn drop_connection_if(&self, worker_id: &str, conn_id: u64) {
        if let Some(c) = self.conns().get_mut(worker_id).filter(|c| c.conn_id == conn_id) {
            c.tx = None;
            c.cancel.cancel();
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

/// Sends what comes from `rx` until nobody sends any more, the hub cancels the connection, or a
/// write stalls, then closes the socket. A peer that stopped reading is dropped rather than
/// holding the session and its connection slot forever.
async fn write_out<S>(mut rx: mpsc::Receiver<ControllerMsg>, mut sink: S, cancel: CancellationToken)
where
    S: Sink<Message> + Unpin,
{
    loop {
        let msg = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            msg = rx.recv() => match msg {
                Some(msg) => msg,
                None => break,
            },
        };
        let went = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            went = send(&mut sink, &msg) => went,
        };
        if !went {
            // Cancelled or stalled: drop the socket at once, without waiting for a close.
            return;
        }
    }
    if tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await.is_err() {
        tracing::warn!("the peer stopped reading; dropping its connection");
    }
}

/// Sends one message, waiting at most [`SEND_TIMEOUT`] for the peer to take it. Returns whether
/// it went out.
async fn send<S>(sink: &mut S, msg: &ControllerMsg) -> bool
where
    S: Sink<Message> + Unpin,
{
    let text = match msg.to_json() {
        Ok(text) => text,
        Err(e) => {
            tracing::error!(error = %e, "could not encode a control message");
            return true;
        }
    };
    if let Ok(result) = tokio::time::timeout(SEND_TIMEOUT, sink.send(Message::Text(text.into()))).await {
        result.is_ok()
    } else {
        tracing::warn!("the peer stopped reading; dropping its connection");
        false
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
    use crate::hub::HubError;
    use crate::hub::testing::hub_with_worker;
    use andaime_store::NewExec;
    use serde_json::json;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::task::{Context, Poll};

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

    /// A sink whose flush never finishes: the peer stopped reading.
    struct StalledSink {
        reached_flush: Arc<tokio::sync::Notify>,
        closed: Arc<AtomicBool>,
    }

    impl Sink<Message> for StalledSink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.reached_flush.notify_one();
            Poll::Pending
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.closed.store(true, Ordering::SeqCst);
            Poll::Pending
        }
    }

    /// A sink that takes every message at once.
    #[derive(Clone, Default)]
    struct ReadySink {
        sent: Arc<Mutex<Vec<String>>>,
        closed: Arc<AtomicBool>,
    }

    impl Sink<Message> for ReadySink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, msg: Message) -> Result<(), Self::Error> {
            if let Message::Text(text) = msg {
                self.sent.lock().unwrap().push(text.to_string());
            }
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.closed.store(true, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_send_times_out_and_drops_the_socket() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(ControllerMsg::Drain).await.unwrap();
        let reached_flush = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let sink = StalledSink { reached_flush: Arc::clone(&reached_flush), closed: Arc::clone(&closed) };
        let mut writer = tokio::spawn(write_out(rx, sink, CancellationToken::new()));
        reached_flush.notified().await;
        assert!(!writer.is_finished(), "the write is stuck");
        tokio::time::advance(SEND_TIMEOUT + Duration::from_millis(1)).await;
        let ended = tokio::time::timeout(Duration::from_secs(1), &mut writer).await;
        assert!(ended.is_ok(), "a stalled send must not hold the writer");
        ended.unwrap().unwrap();
        assert!(!closed.load(Ordering::SeqCst), "a stalled socket is dropped, not closed gracefully");
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_stalled_send_ends_the_writer_at_once() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(ControllerMsg::Drain).await.unwrap();
        let reached_flush = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let sink = StalledSink { reached_flush: Arc::clone(&reached_flush), closed: Arc::clone(&closed) };
        let cancel = CancellationToken::new();
        let mut writer = tokio::spawn(write_out(rx, sink, cancel.clone()));
        reached_flush.notified().await;
        let at = tokio::time::Instant::now();
        cancel.cancel();
        let ended = tokio::time::timeout(Duration::from_millis(100), &mut writer).await;
        assert!(ended.is_ok(), "a cancelled writer stops without waiting for the send timeout");
        ended.unwrap().unwrap();
        assert_eq!(at.elapsed(), Duration::ZERO, "and the clock did not move");
        assert!(!closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_healthy_writer_sends_every_message_then_closes() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(ControllerMsg::Drain).await.unwrap();
        tx.send(ControllerMsg::Undrain).await.unwrap();
        drop(tx);
        let sink = ReadySink::default();
        write_out(rx, sink.clone(), CancellationToken::new()).await;
        let sent = sink.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("drain"), "{sent:?}");
        assert!(sent[1].contains("undrain"), "{sent:?}");
        assert!(sink.closed.load(Ordering::SeqCst), "a healthy session closes its socket");
    }

    #[tokio::test]
    async fn dropping_replacing_or_reaping_a_connection_cancels_its_writer() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let session = Session {
            worker_id: id.clone(),
            name: "w".into(),
            capabilities: Capabilities::default(),
            peer: Peer { addr: "127.0.0.1:9".parse().unwrap(), cert_fingerprint: None, cert_key: None },
        };
        let (tx, _rx) = mpsc::channel(4);
        let first = CancellationToken::new();
        let first_id = hub.enter(&session, tx, false, first.clone());
        let (tx, _rx) = mpsc::channel(4);
        let second = CancellationToken::new();
        let second_id = hub.enter(&session, tx, false, second.clone());
        assert!(first.is_cancelled(), "replacing a connection cancels the old writer");
        assert!(!second.is_cancelled());
        hub.drop_connection_if(&id, first_id);
        assert!(!second.is_cancelled(), "another session's id leaves it alone");
        hub.drop_connection_if(&id, second_id);
        assert!(second.is_cancelled());
        let (tx, _rx) = mpsc::channel(4);
        let third = CancellationToken::new();
        hub.enter(&session, tx, false, third.clone());
        hub.hears_nothing(60);
        assert!(third.is_cancelled(), "reaping a silent connection cancels its writer");
        let (tx, _rx) = mpsc::channel(4);
        let fourth = CancellationToken::new();
        hub.enter(&session, tx, false, fourth.clone());
        hub.drop_connection(&id);
        assert!(fourth.is_cancelled());
        hub.store.close().await;
    }

    /// A revoke that commits after a reconnect's revocation read, with the reconnect inserted
    /// after revoke's first drop: the drop after the commit and the welcome's recheck keep the
    /// revoked worker out.
    #[tokio::test]
    async fn a_revoke_racing_a_reconnect_drops_it_and_refuses_the_welcome() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let peer =
            Peer { addr: "127.0.0.1:9".parse().unwrap(), cert_fingerprint: Some(format!("fp-{id}")), cert_key: None };
        let session = |name: &str| Session {
            worker_id: id.clone(),
            name: name.into(),
            capabilities: Capabilities::default(),
            peer: peer.clone(),
        };

        // Hold the store's write lock so the revoke's commit waits while a reconnect enters.
        let lock = rusqlite::Connection::open(dir.path().join("t.db")).unwrap();
        lock.busy_timeout(Duration::from_secs(5)).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let first_cancel = CancellationToken::new();
        let first = hub.enter(&session("first"), tx, false, first_cancel.clone());
        let revoking = Arc::clone(&hub);
        let target = id.clone();
        let revoke = tokio::spawn(async move { revoking.revoke(&target).await });
        // Its first drop ran before the reconnect: only the drop after the commit can catch it.
        first_cancel.cancelled().await;
        assert!(!hub.connection_live(&id, first));

        let (tx, _rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let conn_id = hub.enter(&session("reconnect"), tx, false, cancel.clone());
        assert!(hub.connection_live(&id, conn_id), "the reconnect entered after the first drop");
        assert_eq!(hub.worker_of(&peer).await, Ok(id.clone()), "the revocation read is stale but passes");

        // Let the revoke commit.
        lock.execute_batch("ROLLBACK").unwrap();
        drop(lock);
        assert!(revoke.await.unwrap().unwrap());
        assert!(cancel.is_cancelled(), "the connection that raced the commit is dropped");

        // The welcome sees the dropped connection: no Welcome, and a refusal instead.
        let mut sink = ReadySink::default();
        assert!(!hub.welcome_unrevoked(&session("reconnect"), conn_id, false, &mut sink).await);
        {
            let sent = sink.sent.lock().unwrap();
            assert!(sent.iter().all(|m| !m.contains("welcome")), "{sent:?}");
            assert!(sent.iter().any(|m| m.contains("revoked")), "{sent:?}");
        }
        hub.end_session(&session("reconnect"), conn_id).await;
        assert!(!hub.conns().contains_key(&id), "the revoked worker is not left in conns");
        assert!(hub.live_workers().is_empty(), "nor shown live");

        let refused = hub
            .exec(NewExec {
                id: Some("builder-01.1.1.0".into()),
                worker_id: id.clone(),
                tool: "shell".into(),
                input: json!({"command": "pytest"}),
                cwd: None,
                timeout_secs: 60,
                requested_by: "builder-01".into(),
            })
            .await;
        assert!(matches!(refused, Err(HubError::Revoked(_))), "{refused:?}");
        assert!(hub.store.open_execs(&id).await.unwrap().is_empty());
        hub.store.close().await;
    }
}
