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
mod faults;
mod gone;
mod ops;
mod renew;
mod session;
mod update;

use enroll::Refusals;
pub use faults::{
    Fault, classify_fault, classify_text, informative_line, is_hard_fault, is_worker_attributable, typed_fault,
};
pub(crate) use gone::gone_loop;
pub use ops::WorkerOpError;
pub(crate) use ops::doctor_loop;
pub use renew::Rekeyed;
pub use update::{Rollout, RolloutState, RolloutWorker, WorkerUpdate};

use crate::config::WebProxy;
use crate::gate::LoginGate;
use crate::pictures::{self, Pictures};
use crate::sandbox::{Unfit, fit, image_on};
use crate::services::Services;
use andaime_core::ToolOutput;
use andaime_pki::Ca;
use andaime_proto::{Capabilities, ControllerMsg, EGRESS_METADATA, EgressTotals, EgressUse, Load, Sandbox};
use andaime_store::{
    Abandoned, ExecRow, ExecState, Level, NewBlocked, NewEvent, NewExec, Store, StoreError, WorkerState,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Messages waiting to go out to one worker.
const SESSION_QUEUE: usize = 256;
/// How long a message may wait for room in a session's queue before the worker counts as stuck.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Live output kept for the panel: the tail of each exec, for this many execs.
const LIVE_OUTPUT_BYTES: usize = 64 * 1024;
const LIVE_OUTPUT_EXECS: usize = 64;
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
}

struct Conn {
    conn_id: u64,
    /// `None` once the hub dropped the connection; its writer then closes the socket.
    tx: Option<mpsc::Sender<ControllerMsg>>,
    name: String,
    address: String,
    connected: Instant,
    last_seen: Instant,
    /// The hub dropped the connection because nothing more came: nobody closed it.
    silent: bool,
    draining: bool,
    capabilities: Capabilities,
    load: Load,
}

/// A call on its way: sent, and no result stored yet.
struct Flight {
    row: Arc<ExecRow>,
    /// The run it is known to be of.
    run: Option<i64>,
}

/// What is known of the execs on their way, and the tails of their output, for the panel. Bounded
/// in both directions.
#[derive(Default)]
struct LiveOutput {
    tails: HashMap<String, String>,
    order: VecDeque<String>,
    /// The sent execs. Only the worker one went to may stream its output or answer it.
    flights: HashMap<String, Flight>,
    /// Who waits for each exec to end. They get the row it ended with, or are told to look.
    waiting: HashMap<String, Vec<oneshot::Sender<Option<ExecRow>>>>,
    /// By when the worker said it ends a call that first waits for its tools.
    ends_by: HashMap<String, Instant>,
}

/// The longest a worker may put off a call to install the tools it needs, and what is added for its
/// answer to arrive.
const MAX_EXEC_DELAY: Duration = Duration::from_secs(3600);
const DELAY_GRACE: Duration = Duration::from_secs(60);
/// How long after its last word a worker that went silent is expected back. Seen live: 80 to 145 s.
const COMES_BACK: Duration = Duration::from_secs(240);
/// Sent execs that are remembered, at most.
const MAX_FLIGHTS: usize = 65_536;
/// Who waits for an exec looks in the store this often as well, whatever happened to its word.
const LOOKS_AGAIN: Duration = Duration::from_secs(120);

impl LiveOutput {
    fn sent(&mut self, row: Arc<ExecRow>, run: Option<i64>) {
        if self.flights.len() >= MAX_FLIGHTS && !self.flights.contains_key(&row.id) {
            // Rare: forget everything; output of older execs is then dropped, never misfiled, and
            // what else is asked about them is read from the store.
            self.flights.clear();
            self.ends_by.clear();
        }
        let known = self.flights.get(&row.id).and_then(|f| f.run);
        self.flights.insert(row.id.clone(), Flight { row, run: run.or(known) });
    }

    fn owned_by(&self, exec_id: &str, worker_id: &str) -> bool {
        self.flights.get(exec_id).is_some_and(|f| f.row.worker_id == worker_id)
    }

    /// Hears when `exec_id` ends. Also whether it is on its way: if so its end is still to come, and
    /// otherwise it may have been before.
    fn wait_for(&mut self, exec_id: &str) -> (oneshot::Receiver<Option<ExecRow>>, bool) {
        let (tell, told) = oneshot::channel();
        let waiting = self.waiting.entry(exec_id.to_owned()).or_default();
        waiting.retain(|w| !w.is_closed());
        waiting.push(tell);
        (told, self.flights.contains_key(exec_id))
    }

    /// Drops what nobody listens to any more of those who waited for `exec_id`.
    fn gave_up(&mut self, exec_id: &str) {
        if let Some(waiting) = self.waiting.get_mut(exec_id) {
            waiting.retain(|w| !w.is_closed());
            if waiting.is_empty() {
                self.waiting.remove(exec_id);
            }
        }
    }

    fn push(&mut self, exec_id: &str, chunk: &str) {
        if !self.tails.contains_key(exec_id) {
            if self.order.len() >= LIVE_OUTPUT_EXECS
                && let Some(oldest) = self.order.pop_front()
            {
                self.tails.remove(&oldest);
            }
            self.order.push_back(exec_id.to_owned());
        }
        let tail = self.tails.entry(exec_id.to_owned()).or_default();
        tail.push_str(chunk);
        if tail.len() > LIVE_OUTPUT_BYTES {
            let mut cut = tail.len() - LIVE_OUTPUT_BYTES;
            while !tail.is_char_boundary(cut) {
                cut += 1;
            }
            tail.drain(..cut);
        }
    }

    /// `exec_id` ended: forgets it. Returns what was known of it and who waits for it.
    fn remove(&mut self, exec_id: &str) -> (Option<Flight>, Vec<oneshot::Sender<Option<ExecRow>>>) {
        self.ends_by.remove(exec_id);
        if self.tails.remove(exec_id).is_some() {
            self.order.retain(|id| id != exec_id);
        }
        (self.flights.remove(exec_id), self.waiting.remove(exec_id).unwrap_or_default())
    }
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
    async fn dispatch(&self, row: &ExecRow) -> Dispatch {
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

    /// An exec ended, and the store has how: hands `row`, if it is at hand, to those who wait for it
    /// (they look for themselves otherwise), and tells the panel.
    fn ended(&self, exec_id: &str, row: impl FnOnce(Option<Flight>) -> Option<ExecRow>) {
        let (flight, mut waiting) = self.live().remove(exec_id);
        if let Some(last) = waiting.pop() {
            let row = row(flight);
            for tell in waiting {
                let _ = tell.send(row.clone());
            }
            let _ = last.send(row);
        }
        self.emit(HubEvent::ExecDone { exec_id: exec_id.to_owned() });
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
        }
    }

    /// `worker_id` says that an exec it was sent must first wait for the tools its repository
    /// declares, and ends within `up_to_secs`: whoever waits for it waits that long.
    async fn exec_waits(&self, worker_id: &str, exec_id: &str, up_to_secs: u32) {
        let row = match self.store.exec(exec_id).await {
            Ok(Some(row)) if row.worker_id == worker_id && row.state == ExecState::Sent => row,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(exec = %exec_id, error = %e, "could not read an exec");
                return;
            }
        };
        let own = Duration::from_secs(u64::from(row.timeout_secs));
        let delay = Duration::from_secs(u64::from(up_to_secs)).saturating_sub(own).min(MAX_EXEC_DELAY);
        tracing::info!(exec = %exec_id, worker = %worker_id, up_to_secs = delay.as_secs(), "an exec waits for its tools");
        self.live().ends_by.insert(exec_id.to_owned(), Instant::now() + delay + own + DELAY_GRACE);
        let ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        if let Err(e) = self.store.delay_exec(exec_id, worker_id, ms).await {
            tracing::warn!(exec = %exec_id, error = %e, "could not record that an exec waits");
        }
    }

    /// Waits up to `timeout` for an exec's result, or longer if its worker says that it must first
    /// install what the exec needs. `None` means it is still open.
    ///
    /// # Errors
    /// The store failed.
    pub async fn wait_exec(&self, exec_id: &str, timeout: Duration) -> Result<Option<ExecRow>, HubError> {
        let mut deadline = Instant::now() + timeout;
        let mut looked = false;
        loop {
            // Listened for before looking, so a result that lands in between is not missed.
            let _listening = GaveUp { hub: self, exec_id };
            let (told, on_its_way) = self.live().wait_for(exec_id);
            if (looked || !on_its_way)
                && let Some(row) = self.store.exec(exec_id).await?.filter(|r| !r.is_open())
            {
                return Ok(Some(row));
            }
            looked = true;
            tokio::pin!(told);
            loop {
                let next = deadline.min(Instant::now() + LOOKS_AGAIN);
                match tokio::time::timeout_at(next, &mut told).await {
                    Ok(Ok(Some(row))) => return Ok(Some(row)),
                    // It ended, or nothing is known of it any more: look in the store.
                    Ok(Ok(None) | Err(_)) => break,
                    Err(_) if next < deadline => break,
                    Err(_) => match self.live().ends_by.get(exec_id) {
                        Some(later) if *later > deadline => deadline = *later,
                        _ => return Ok(None),
                    },
                }
            }
        }
    }

    /// The open execs of `worker` requested by the gate whose id starts with `prefix` (to abandon
    /// when an attempt is superseded or its worker goes away).
    ///
    /// # Errors
    /// The store failed.
    pub async fn open_gate_execs(&self, worker: &str, prefix: &str) -> Result<Vec<ExecRow>, HubError> {
        let open = self.store.open_execs(worker).await?;
        Ok(open.into_iter().filter(|r| r.requested_by == "gate" && r.id.starts_with(prefix)).collect())
    }

    /// Gives up on an exec that is still open: it fails with `reason`, so it is never sent
    /// again (not even after a reconnect), and the worker running it is asked to stop it. A
    /// result that comes later is ignored. Does nothing to an exec that already ended.
    ///
    /// # Errors
    /// The store failed.
    pub async fn abandon_exec(&self, exec_id: &str, reason: &str) -> Result<(), HubError> {
        let Some(row) = self.store.exec(exec_id).await?.filter(ExecRow::is_open) else { return Ok(()) };
        if !self.store.finish_exec(exec_id, &ToolOutput::error(format!("Error: {reason}")), 0).await? {
            return Ok(());
        }
        tracing::warn!(exec = %exec_id, worker = %row.worker_id, %reason, "gave up on an exec");
        let tx = self.conns().get(&row.worker_id).and_then(|c| c.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.try_send(ControllerMsg::Cancel { exec_id: exec_id.to_owned() });
        }
        self.ended(exec_id, |_| None);
        Ok(())
    }

    async fn exec_done(&self, worker_id: &str, exec_id: String, output: ToolOutput, duration_ms: u64) {
        let known = self.live().flights.get(&exec_id).map(|f| (Arc::clone(&f.row), f.run));
        let (row, run) = match known {
            Some(known) => known,
            // From before a restart, or a repeat.
            None => match self.store.exec(&exec_id).await {
                Ok(Some(row)) => (Arc::new(row), None),
                Ok(None) => {
                    tracing::warn!(exec = %exec_id, "a result for an unknown exec");
                    return;
                }
                Err(e) => {
                    tracing::warn!(exec = %exec_id, error = %e, "could not read an exec");
                    return;
                }
            },
        };
        if row.worker_id != worker_id {
            tracing::warn!(exec = %exec_id, worker = %worker_id, "a result from a worker the exec was not sent to");
            return;
        }
        // Before the result is stored: the store gets the pictures' names, never their bytes.
        let output = pictures::keep(self.pictures.get(), output).await;
        match self.store.finish_exec(&exec_id, &output, duration_ms).await {
            Ok(true) => {}
            Ok(false) => {
                // A repeat: stored already. Whoever still waits for it finds it there.
                self.ended(&exec_id, |_| None);
                return;
            }
            Err(e) => {
                tracing::warn!(exec = %exec_id, error = %e, "could not store an exec result");
                return;
            }
        }
        tracing::info!(exec = %exec_id, tool = %row.tool, is_error = output.is_error, duration_ms, "exec finished");
        if let Some(sandbox) = &row.sandbox {
            self.record_egress(&exec_id, sandbox, &output).await;
        }
        if output.is_error {
            let fault = classify_fault(&output, &row.tool);
            let line = informative_line(&output.content);
            let detail = match fault {
                Some(f) if f.code != "repo_failed" => format!("{line} [{}]", f.code),
                _ => line,
            };
            if let Some(f) = fault
                && (f.worker_fault || f.code != "repo_failed")
            {
                self.record_worker_fault(worker_id, f.code, f.worker_fault, &row.requested_by, &detail).await;
            }
            // An agent's call names the agent: the desk's rules resolve it once the agent goes on.
            let event = match row.requested_by.as_str() {
                "" | "owner" | "gate" | "test" | "controller" => NewEvent {
                    level: Level::Note,
                    kind: "exec",
                    subject: worker_id.to_owned(),
                    title: format!("{} on {worker_id} failed", row.tool),
                    detail,
                    link: "fleet",
                },
                agent => NewEvent {
                    level: Level::Note,
                    kind: "exec",
                    subject: agent.to_owned(),
                    title: format!("{} of {agent} failed on {worker_id}", row.tool),
                    detail,
                    link: "agents",
                },
            };
            let run = match run {
                Some(run) => Some(run),
                None => self.store.run_of_exec(&exec_id).await.unwrap_or_else(|e| {
                    tracing::warn!(exec = %exec_id, error = %e, "could not read whose a call is");
                    None
                }),
            };
            self.event_of(run, event).await;
        }
        self.ended(&exec_id, move |flight| {
            drop(flight);
            Some(ExecRow {
                state: if output.is_error { ExecState::Failed } else { ExecState::Done },
                done_at: Some(andaime_store::now_ms()),
                duration_ms: Some(duration_ms),
                output: Some(output),
                ..Arc::unwrap_or_clone(row)
            })
        });
    }

    /// Records the requests a sandboxed call's network profile refused, if any. The agent is
    /// the one whose sandbox the exec was sent with, not what the worker says.
    async fn record_egress(&self, exec_id: &str, sandbox: &Sandbox, output: &ToolOutput) {
        let Some(used) = output.metadata.get(EGRESS_METADATA) else { return };
        let used: EgressUse = match serde_json::from_value(used.clone()) {
            Ok(used) => used,
            Err(e) => {
                tracing::warn!(exec = %exec_id, error = %e, "unreadable egress counts in a result");
                return;
            }
        };
        if used.blocked == 0 {
            return;
        }
        tracing::info!(exec = %exec_id, agent = %sandbox.name, profile = %used.profile, blocked = used.blocked, "the network profile refused requests");
        let new = NewBlocked {
            exec_id: exec_id.to_owned(),
            agent_id: sandbox.name.clone(),
            profile: used.profile,
            allowed: used.allowed,
            blocked: used.blocked,
            hosts: used.blocked_hosts,
        };
        if let Err(e) = self.store.record_blocked(new).await {
            tracing::warn!(exec = %exec_id, error = %e, "could not record blocked requests");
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
        // An explicit owner undrain is the recorded override for a quarantine; a verified
        // repair/undrain clears it first, so this only fires for the panel/API toggle.
        if !on && self.worker_quarantined(worker_id).await {
            self.quarantine_map().remove(worker_id);
            if let Err(e) = self.store.set_worker_quarantine(worker_id, None).await {
                tracing::warn!(worker = %worker_id, error = %e, "could not clear a worker quarantine");
            }
            self.event(NewEvent {
                level: Level::Info,
                kind: "worker",
                subject: worker_id.to_owned(),
                title: format!("Worker {worker_id} quarantine cleared"),
                detail: "The owner undrained the worker.".into(),
                link: "fleet",
            })
            .await;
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
        self.emit(HubEvent::Workers);
        Ok(connected.is_some())
    }

    /// Gives up an exec its caller stopped waiting for (see [`Store::abandon_exec`]): it fails,
    /// never goes out if it has not yet, and is cancelled on its worker if it went. Returns how
    /// it was given up; `None` if there is no such exec.
    ///
    /// # Errors
    /// The store failed.
    pub async fn cancel_exec(&self, exec_id: &str) -> Result<Option<Abandoned>, HubError> {
        let Some(how) = self.store.abandon_exec(exec_id).await? else { return Ok(None) };
        let worker = match &how {
            Abandoned::Done(_) => return Ok(Some(how)),
            Abandoned::NotSent => None,
            Abandoned::Sent { worker_id } => Some(worker_id.as_str()),
        };
        tracing::warn!(exec = %exec_id, sent = worker.is_some(), "an exec got no result in time; gave it up");
        let tx = worker.and_then(|w| self.conns().get(w).and_then(|c| c.tx.clone()));
        if let Some(tx) = tx {
            let _ = tx.try_send(ControllerMsg::Cancel { exec_id: exec_id.to_owned() });
        }
        self.ended(exec_id, |_| None);
        Ok(Some(how))
    }

    /// Fails open execs that will not get a result (see [`Store::expire_execs`]): sent to a
    /// connected worker more than twice their timeout plus `grace` ago (and cancels them there),
    /// or never sent to a worker that has been away longer than `offline`.
    ///
    /// # Errors
    /// The store failed.
    pub async fn expire_execs(&self, grace: Duration, offline: Duration) -> Result<usize, HubError> {
        let connected: Vec<String> =
            self.conns().iter().filter(|(_, c)| c.tx.is_some()).map(|(id, _)| id.clone()).collect();
        let ms = |d: Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        let expired = self.store.expire_execs(&connected, ms(grace), ms(offline)).await?;
        for (exec_id, worker_id) in &expired {
            tracing::warn!(exec = %exec_id, worker = %worker_id, "an exec got no result in time; failed it");
            // So it does not run later, when nobody waits for it.
            let tx = self.conns().get(worker_id).and_then(|c| c.tx.clone());
            if let Some(tx) = tx {
                let _ = tx.try_send(ControllerMsg::Cancel { exec_id: exec_id.clone() });
            }
            self.ended(exec_id, |_| None);
        }
        Ok(expired.len())
    }

    /// Revokes a worker: its certificate is refused from now on and its connection is dropped.
    /// Returns whether the worker exists.
    ///
    /// # Errors
    /// The store failed.
    pub async fn revoke(&self, worker_id: &str) -> Result<bool, HubError> {
        if !self.store.revoke_worker(worker_id).await? {
            return Ok(false);
        }
        self.drop_connection(worker_id);
        for exec_id in
            self.store.fail_open_execs(worker_id, "Error: the worker was revoked before it answered this call; if it had started, it may have run in part.").await?
        {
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

/// Those who stopped waiting for an exec are forgotten with it.
struct GaveUp<'a> {
    hub: &'a Hub,
    exec_id: &'a str,
}

impl Drop for GaveUp<'_> {
    fn drop(&mut self) {
        self.hub.live().gave_up(self.exec_id);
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
enum Dispatch {
    Sent,
    /// Not sent now: it goes out when its worker takes work.
    Waits,
    /// Failed unrun: its worker cannot run its sandbox.
    Failed,
}

/// Whether a call only gives back the room of finished tasks ([`crate::run::tidy`]).
pub(crate) fn clears_tasks(tool: &str, input: &serde_json::Value) -> bool {
    let action = input.get("action").and_then(serde_json::Value::as_str);
    tool == "repo" && matches!(action, Some("task_checkouts" | "tidy_checkouts"))
}

/// The name a worker gave, trimmed and cut, or its host name.
fn clean_name(name: &str, caps: &Capabilities) -> String {
    let name = name.trim();
    let name = if name.is_empty() { caps.hostname.trim() } else { name };
    name.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect()
}

/// A hub with one enrolled worker, and fake connections, for the controller's tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::atomic::Ordering;

    /// A hub over a fresh store in `dir`, with one enrolled worker (not connected): its id.
    pub(crate) async fn hub_with_worker(dir: &std::path::Path) -> (Arc<Hub>, String) {
        let store = Store::open(&dir.join("t.db")).await.unwrap();
        let worker_id = enroll(&store).await;
        let ca = Arc::new(Ca::generate().unwrap());
        (Hub::new(store, ca, Duration::from_secs(10), CancellationToken::new()), worker_id)
    }

    /// Enrolls a worker in `store`: its id.
    pub(crate) async fn enroll(store: &Store) -> String {
        enroll_as(store, "a").await
    }

    /// Enrolls a worker called `name` in `store`: its id.
    pub(crate) async fn enroll_as(store: &Store, name: &str) -> String {
        let token = format!("t-{name}");
        let new = andaime_store::NewToken {
            id: &token,
            secret: "s3cret",
            label: "",
            max_uses: 1,
            ttl: Duration::from_secs(60),
        };
        store.create_token(new).await.unwrap();
        let req = andaime_store::Enrollment {
            token_id: token.clone(),
            secret: "s3cret".into(),
            name: name.into(),
            capabilities: serde_json::json!({}),
        };
        let outcome = store.enroll_worker(req, |id| Ok(("cert".into(), format!("fp-{id}")))).await.unwrap();
        let andaime_store::EnrollOutcome::Enrolled { worker_id, .. } = outcome else { panic!("enrolled") };
        worker_id
    }

    impl Hub {
        /// Connects `worker_id` with `capabilities`, as a session would; what the hub sends it
        /// comes out of the receiver.
        pub(crate) fn attach(&self, worker_id: &str, capabilities: Capabilities) -> mpsc::Receiver<ControllerMsg> {
            let (tx, rx) = mpsc::channel(SESSION_QUEUE);
            let now = Instant::now();
            let conn = Conn {
                conn_id: self.next_conn.fetch_add(1, Ordering::Relaxed),
                tx: Some(tx),
                name: worker_id.to_owned(),
                address: "127.0.0.1:9".into(),
                connected: now,
                last_seen: now,
                silent: false,
                draining: false,
                capabilities,
                load: Load::default(),
            };
            self.conns().insert(worker_id.to_owned(), conn);
            self.emit(HubEvent::Workers);
            rx
        }

        pub(crate) fn store(&self) -> &Store {
            &self.store
        }

        /// Drops every connection as one that nothing came from for `secs`.
        pub(crate) fn hears_nothing(&self, secs: u64) {
            for c in self.conns().values_mut() {
                c.last_seen =
                    Instant::now().checked_sub(Duration::from_secs(secs)).expect("the machine is up for longer");
            }
            self.reap(Duration::from_secs(secs.saturating_sub(1)));
            self.emit(HubEvent::Workers);
        }

        /// The answer of `worker_id` to a call, as its session would hand it on.
        pub(crate) async fn answered(&self, worker_id: &str, exec_id: &str, output: ToolOutput) {
            self.exec_done(worker_id, exec_id.to_owned(), output, 1).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::hub_with_worker;
    use super::*;
    use crate::sandbox::DEFAULT_IMAGE;
    use crate::serve::Peer;
    use andaime_proto::{EgressProfile, Network, PROTOCOL_VERSION, SandboxCaps};
    use serde_json::{Value, json};

    #[test]
    fn live_output_keeps_the_tail_of_a_bounded_number_of_execs() {
        let mut live = LiveOutput::default();
        live.push("x", &"é".repeat(LIVE_OUTPUT_BYTES));
        live.push("x", "end");
        let tail = &live.tails["x"];
        assert!(tail.len() <= LIVE_OUTPUT_BYTES && tail.ends_with("end"));
        for i in 0..LIVE_OUTPUT_EXECS + 5 {
            live.push(&format!("e{i}"), "x");
        }
        assert_eq!(live.tails.len(), LIVE_OUTPUT_EXECS);
        assert!(!live.tails.contains_key("x"), "the oldest exec goes first");
        live.remove("e10");
        assert_eq!(live.order.len(), LIVE_OUTPUT_EXECS - 1);
    }

    fn peer(fingerprint: Option<&str>) -> Peer {
        Peer { addr: "127.0.0.1:9".parse().unwrap(), cert_fingerprint: fingerprint.map(str::to_owned), cert_key: None }
    }

    #[tokio::test]
    async fn only_an_enrolled_unrevoked_certificate_is_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let fp = format!("fp-{id}");
        assert_eq!(hub.admit(PROTOCOL_VERSION, &peer(Some(&fp))).await, Ok(id.clone()));
        assert!(hub.admit(PROTOCOL_VERSION, &peer(None)).await.unwrap_err().contains("certificate is required"));
        assert!(hub.admit(PROTOCOL_VERSION, &peer(Some("fp-x"))).await.unwrap_err().contains("does not belong"));
        assert!(hub.admit(PROTOCOL_VERSION + 1, &peer(Some(&fp))).await.unwrap_err().contains("not supported"));
        assert!(hub.revoke(&id).await.unwrap());
        assert!(!hub.revoke("w-99").await.unwrap());
        assert!(hub.admit(PROTOCOL_VERSION, &peer(Some(&fp))).await.unwrap_err().contains("revoked"));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn an_exec_for_an_unknown_worker_is_refused_and_a_queued_one_waits() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let new = |worker_id: &str| NewExec {
            id: None,
            worker_id: worker_id.to_owned(),
            tool: "list".into(),
            input: serde_json::json!({}),
            cwd: None,
            timeout_secs: 5,
            requested_by: "test".into(),
        };
        assert!(matches!(hub.exec(new("w-99")).await, Err(HubError::NoSuchWorker(_))));
        // The worker is offline: the exec is stored, queued, and waits for it.
        let row = hub.exec(new(&id)).await.unwrap();
        assert!(row.is_open());
        let waited = hub.wait_exec(&row.id, Duration::from_millis(1)).await.unwrap();
        assert!(waited.is_none(), "no result yet");
        hub.store.close().await;
    }

    #[tokio::test]
    async fn an_abandoned_exec_fails_and_is_never_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let new = NewExec {
            id: Some("gate.T-001.1.0.check0".into()),
            worker_id: id.clone(),
            tool: "shell".into(),
            input: serde_json::json!({"command": "cargo test"}),
            cwd: None,
            timeout_secs: 5,
            requested_by: "gate".into(),
        };
        let row = hub.exec(new.clone()).await.unwrap();
        assert!(row.is_open());
        hub.abandon_exec(&row.id, "the gate gave up on it").await.unwrap();
        let done = hub.wait_exec(&row.id, Duration::from_millis(1)).await.unwrap().expect("it ended");
        let output = done.output.unwrap();
        assert!(output.is_error && output.content.contains("the gate gave up on it"), "{}", output.content);
        // Asked again, it is answered as it ended, not queued for the worker.
        assert!(!hub.exec(new).await.unwrap().is_open());
        assert!(hub.store.open_execs(&id).await.unwrap().is_empty());
        // An exec that ended stays as it ended.
        hub.abandon_exec(&row.id, "again").await.unwrap();
        assert!(hub.store.exec(&row.id).await.unwrap().unwrap().output.unwrap().content.contains("gave up"));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_call_that_waits_for_its_tools_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let _session = hub.attach(&id, caps(true, true));
        let row = hub.exec(call(&id, "builder-01.r1.c1", "shell")).await.unwrap();
        let short = Duration::from_millis(50);
        assert!(hub.wait_exec(&row.id, short).await.unwrap().is_none());
        // Only the worker that has it may say so.
        hub.exec_waits("w-99", &row.id, 660).await;
        assert!(hub.wait_exec(&row.id, short).await.unwrap().is_none());
        hub.exec_waits(&id, &row.id, 660).await;
        let late = hub.wait_exec(&row.id, short);
        tokio::pin!(late);
        assert!(tokio::time::timeout(Duration::from_millis(500), &mut late).await.is_err(), "still waits");
        assert_eq!(hub.expire_execs(Duration::from_secs(120), Duration::ZERO).await.unwrap(), 0);
        hub.exec_done(&id, row.id.clone(), ToolOutput::ok("done"), 5).await;
        assert!(late.await.unwrap().is_some());
        assert!(hub.live().ends_by.is_empty());
        hub.store.close().await;
    }

    /// All who wait get the result as it is stored, from memory: here the store is told nothing of a
    /// wait, and one that began after the end finds it there.
    #[tokio::test]
    async fn a_result_is_handed_to_everyone_who_waits() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let mut session = hub.attach(&id, caps(true, true));
        let row = hub.exec(call(&id, "builder-01.1.1.0", "shell")).await.unwrap();
        assert_eq!(row.state, ExecState::Sent);
        assert_eq!(hub.store.exec(&row.id).await.unwrap().unwrap(), row, "stored as sent, in one write");
        assert!(session.try_recv().is_ok() && session.try_recv().is_err(), "it goes once");

        let long = Duration::from_secs(30);
        let (one, two) = (hub.wait_exec(&row.id, long), hub.wait_exec(&row.id, long));
        let finish = async {
            while hub.live().waiting.get(&row.id).map_or(0, Vec::len) < 2 {
                tokio::task::yield_now().await;
            }
            hub.exec_done(&id, row.id.clone(), ToolOutput::ok("hi"), 7).await;
        };
        let (one, two, ()) = tokio::join!(one, two, finish);
        let (one, two) = (one.unwrap().unwrap(), two.unwrap().unwrap());
        assert_eq!(one, two);
        let stored = hub.store.exec(&row.id).await.unwrap().unwrap();
        assert_eq!((one.state, one.duration_ms, &one.output), (ExecState::Done, Some(7), &stored.output));
        assert_eq!(hub.wait_exec(&row.id, long).await.unwrap().unwrap(), stored, "it was over before");
        assert!(hub.live().flights.is_empty() && hub.live().waiting.is_empty());
        hub.store.close().await;
    }

    /// Whoever stops waiting is forgotten, and one that waits for a call that is given up hears it.
    #[tokio::test]
    async fn who_waits_for_a_call_that_is_given_up_hears_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let _session = hub.attach(&id, caps(true, true));
        let row = hub.exec(call(&id, "builder-01.1.1.0", "shell")).await.unwrap();
        assert!(hub.wait_exec(&row.id, Duration::from_millis(1)).await.unwrap().is_none());
        assert!(hub.live().waiting.is_empty(), "nobody waits any more");
        let give_up = async {
            while hub.live().waiting.is_empty() {
                tokio::task::yield_now().await;
            }
            hub.abandon_exec(&row.id, "the task was taken away").await.unwrap();
        };
        let (waited, ()) = tokio::join!(hub.wait_exec(&row.id, Duration::from_secs(30)), give_up);
        assert!(waited.unwrap().unwrap().output.unwrap().content.contains("taken away"));
        // Its result comes after all: it changes nothing, and nothing stays behind.
        hub.exec_done(&id, row.id.clone(), ToolOutput::ok("late"), 5).await;
        assert!(hub.store.exec(&row.id).await.unwrap().unwrap().output.unwrap().is_error);
        assert!(hub.live().flights.is_empty() && hub.live().waiting.is_empty());
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_sandboxed_call_runs_in_the_workers_own_build_of_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let own = "andaime-sandbox:0.1.0-0123456789ab";
        let mut capabilities = caps(true, true);
        capabilities.sandbox.image = own.into();
        let mut session = hub.attach(&id, capabilities);
        let run = Sandbox { image: "andaime-sandbox:0.1.0".into(), ..sandbox(Network::Default) };
        hub.exec_in(call(&id, "builder-01.r1.c1", "shell"), Some(run)).await.unwrap();
        let sent = session.try_recv().unwrap();
        assert!(matches!(sent, ControllerMsg::Exec { sandbox: Some(s), .. } if s.image == own));
        hub.store.close().await;
    }

    fn sandbox(network: Network) -> Sandbox {
        let egress = (network == Network::Proxy)
            .then(|| EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] });
        Sandbox {
            name: "builder-01".into(),
            dir: "agents/builder-01".into(),
            image: DEFAULT_IMAGE.into(),
            cpus: 2.0,
            memory_mb: 4096,
            pids: 512,
            network,
            egress,
        }
    }

    fn caps(ready: bool, egress: bool) -> Capabilities {
        let sandbox = SandboxCaps { ready, image: DEFAULT_IMAGE.into(), egress, ..SandboxCaps::default() };
        Capabilities { sandbox, ..Capabilities::default() }
    }

    fn call(worker_id: &str, id: &str, tool: &str) -> NewExec {
        NewExec {
            id: Some(id.into()),
            worker_id: worker_id.to_owned(),
            tool: tool.into(),
            input: json!({"command": "pytest"}),
            cwd: (tool != "repo").then(|| "agents/builder-01/T-001".into()),
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        }
    }

    /// The exec the worker got next: its sandbox and working directory.
    fn sent(rx: &mut mpsc::Receiver<ControllerMsg>) -> (Option<Sandbox>, Option<String>) {
        match rx.try_recv() {
            Ok(ControllerMsg::Exec { sandbox, cwd, .. }) => (sandbox, cwd),
            other => panic!("expected an exec, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_agents_exec_goes_out_with_its_sandbox_every_time_and_the_owners_without() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let mut rx = hub.attach(&id, caps(true, true));
        let proxied = sandbox(Network::Proxy);
        let row = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), Some(proxied.clone())).await.unwrap();
        assert!(row.is_open());
        assert_eq!(sent(&mut rx), (Some(proxied.clone()), Some("agents/builder-01/T-001".into())));
        // The agent's repo call carries the sandbox too, and no working directory.
        hub.exec_in(call(&id, "builder-01.1.2.0", "repo"), Some(proxied.clone())).await.unwrap();
        assert_eq!(sent(&mut rx), (Some(proxied.clone()), None));
        // After a reconnect, what is open goes out again with its sandbox.
        hub.resend_open(&id, &[], false).await;
        assert_eq!(sent(&mut rx).0, Some(proxied.clone()));
        assert_eq!(sent(&mut rx).0, Some(proxied));
        // The owner's calls run as the worker.
        hub.exec(call(&id, "x_owner", "shell")).await.unwrap();
        assert_eq!(sent(&mut rx).0, None);
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_worker_that_cannot_run_the_sandbox_gets_nothing_and_the_call_fails_unrun() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        // Sandboxes not ready: nothing goes out, and the agent hears why.
        let mut rx = hub.attach(&id, caps(false, false));
        let row = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
        assert!(!row.is_open(), "it ended at once");
        let out = row.output.unwrap();
        assert!(out.is_error && out.content.contains("cannot run this agent's sandbox"), "{}", out.content);
        assert!(out.content.contains("not run"), "{}", out.content);
        assert!(rx.try_recv().is_err(), "never sent, so never run as the worker");
        // Ready without the egress proxy: a `proxy` sandbox waits for none, a `none` one goes.
        let mut rx = hub.attach(&id, caps(true, false));
        let row = hub.exec_in(call(&id, "builder-01.1.2.0", "shell"), Some(sandbox(Network::Proxy))).await.unwrap();
        assert!(row.output.unwrap().content.contains("egress proxy"));
        assert!(rx.try_recv().is_err());
        hub.exec_in(call(&id, "builder-01.1.3.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
        assert_eq!(sent(&mut rx).0, Some(sandbox(Network::Disabled)));
        // Queued while the worker was away, then it comes back unable: failed, not sent.
        hub.drop_connection(&id);
        let row = hub.exec_in(call(&id, "builder-01.1.4.0", "shell"), Some(sandbox(Network::Default))).await.unwrap();
        assert!(row.is_open(), "it waits for its worker");
        let mut rx = hub.attach(&id, caps(false, false));
        hub.resend_open(&id, &[], false).await;
        assert!(rx.try_recv().is_err());
        let row = hub.store.exec("builder-01.1.4.0").await.unwrap().unwrap();
        assert!(row.output.unwrap().content.contains("cannot run this agent's sandbox"));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_heartbeat_does_not_wake_the_scheduler_but_a_drain_does() {
        use crate::run::host::{HubLink, WorkerLink};
        use futures::{FutureExt, StreamExt};
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let _session = hub.attach(&id, Capabilities::default());
        let mut changes = HubLink::new(Arc::clone(&hub)).changes();
        // What a heartbeat sends.
        hub.emit(HubEvent::Workers);
        assert!(changes.next().now_or_never().is_none(), "the same workers can do the same");
        hub.drain(&id, true).await.unwrap();
        assert!(changes.next().now_or_never().is_some(), "it takes no new work now");
        hub.store.close().await;
    }

    #[tokio::test]
    async fn draining_and_undraining_an_offline_worker_updates_its_state_and_wakes_listeners() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let mut events = hub.subscribe();
        assert!(!hub.drain(&id, true).await.unwrap(), "not connected");
        let w = hub.store.worker(&id).await.unwrap().unwrap();
        assert!(w.draining);
        assert_eq!(w.state, WorkerState::Draining, "its stored state is no longer stale");
        assert!(matches!(events.try_recv(), Ok(HubEvent::Workers)), "subscribers are woken");
        assert!(!hub.drain(&id, false).await.unwrap(), "still not connected");
        let w = hub.store.worker(&id).await.unwrap().unwrap();
        assert!(!w.draining);
        assert_eq!(w.state, WorkerState::Offline, "an offline worker is not shown online");
        assert!(matches!(events.try_recv(), Ok(HubEvent::Workers)));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn blocked_requests_of_a_sandboxed_call_are_recorded_for_its_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let run = hub.store.current_run("linkshort").await.unwrap().id;
        let agent = andaime_store::NewAgent {
            id: "builder-01".into(),
            run_id: run,
            cluster: "build".into(),
            role: "builder".into(),
        };
        hub.store.upsert_agent(agent).await.unwrap();
        let _rx = hub.attach(&id, caps(true, true));
        let egress = |blocked: u64| {
            json!({"exit_code": 0, "egress": {
                "profile": "builders", "allowed": 4, "blocked": blocked, "blocked_hosts": ["evil.example:443"]
            }})
        };
        let done = |blocked: u64| ToolOutput::ok("ok").with_metadata(egress(blocked));
        for n in 1..=2 {
            hub.exec_in(call(&id, &format!("builder-01.1.{n}.0"), "shell"), Some(sandbox(Network::Proxy)))
                .await
                .unwrap();
        }
        hub.exec_done(&id, "builder-01.1.1.0".into(), done(2), 5).await;
        hub.exec_done(&id, "builder-01.1.2.0".into(), done(0), 5).await;
        // A repeat of a result changes nothing.
        hub.exec_done(&id, "builder-01.1.1.0".into(), done(7), 5).await;
        // The owner's call runs as the worker: whatever it says, no agent's profile refused it.
        hub.exec(call(&id, "x_owner", "shell")).await.unwrap();
        hub.exec_done(&id, "x_owner".into(), done(9), 5).await;

        let rows = hub.store.blocked_requests(run, 10).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(
            (row.exec_id.as_str(), row.agent_id.as_str(), row.profile.as_str()),
            ("builder-01.1.1.0", "builder-01", "builders")
        );
        assert_eq!((row.allowed, row.blocked, row.hosts.as_slice()), (4, 2, &["evil.example:443".to_owned()][..]));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn the_store_and_the_caller_get_a_results_pictures_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let _rx = hub.attach(&id, caps(false, false));
        hub.exec(call(&id, "x.1", "browse")).await.unwrap();
        hub.exec(call(&id, "x.2", "browse")).await.unwrap();
        let png = "iVBORw0KGgoAAAANSUhEUg==";
        let out = || {
            let picture = andaime_core::Picture::new("example.org", "image/png", png);
            ToolOutput::ok("The page.").with_images(vec![picture])
        };
        hub.exec_done(&id, "x.1".into(), out(), 5).await;
        let row = hub.wait_exec("x.1", Duration::from_secs(5)).await.unwrap().unwrap();
        let output = row.output.unwrap();
        assert!(output.images.is_empty() && output.content.contains("keeps no pictures"), "{output:?}");

        hub.set_pictures(Pictures::new(dir.path()));
        hub.exec_done(&id, "x.2".into(), out(), 5).await;
        let row = hub.wait_exec("x.2", Duration::from_secs(5)).await.unwrap().unwrap();
        let output = row.output.unwrap();
        assert_eq!(output.content, "The page.");
        let picture = &output.images[0];
        assert!(!picture.has_data() && picture.bytes == 16, "{picture:?}");
        let kept = hub.pictures().unwrap().read(picture.file.as_ref().unwrap()).await.unwrap();
        assert_eq!(kept.mime, "image/png");
        assert!(!serde_json::to_string(&output).unwrap().contains(png));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn sandboxes_are_removed_only_on_workers_that_run_them() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        assert!(!hub.remove_sandbox(&id, "builder-01").await, "not connected");
        let mut rx = hub.attach(&id, caps(false, false));
        assert!(!hub.remove_sandbox(&id, "builder-01").await, "an older worker cannot read the message");
        assert!(rx.try_recv().is_err());
        let mut rx = hub.attach(&id, caps(true, false));
        assert!(hub.remove_sandbox(&id, "builder-01").await);
        assert_eq!(rx.try_recv().unwrap(), ControllerMsg::RemoveSandbox { name: "builder-01".into() });
        hub.store.close().await;
    }

    #[tokio::test]
    async fn egress_totals_add_up_the_connected_workers_heartbeats() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let _a = hub.attach(&id, caps(true, true));
        let _b = hub.attach("w-other", caps(true, true));
        for (w, allowed, blocked) in [(id.as_str(), 5, 1), ("w-other", 2, 3)] {
            if let Some(c) = hub.conns().get_mut(w) {
                c.load.egress = EgressTotals { allowed, blocked };
            }
        }
        assert_eq!(hub.egress_totals(), EgressTotals { allowed: 7, blocked: 4 });
        hub.drop_connection("w-other");
        assert_eq!(hub.egress_totals(), EgressTotals { allowed: 5, blocked: 1 });
        hub.store.close().await;
    }

    #[test]
    fn names_are_cleaned_and_fall_back_to_the_host_name() {
        let caps = Capabilities { hostname: "host-1".into(), ..Capabilities::default() };
        assert_eq!(clean_name("  ", &caps), "host-1");
        assert_eq!(clean_name("a\u{7}b", &caps), "ab");
        assert_eq!(clean_name(&"n".repeat(200), &caps).len(), MAX_NAME_CHARS);
    }

    #[tokio::test]
    async fn repeated_hard_faults_quarantine_and_drain_a_worker_and_queue_a_repair() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        assert!(!hub.worker_quarantined(&id).await);
        // One hard fault is recorded but does not quarantine yet.
        hub.record_worker_fault(&id, "git_unreadable", true, "master-reads", "broken reflog").await;
        assert!(!hub.worker_quarantined(&id).await);
        // The second hard fault inside the window quarantines and drains it, and queues a repair.
        hub.record_worker_fault(&id, "checkout_corrupt", true, "builder-01", "no usable git directory").await;
        assert!(hub.worker_quarantined(&id).await);
        let stored = hub.store.worker(&id).await.unwrap().unwrap();
        assert!(stored.draining, "the durable drain flag is set");
        let record = hub.worker_quarantine(&id).await.unwrap().unwrap();
        assert!(record["until_ms"].as_i64().unwrap() > andaime_store::now_ms(), "{record}");
        assert!(record["reason"].as_str().unwrap().contains("git_unreadable"), "{record}");
        let ledger = hub.worker_faults(&id).await.unwrap();
        assert_eq!(ledger.len(), 2);
        let ops = hub.worker_operations(&id).await.unwrap();
        assert!(
            ops.iter().any(|op| op["kind"] == "repair" && op["state"] == "pending"),
            "a repair operation is queued automatically: {ops:?}"
        );
        // A quarantined worker is excluded from work like a draining one, but maintenance gets through.
        let mut rx = hub.attach(&id, caps(true, true));
        assert!(hub.live_workers().iter().all(|w| w.id != id || w.draining));
        let row = hub.exec_in(call(&id, "builder-01.1.9.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
        assert!(row.is_open());
        // The repair that the quarantine queued runs on its own and sends its drain when it likes.
        let work = |msg: &ControllerMsg| !matches!(msg, ControllerMsg::Drain | ControllerMsg::Undrain);
        let normal = std::iter::from_fn(|| rx.try_recv().ok()).find(work);
        assert!(normal.is_none(), "normal work is not sent to a quarantined worker, got {normal:?}");
        let doctor = NewExec {
            id: Some("controller.repo.test.doctor".into()),
            worker_id: id.clone(),
            tool: "repo".into(),
            input: json!({"action": "doctor"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "controller".into(),
        };
        hub.exec_in(doctor, None).await.unwrap();
        match std::iter::from_fn(|| rx.try_recv().ok()).find(work) {
            Some(ControllerMsg::Exec { tool, .. }) => assert_eq!(tool, "repo"),
            other => panic!("expected the maintenance doctor exec, got {other:?}"),
        }

        // The quarantine is durable: a fresh hub over the same store sees it before any reconnect.
        let fresh = Hub::new(
            hub.store.clone(),
            Arc::new(Ca::generate().unwrap()),
            Duration::from_secs(10),
            CancellationToken::new(),
        );
        assert!(fresh.worker_quarantined(&id).await, "quarantine survives a controller restart");
        fresh.clear_worker_quarantine(&id, "test repair").await;
        assert!(!fresh.worker_quarantined(&id).await);
        hub.clear_worker_quarantine(&id, "test repair").await;
        assert!(!hub.worker_quarantined(&id).await);
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_fault_the_caller_does_not_blame_on_the_worker_never_quarantines_it() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        for n in 0..4 {
            let source = format!("caller-{n}");
            // A hard code, from a caller that knows it was its own mistake.
            hub.record_worker_fault(&id, "io_error", false, &source, "not the worker's").await;
            // A lost link or network, whatever the caller says.
            hub.record_worker_fault(&id, "worker_lost", true, &source, "the link closed").await;
            hub.record_worker_fault(&id, "network_error", true, &source, "connection reset").await;
        }
        assert!(!hub.worker_quarantined(&id).await);
        assert_eq!(hub.worker_faults(&id).await.unwrap().len(), 12, "all are kept for diagnosis");
        // One failure, reported by the hub and by the caller that asked for the call.
        hub.record_worker_fault(&id, "io_error", true, "builder-01", "cannot write a").await;
        hub.record_worker_fault(&id, "io_error", true, "builder-01", "Error: cannot write a").await;
        assert!(!hub.worker_quarantined(&id).await, "one failure is one fault");
        hub.record_worker_fault(&id, "io_error", true, "builder-02", "cannot write b").await;
        assert!(hub.worker_quarantined(&id).await);
        hub.store.close().await;
    }

    /// The operations of `worker` once `ok` holds for them.
    async fn ops_when(hub: &Hub, worker: &str, ok: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let mut events = hub.subscribe();
        let wait = async {
            loop {
                let ops = hub.worker_operations(worker).await.unwrap();
                if ok(&ops) {
                    return ops;
                }
                let _ = events.recv().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait).await.expect("the operations did not get there")
    }

    fn in_state<'a>(ops: &'a [Value], state: &str) -> Vec<&'a Value> {
        ops.iter().filter(|op| op["state"] == state).collect()
    }

    /// Connects `worker`, which answers every call with an error.
    fn attach_failing(hub: &Arc<Hub>, worker: &str) {
        let mut rx = hub.attach(worker, caps(true, true));
        let (hub, worker) = (Arc::clone(hub), worker.to_owned());
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let ControllerMsg::Exec { exec_id, .. } = msg {
                    hub.exec_done(&worker, exec_id, ToolOutput::error("Error: the disk is busy"), 1).await;
                }
            }
        });
    }

    #[tokio::test]
    async fn a_failed_automatic_repair_is_tried_again_after_a_pause_a_few_times() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        attach_failing(&hub, &id);
        assert!(hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap());
        for tries in 1..3 {
            let ops = ops_when(&hub, &id, |ops| {
                in_state(ops, "failed").len() == tries && in_state(ops, "pending").len() == 1
            })
            .await;
            let mut next = in_state(&ops, "pending")[0].clone();
            assert!(next["not_before"].as_i64().unwrap() > andaime_store::now_ms() + 60_000, "it pauses: {next}");
            hub.process_worker_operations().await;
            assert_eq!(in_state(&hub.worker_operations(&id).await.unwrap(), "failed").len(), tries, "not yet due");
            assert!(!hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap(), "one is queued already");
            next["not_before"] = json!(0);
            hub.store.put_worker_operation(&id, &next).await.unwrap();
        }
        // The last try leaves it to the owner.
        ops_when(&hub, &id, |ops| in_state(ops, "failed").len() == 3).await;
        hub.process_worker_operations().await;
        let ops = hub.worker_operations(&id).await.unwrap();
        assert_eq!((ops.len(), in_state(&ops, "failed").len()), (3, 3), "{ops:?}");
        hub.store.close().await;
    }

    #[tokio::test]
    async fn the_owner_does_not_wait_for_an_automatic_repairs_next_try() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        attach_failing(&hub, &id);
        hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap();
        let waiting = ops_when(&hub, &id, |ops| in_state(ops, "pending").len() == 1 && ops.len() == 2).await;
        let waiting = in_state(&waiting, "pending")[0]["id"].clone();
        let asked = hub.request_worker_operation(&id, "doctor", json!({})).await.unwrap();
        assert_eq!(asked["kind"], "doctor", "the owner's operation, not the waiting repair");
        let ops = hub.worker_operations(&id).await.unwrap();
        let old = ops.iter().find(|op| op["id"] == waiting).unwrap();
        assert_eq!(old["detail"], "replaced by a requested doctor", "{old}");

        // A repair the owner asked for fails once and is over.
        ops_when(&hub, &id, |ops| in_state(ops, "pending").is_empty() && in_state(ops, "running").is_empty()).await;
        let asked = hub.request_worker_operation(&id, "repair", json!({})).await.unwrap();
        let ops =
            ops_when(&hub, &id, |ops| ops.iter().any(|op| op["id"] == asked["id"] && op["state"] == "failed")).await;
        assert!(in_state(&ops, "pending").is_empty(), "{ops:?}");

        // A worker the owner undrained in the pause is not drained again for the next try.
        hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap();
        let ops = ops_when(&hub, &id, |ops| in_state(ops, "pending").iter().any(|op| op["attempt"] == 2)).await;
        let mut next = in_state(&ops, "pending")[0].clone();
        hub.drain(&id, false).await.unwrap();
        next["not_before"] = json!(0);
        hub.store.put_worker_operation(&id, &next).await.unwrap();
        ops_when(&hub, &id, |ops| ops.iter().any(|op| op["id"] == next["id"] && op["state"] == "done")).await;
        assert!(!hub.store.worker(&id).await.unwrap().unwrap().draining);
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_stopping_hub_starts_no_operation() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        hub.stop_operations();
        let _rx = hub.attach(&id, caps(true, true));
        hub.request_worker_operation(&id, "drain", json!({})).await.unwrap();
        hub.process_worker_operations().await;
        let ops = hub.worker_operations(&id).await.unwrap();
        assert_eq!(in_state(&ops, "pending").len(), 1, "it waits for the next start: {ops:?}");
        assert!(!hub.store.worker(&id).await.unwrap().unwrap().draining);
        hub.store.close().await;
    }

    #[tokio::test]
    async fn doctor_is_stored_reported_and_verified_undrain_refuses_an_unhealthy_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let mut rx = hub.attach(&id, caps(true, true));
        let run_doctor = {
            let hub = Arc::clone(&hub);
            let id = id.clone();
            tokio::spawn(async move { hub.worker_doctor(&id).await })
        };
        let exec_id = match rx.recv().await {
            Some(ControllerMsg::Exec { exec_id, tool, .. }) => {
                assert_eq!(tool, "repo");
                let row = hub.store.exec(&exec_id).await.unwrap().unwrap();
                assert_eq!(row.requested_by, "controller");
                exec_id
            }
            other => panic!("expected a doctor exec, got {other:?}"),
        };
        let unhealthy = json!({
            "workspace": true, "ok": false, "problem_count": 1,
            "problems": ["agents/a/T-1: the git directory has a broken reflog"], "toolchain": {"git": {"present": true}},
        });
        hub.exec_done(&id, exec_id, ToolOutput::ok(unhealthy.to_string()), 3).await;
        let report = run_doctor.await.unwrap().unwrap();
        assert_eq!(report["ok"], false);
        let stored = hub.store.worker_doctor(&id).await.unwrap().unwrap();
        assert_eq!(stored["report"]["problems"][0], "agents/a/T-1: the git directory has a broken reflog");
        let events = hub.store.recent_events(20).await.unwrap();
        assert!(events.iter().any(|e| e.title.contains("workspace problems")), "{events:?}");

        // Drain it, then verified undrain asks the doctor first and refuses while problems remain.
        hub.drain(&id, true).await.unwrap();
        let undrain = {
            let hub = Arc::clone(&hub);
            let id = id.clone();
            tokio::spawn(async move { hub.verified_undrain(&id).await })
        };
        let exec_id = next_exec(&mut rx).await;
        hub.exec_done(&id, exec_id, ToolOutput::ok(unhealthy.to_string()), 3).await;
        let refused = undrain.await.unwrap();
        assert!(refused.is_err(), "undrain must refuse an unhealthy worker: {refused:?}");
        let row = hub.store.worker(&id).await.unwrap().unwrap();
        assert!(row.draining, "still draining after a refused undrain: {row:?}");

        // A healthy doctor clears the way and the worker takes work again.
        let undrain = {
            let hub = Arc::clone(&hub);
            let id = id.clone();
            tokio::spawn(async move { hub.verified_undrain(&id).await })
        };
        let exec_id = next_exec(&mut rx).await;
        let healthy = json!({"workspace": true, "ok": true, "problem_count": 0, "problems": [], "toolchain": {}});
        hub.exec_done(&id, exec_id, ToolOutput::ok(healthy.to_string()), 3).await;
        let done = undrain.await.unwrap().unwrap();
        assert_eq!(done["ok"], true);
        let w = hub.store.worker(&id).await.unwrap().unwrap();
        assert!(!w.draining);
        assert!(hub.live_workers().iter().any(|w| w.id == id && !w.draining));
        hub.store.close().await;
    }

    async fn next_exec(rx: &mut mpsc::Receiver<ControllerMsg>) -> String {
        loop {
            match rx.recv().await {
                Some(ControllerMsg::Exec { exec_id, .. }) => return exec_id,
                Some(_) => {}
                None => panic!("the session closed before a doctor exec arrived"),
            }
        }
    }
}
