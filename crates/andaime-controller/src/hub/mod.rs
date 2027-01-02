//! The worker hub: enrollment, the control channels of connected workers, and execs.
//!
//! Exec delivery is at least once, with an idempotency key. An exec is stored before it is
//! sent, and sent again after every reconnect until a result arrives; the worker runs each id at
//! most once. A result that arrives twice is stored once.
//!
//! What is asked about each call is kept in memory while it is on its way ([`LiveOutput`]), and its
//! result is handed to whoever waits for it: a call costs the store two writes, one when it goes out
//! and one when its result is there, and no read.
//!
//! Each session has a bounded outgoing queue. A worker too slow to take its messages is
//! disconnected, and gets what it missed again when it reconnects.
//!
//! An agent's exec carries its sandbox, stored with it and sent with it every time. It goes
//! only to a worker that can run that sandbox ([`crate::sandbox::fit`]); to any other it is
//! failed, unrun, and never sent without its sandbox. The requests a sandboxed call's network
//! profile refused are recorded for the panel's Network page.
//!
//! Workers renew their certificates over their sessions ([`renew`]), and get new versions of
//! themselves the same way ([`update`]).

mod enroll;
mod exec;
mod faults;
mod gone;
mod ops;
mod output;
mod renew;
mod result;
mod session;
mod update;

pub use faults::{
    FS_FULL, Fault, classify_fault, classify_text, informative_line, is_hard_fault, is_worker_attributable, typed_fault,
};
pub(crate) use gone::gone_loop;
pub use ops::WorkerOpError;
pub(crate) use ops::{doctor_loop, leftovers_loop};
pub use renew::Rekeyed;
pub use update::{Rollout, RolloutState, RolloutWorker, WorkerUpdate};

use crate::config::WebProxy;
use crate::gate::LoginGate;
use crate::pictures::Pictures;
use crate::services::Services;
use andaime_pki::Ca;
use andaime_proto::{Capabilities, ControllerMsg, EgressTotals, Load};
use andaime_store::{ExecRow, Level, NewEvent, REVOKED_EXEC_REASON, Store, StoreError, WorkerState};
use enroll::Refusals;
use output::LiveOutput;
use result::COMES_BACK;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Messages waiting to go out to one worker.
const SESSION_QUEUE: usize = 256;
/// How long a message may wait for room in a session's queue before the worker counts as stuck.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Hub events buffered for slow panel subscribers; a subscriber that falls behind refreshes.
const EVENT_BUFFER: usize = 1024;
/// The longest worker name kept.
const MAX_NAME_CHARS: usize = 64;

/// What went wrong in a hub call.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("there is no worker {0}")]
    NoSuchWorker(String),
    #[error("worker {0} was revoked")]
    Revoked(String),
    #[error("worker {0} is not connected")]
    NotConnected(String),
    #[error("worker {0} runs a version that cannot renew its certificate")]
    CannotRenew(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What the panel learns as it happens.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubEvent {
    Workers,
    ExecOutput { exec_id: String, chunk: String },
    ExecDone { exec_id: String },
    Event,
}

/// A connected worker, as the panel shows it.
#[derive(Clone, Debug, Serialize)]
pub struct LiveWorker {
    pub id: String,
    pub name: String,
    pub address: String,
    pub connected_secs: u64,
    pub last_heartbeat_secs: u64,
    pub draining: bool,
    pub capabilities: Capabilities,
    pub load: Load,
    /// A recent call found its disk full, before the next heartbeat confirms room again.
    #[serde(skip)]
    pub disk_low: bool,
    /// For how long its heartbeats have said that its disk is short of room.
    #[serde(skip)]
    pub short_secs: u64,
}

impl LiveWorker {
    /// Whether the worker is short of disk: its last heartbeat says so, or a recent write found
    /// the disk full and no heartbeat has confirmed room since.
    #[must_use]
    pub fn short_of_disk(&self) -> bool {
        self.disk_low || self.load.short_of_disk()
    }
}

struct Conn {
    conn_id: u64,
    /// `None` once the hub dropped the connection; its writer then closes the socket.
    tx: Option<mpsc::Sender<ControllerMsg>>,
    /// Cancelled when the hub drops or replaces the connection: its writer stops at once and a
    /// send that has not reached the queue yet never goes out.
    cancel: CancellationToken,
    name: String,
    address: String,
    connected: Instant,
    last_seen: Instant,
    /// The hub dropped the connection because nothing more came: nobody closed it.
    silent: bool,
    draining: bool,
    capabilities: Capabilities,
    load: Load,
    /// Since when its disk has been short of room, without a heartbeat in between that said otherwise.
    short_since: Option<Instant>,
}

/// A call on its way: sent, and no result stored yet.
struct Flight {
    row: Arc<ExecRow>,
    /// The run it is known to be of.
    run: Option<i64>,
}

/// The hub. One per controller, shared by the worker port, the panel and the reaper.
pub struct Hub {
    store: Store,
    ca: Arc<Ca>,
    heartbeat: Duration,
    conns: Mutex<HashMap<String, Conn>>,
    live_output: Mutex<LiveOutput>,
    next_conn: AtomicU64,
    events: broadcast::Sender<HubEvent>,
    /// Ends every worker session. The controller cancels it only once its runs have stopped:
    /// until then their agents and gate checks still need the workers.
    shutdown: CancellationToken,
    /// Ends the worker-operations pass: see [`stop_operations`](Self::stop_operations).
    ops_stop: CancellationToken,
    sessions: TaskTracker,
    /// Failed enrollments by address: a few, then one every few seconds.
    enroll_gate: LoginGate,
    /// Refused enrollments by address, to record one event per address and quiet period.
    refusals: Mutex<HashMap<IpAddr, Refusals>>,
    /// Certificate renewals: one an hour per worker, plus those the owner asks for.
    renewals: renew::Renewals,
    /// The proxy the web tools use, resolved from the environment at start-up; never stored.
    web_proxy: OnceLock<WebProxy>,
    /// Where the pictures of results are kept. Without it they are dropped with a note.
    pictures: OnceLock<Pictures>,
    /// The services calls may use without their keys. Unset when the configuration names none.
    services: OnceLock<Arc<Services>>,
    /// Workers quarantined after repeated faults, by id: the time their quarantine ends.
    quarantine: Mutex<HashMap<String, i64>>,
    /// Workers whose disk a recent call found full, by id: when that report was made.
    disk_full: Mutex<HashMap<String, i64>>,
    /// Wakes the worker-operations pass when an operation is requested.
    ops_wake: tokio::sync::Notify,
    /// The supervisor of each run at work, by run: what reaches the agents on a worker, whichever
    /// project they are of.
    supervisors: Mutex<BTreeMap<i64, crate::run::supervisor::Supervisor>>,
    /// Held by the run that places its agents: see [`placing`](Self::placing).
    placing: tokio::sync::Mutex<()>,
    /// Held by the run that adds agents to its pool: see [`scaling`](Self::scaling).
    scaling: tokio::sync::Mutex<()>,
    updates: update::Updates,
    /// The workers that are away, by id.
    gone: Mutex<BTreeMap<String, gone::Gone>>,
}

impl Hub {
    /// A hub whose worker sessions end when `shutdown` is cancelled.
    #[must_use]
    pub fn new(store: Store, ca: Arc<Ca>, heartbeat: Duration, shutdown: CancellationToken) -> Arc<Self> {
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let hub = Arc::new(Self {
            store,
            ca,
            heartbeat,
            conns: Mutex::new(HashMap::new()),
            live_output: Mutex::new(LiveOutput::default()),
            next_conn: AtomicU64::new(1),
            events,
            ops_stop: shutdown.child_token(),
            shutdown,
            sessions: TaskTracker::new(),
            enroll_gate: LoginGate::default(),
            refusals: Mutex::new(HashMap::new()),
            renewals: renew::Renewals::default(),
            web_proxy: OnceLock::new(),
            pictures: OnceLock::new(),
            services: OnceLock::new(),
            quarantine: Mutex::new(HashMap::new()),
            disk_full: Mutex::new(HashMap::new()),
            ops_wake: tokio::sync::Notify::new(),
            supervisors: Mutex::new(BTreeMap::new()),
            placing: tokio::sync::Mutex::new(()),
            scaling: tokio::sync::Mutex::new(()),
            updates: update::Updates::default(),
            gone: Mutex::new(BTreeMap::new()),
        });
        // The worker-operations pass: resumes pending operations after a restart and runs newly
        // requested ones. Only a Weak reference is kept so dropping the hub ends it.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&hub);
            let stop = hub.ops_stop.clone();
            handle.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(2));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        _ = tick.tick() => {}
                        () = async {
                            let Some(hub) = weak.upgrade() else { return };
                            hub.ops_wake.notified().await;
                        } => {}
                    }
                    let Some(hub) = weak.upgrade() else { break };
                    hub.process_worker_operations().await;
                }
            });
        }
        hub
    }

    /// Sets the web tools' proxy, once at start-up. The hub resolves it for each `web_fetch` or
    /// `browse` exec as it goes on the wire; it is never written to the store.
    pub fn set_web_proxy(&self, proxy: WebProxy) {
        let _ = self.web_proxy.set(proxy);
    }

    /// Says where the pictures of the workers' results are kept. Called once, at start.
    pub fn set_pictures(&self, pictures: Pictures) {
        let _ = self.pictures.set(pictures);
    }

    /// The kept pictures, for the panel.
    #[must_use]
    pub fn pictures(&self) -> Option<&Pictures> {
        self.pictures.get()
    }

    /// Sets the services of the configuration, once at start-up. What a call gets to use of them
    /// is made as it goes on the wire; it is never written to the store.
    pub fn set_services(&self, services: Arc<Services>) {
        let _ = self.services.set(services);
    }

    /// The services of the configuration, if it names some.
    #[must_use]
    pub fn services(&self) -> Option<&Arc<Services>> {
        self.services.get()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }

    fn emit(&self, event: HubEvent) {
        // No subscribers is fine.
        let _ = self.events.send(event);
    }

    fn conns(&self) -> MutexGuard<'_, HashMap<String, Conn>> {
        self.conns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn live(&self) -> MutexGuard<'_, LiveOutput> {
        self.live_output.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn event(&self, event: NewEvent) {
        self.event_of(None, event).await;
    }

    /// Records an event about the whole controller, for its other parts.
    pub(crate) async fn note(&self, event: NewEvent) {
        self.event(event).await;
    }

    /// Records an event of `run`, or one about the whole controller.
    async fn event_of(&self, run: Option<i64>, event: NewEvent) {
        if let Err(e) = self.store.for_run(run).add_event(event).await {
            tracing::warn!(error = %e, "could not record an event");
        }
        self.emit(HubEvent::Event);
    }

    /// Starts no more worker operations: the controller is stopping, and a drain or a repair
    /// begun now would move agents that are winding down. They run at the next start.
    pub fn stop_operations(&self) {
        self.ops_stop.cancel();
    }

    /// Waits for every worker session to end, after shutdown.
    pub async fn wait_sessions(&self) {
        self.sessions.close();
        self.sessions.wait().await;
    }

    /// The connected workers, by id.
    #[must_use]
    pub fn live_workers(&self) -> Vec<LiveWorker> {
        let now = Instant::now();
        let now_ms = andaime_store::now_ms();
        let quarantine: HashMap<String, i64> = self.quarantine_map().clone();
        let mut workers: Vec<LiveWorker> = self
            .conns()
            .iter()
            .filter(|(_, c)| c.tx.is_some())
            .map(|(id, c)| LiveWorker {
                id: id.clone(),
                name: c.name.clone(),
                address: c.address.clone(),
                connected_secs: now.duration_since(c.connected).as_secs(),
                last_heartbeat_secs: now.duration_since(c.last_seen).as_secs(),
                // A quarantined worker is excluded from every role's worker selection exactly
                // like a draining one, while its connection stays up for diagnostics and repair.
                draining: c.draining || quarantine.get(id).is_some_and(|until| *until > now_ms),
                capabilities: c.capabilities.clone(),
                load: c.load,
                disk_low: self.worker_disk_low(id),
                short_secs: c.short_since.map_or(0, |since| now.duration_since(since).as_secs()),
            })
            .collect();
        workers.sort_by(|a, b| a.id.cmp(&b.id));
        workers
    }

    /// The egress proxies' requests over the connected workers, since each started.
    #[must_use]
    pub fn egress_totals(&self) -> EgressTotals {
        self.conns().values().filter(|c| c.tx.is_some()).fold(EgressTotals::default(), |sum, c| EgressTotals {
            allowed: sum.allowed.saturating_add(c.load.egress.allowed),
            blocked: sum.blocked.saturating_add(c.load.egress.blocked),
        })
    }

    /// The tail of a running exec's output.
    #[must_use]
    pub fn live_output(&self, exec_id: &str) -> Option<String> {
        self.live().tails.get(exec_id).cloned()
    }

    /// Drops the connections of workers silent for longer than `offline_after`: a half-open
    /// TCP connection never ends by itself.
    pub fn reap(&self, offline_after: Duration) {
        let mut conns = self.conns();
        for (id, c) in conns.iter_mut().filter(|(_, c)| c.tx.is_some() && c.last_seen.elapsed() > offline_after) {
            tracing::warn!(worker = %id, "no heartbeat; dropping the connection");
            c.tx = None;
            c.cancel.cancel();
            c.silent = true;
        }
    }

    /// Whether `worker` only went silent a moment ago. One with too much to do says nothing for a
    /// minute or two, then comes back with everything it ran still running; one whose connection
    /// was closed has ended, or was told to go.
    pub(crate) fn away(&self, worker: &str) -> bool {
        self.conns()
            .get(worker)
            .is_some_and(|c| c.tx.is_none() && c.silent && !c.draining && c.last_seen.elapsed() < COMES_BACK)
            && !self.cached_quarantined(worker)
    }

    /// Asks a connected worker that runs sandboxes to remove `name`'s sandbox (an older or
    /// unready worker cannot read the message). Returns whether it was sent.
    pub async fn remove_sandbox(&self, worker_id: &str, name: &str) -> bool {
        let tx = self.conns().get(worker_id).filter(|c| c.capabilities.sandbox.ready).and_then(|c| c.tx.clone());
        let Some(tx) = tx else { return false };
        match tx.send_timeout(ControllerMsg::RemoveSandbox { name: name.to_owned() }, SEND_TIMEOUT).await {
            Ok(()) => true,
            Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                tracing::warn!(worker = %worker_id, "the worker does not take messages; dropping its connection");
                self.drop_connection(worker_id);
                false
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => false,
        }
    }

    fn drop_connection(&self, worker_id: &str) {
        if let Some(c) = self.conns().get_mut(worker_id) {
            c.tx = None;
            c.cancel.cancel();
        }
    }

    // ---- workers --------------------------------------------------------------------------------

    /// Asks a worker to finish what it runs and take nothing new (`on`), or to take work again.
    /// The drain is stored, so it holds across reconnects and restarts; a worker that is not
    /// connected gets it when it connects. Returns whether it is connected now.
    ///
    /// # Errors
    /// There is no such worker, or the store failed.
    pub async fn drain(&self, worker_id: &str, on: bool) -> Result<bool, HubError> {
        if !self.store.set_worker_drain(worker_id, on).await? {
            return Err(HubError::NoSuchWorker(worker_id.to_owned()));
        }
        // An explicit owner undrain is the recorded override for a quarantine: it clears both the
        // quarantine and the old faults, so the worker starts with a fresh window.
        if !on {
            self.clear_worker_quarantine(worker_id, "The owner undrained the worker.").await;
        }
        let connected = {
            let mut conns = self.conns();
            // Also for one that is away: nothing waits for it any more then.
            conns.get_mut(worker_id).and_then(|c| {
                c.draining = on;
                c.tx.clone()
            })
        };
        if let Some(tx) = &connected {
            let msg = if on { ControllerMsg::Drain } else { ControllerMsg::Undrain };
            if tx.send_timeout(msg, SEND_TIMEOUT).await.is_err() {
                self.drop_connection(worker_id);
            }
        }
        // An offline worker is not online: its drain flag is stored for its reconnect, and its
        // stored state says draining while it drains, offline once it stops. The wake-up goes
        // out either way, so subscribers (the Fleet page, the panel) see the change at once.
        let state = match (on, connected.is_some()) {
            (true, _) => WorkerState::Draining,
            (false, true) => WorkerState::Online,
            (false, false) => WorkerState::Offline,
        };
        self.store.set_worker_state(worker_id, state).await?;
        if !on && connected.is_some() {
            // What waited while it drained goes out now.
            self.resend_open(worker_id, &[], false).await;
        }
        if !on {
            // Agents held on any worker for want of a healthy alternative, or for its full disk,
            // may go on or move here now.
            self.resume_evacuated(worker_id).await;
        }
        self.emit(HubEvent::Workers);
        Ok(connected.is_some())
    }

    /// Revokes a worker: its certificate is refused from now on and its connection is dropped.
    /// Returns whether the worker exists.
    ///
    /// # Errors
    /// The store failed.
    pub async fn revoke(&self, worker_id: &str) -> Result<bool, HubError> {
        // Stop delivery through any connection first: a send racing the revocation sees the
        // cancelled token and stops, and a revoked worker cannot keep a stalled socket open.
        self.drop_connection(worker_id);
        let Some(failed) = self.store.revoke_worker_and_fail_execs(worker_id, REVOKED_EXEC_REASON).await? else {
            return Ok(false);
        };
        // A connection that entered between the drop above and the commit is dropped too: a
        // revoked worker must not stay connected through that window.
        self.drop_connection(worker_id);
        for exec_id in failed {
            self.ended(&exec_id, |_| None);
        }
        tracing::warn!(worker = %worker_id, "worker revoked");
        self.event(NewEvent {
            level: Level::Warn,
            kind: "worker",
            subject: worker_id.to_owned(),
            title: format!("Worker {worker_id} was revoked"),
            detail: "Its certificate is refused from now on.".into(),
            link: "fleet",
        })
        .await;
        self.emit(HubEvent::Workers);
        Ok(true)
    }
}

/// Whether a call only gives back the room of finished tasks ([`crate::run::tidy`]).
pub(crate) fn clears_tasks(tool: &str, input: &serde_json::Value) -> bool {
    let action = input.get("action").and_then(serde_json::Value::as_str);
    tool == "repo" && matches!(action, Some("task_checkouts" | "tidy_checkouts" | "clean_checkout"))
}

/// Whether a call only gives back disk room: finished tasks or old gate checkouts.
pub(crate) fn clears_space(tool: &str, input: &serde_json::Value) -> bool {
    let action = input.get("action").and_then(serde_json::Value::as_str);
    clears_tasks(tool, input)
        || (tool == "repo" && matches!(action, Some("clean_gate" | "gate_checkouts" | "sweep_gates")))
}

/// The name a worker gave, trimmed and cut, or its host name.
fn clean_name(name: &str, caps: &Capabilities) -> String {
    let name = name.trim();
    let name = if name.is_empty() { caps.hostname.trim() } else { name };
    name.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect()
}

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ops_tests;
