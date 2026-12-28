//! Worker mode (`andaime --mode worker`): enrolls once with a token, then keeps one mutual-TLS
//! control channel to the controller and runs the tool calls it is sent.
//!
//! The worker always dials out and the controller never connects to it, so workers can sit
//! behind NAT, in compose networks or on laptops. A lost connection is retried with backoff.
//! Running calls keep going meanwhile; their results wait in the outbound queue and go out once
//! the channel is back.
//!
//! An agent's calls, and the merge gate's checks, may run in their own Docker sandbox
//! ([`sandbox`]). The containers are removed when the worker drains, one at a time on
//! `RemoveSandbox`, and all of them (with whatever still runs in them) when the worker starts and
//! when it stops. The worker builds the image they run by itself, and brings every sandbox the
//! tools its repository declares. When what its sandboxes can do changes, it tells the controller
//! ([`WorkerMsg::Capabilities`]).
//!
//! Commands of a project that has services with a hidden key reach them through the worker's relay
//! ([`services`]).
//!
//! The worker renews its certificate before it ends, over its session ([`renew`]), and takes new
//! versions of itself the same way ([`update`]).

pub mod caps;
mod docker;
mod docker_api;
#[cfg(test)]
#[cfg(target_os = "linux")]
mod docker_tests;
pub mod egress;
pub mod executor;
mod image;
mod json_merge;
mod packages;
mod renew;
pub mod repo;
pub mod sandbox;
pub mod services;
mod tools;
mod update;

pub use update::UpdateSetup;

use crate::executor::{Call, Executor, ExecutorError, Start};
use crate::renew::{Identities, Renewer};
use crate::sandbox::{GATE_IDLE, SandboxSettings, Sandboxes};
use crate::services::Relay;
use crate::update::Updates;
use andaime_pki::{PkiError, WorkerIdentity};
use andaime_proto::{
    CONTROL_PATH, Capabilities, CodecError, ControllerMsg, EnrollToken, PROTOCOL_VERSION, SandboxCaps, TokenError,
    WorkerMsg,
};
use andaime_tools::OutputSink;
use futures::{SinkExt, StreamExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// This build's version, sent to the controller.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The controller's worker port when the address names none.
pub const DEFAULT_PORT: u16 = 7301;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A session that lasted this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// Messages waiting for the controller, across reconnects.
const OUTBOUND_QUEUE: usize = 256;
/// Live output chunks of one call waiting to be forwarded.
const OUTPUT_QUEUE: usize = 64;
/// Calls running or waiting for a slot; more are refused.
const MAX_ACCEPTED: u32 = 1024;
/// How long running calls get to stop when the worker shuts down.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How often the worker looks whether its sandboxes work, and which gate checkouts are unused.
const SANDBOXES_EVERY: Duration = Duration::from_secs(60);
/// How often it looks again, and how long it waits before each, until it believes that sandboxes
/// that worked no longer do: Docker can be slow to answer on a busy machine, and the controller
/// moves the agents off a worker without sandboxes.
const DOUBTS: u32 = 3;
const DOUBT_EVERY: Duration = Duration::from_secs(10);

/// Why the worker stopped or could not start.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("{0}")]
    Config(String),
    #[error("this worker has not enrolled yet: pass --token (or ANDAIME_TOKEN)")]
    NotEnrolled,
    #[error("the enrollment token is not valid: {0}")]
    Token(#[from] TokenError),
    #[error(transparent)]
    Pki(#[from] PkiError),
    #[error(transparent)]
    Executor(#[from] ExecutorError),
    #[error("cannot connect to {addr}: {source}")]
    Connect { addr: String, source: std::io::Error },
    #[error("timed out: {0}")]
    Timeout(&'static str),
    #[error("control channel: {0}")]
    WebSocket(#[from] Box<tokio_tungstenite::tungstenite::Error>),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("the controller refused: {0}")]
    Refused(String),
    #[error("unexpected answer from the controller: {0}")]
    Unexpected(&'static str),
    #[error("the controller's CA does not match the token's fingerprint")]
    CaMismatch,
}

/// How the worker runs.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// The controller's worker port, `host[:port]`; a `wss://` prefix is accepted.
    pub controller: String,
    /// Needed only until the worker has enrolled.
    pub token: Option<String>,
    /// The identity and the exec journal. Owner-only; tools may not touch it.
    pub data_dir: PathBuf,
    /// Where tool calls run; a relative `cwd` is inside it.
    pub workspace: PathBuf,
    pub name: String,
    pub labels: Vec<String>,
    /// Calls run at the same time; more wait.
    pub slots: u32,
    /// Where the relay for services with a hidden key listens, on this machine only; 0 takes any
    /// free port. See [`services`].
    pub services_port: u16,
}

impl WorkerConfig {
    /// Checks the settings, with errors that name the setting.
    ///
    /// # Errors
    /// A setting is out of range.
    pub fn validate(&self) -> Result<(), WorkerError> {
        Address::parse(&self.controller)?;
        if !(1..=256).contains(&self.slots) {
            return Err(WorkerError::Config(format!("--slots must be between 1 and 256, not {}", self.slots)));
        }
        let name_ok = |s: &str| {
            !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        if !name_ok(&self.name) {
            return Err(WorkerError::Config("--name must be 1 to 64 letters, digits, '-', '_' or '.'".to_owned()));
        }
        if let Some(bad) = self.labels.iter().find(|l| !name_ok(l)) {
            return Err(WorkerError::Config(format!(
                "the label `{bad}` must be 1 to 64 letters, digits, '-', '_' or '.'"
            )));
        }
        if !self.data_dir.has_root() || !self.workspace.has_root() {
            return Err(WorkerError::Config("--data-dir and --workspace must be absolute paths".to_owned()));
        }
        Ok(())
    }
}

/// A controller address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Address {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Address {
    pub(crate) fn parse(controller: &str) -> Result<Self, WorkerError> {
        let s = controller.trim().trim_start_matches("wss://").trim_start_matches("https://").trim_end_matches('/');
        let bad = || WorkerError::Config(format!("--controller must be host or host:port, not `{controller}`"));
        let (host, port) = if let Some(rest) = s.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or_else(bad)?;
            match after.strip_prefix(':') {
                Some(p) => (host, p.parse().map_err(|_| bad())?),
                None if after.is_empty() => (host, DEFAULT_PORT),
                None => return Err(bad()),
            }
        } else {
            match s.split_once(':') {
                Some((h, p)) if !p.contains(':') => (h, p.parse().map_err(|_| bad())?),
                Some(_) => return Err(bad()),
                None => (s, DEFAULT_PORT),
            }
        };
        if host.is_empty() || host.contains(['/', '@', ' ']) {
            return Err(bad());
        }
        Ok(Self { host: host.to_owned(), port })
    }

    fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

type Tls = tokio_rustls::client::TlsStream<TcpStream>;
type Ws = tokio_tungstenite::WebSocketStream<Tls>;

/// A TLS connection to the controller's worker port.
async fn connect(controller: &str, tls: Arc<rustls::ClientConfig>) -> Result<Tls, WorkerError> {
    let addr = Address::parse(controller)?;
    let authority = addr.authority();
    let connect_err = |source| WorkerError::Connect { addr: authority.clone(), source };
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((addr.host.as_str(), addr.port)))
        .await
        .map_err(|_| WorkerError::Timeout("connecting to the controller"))?
        .map_err(connect_err)?;
    if let Err(e) = tcp.set_nodelay(true) {
        tracing::debug!(error = %e, "could not set TCP_NODELAY");
    }
    let server_name = andaime_pki::controller_server_name().map_err(PkiError::Tls)?;
    tokio::time::timeout(CONNECT_TIMEOUT, TlsConnector::from(tls).connect(server_name, tcp))
        .await
        .map_err(|_| WorkerError::Timeout("the TLS handshake"))?
        .map_err(connect_err)
}

async fn dial(controller: &str, tls: Arc<rustls::ClientConfig>) -> Result<Ws, WorkerError> {
    let authority = Address::parse(controller)?.authority();
    let tls = connect(controller, tls).await?;
    let max = andaime_proto::MAX_MESSAGE_BYTES;
    let config = WebSocketConfig::default().max_message_size(Some(max)).max_frame_size(Some(max));
    let url = format!("wss://{authority}{CONTROL_PATH}");
    let (ws, _) = tokio_tungstenite::client_async_with_config(url, tls, Some(config)).await.map_err(Box::new)?;
    Ok(ws)
}

async fn send(ws: &mut Ws, msg: &WorkerMsg) -> Result<(), WorkerError> {
    ws.send(Message::text(msg.to_json()?)).await.map_err(|e| Box::new(e).into())
}

/// The next controller message, or `None` when the channel closed.
async fn recv(ws: &mut Ws) -> Result<Option<ControllerMsg>, WorkerError> {
    while let Some(m) = ws.next().await {
        match m.map_err(Box::new)? {
            Message::Text(t) => return Ok(Some(ControllerMsg::from_json(t.as_str())?)),
            Message::Close(_) => return Ok(None),
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
    Ok(None)
}

async fn recv_answer(ws: &mut Ws, what: &'static str) -> Result<ControllerMsg, WorkerError> {
    tokio::time::timeout(ANSWER_TIMEOUT, recv(ws))
        .await
        .map_err(|_| WorkerError::Timeout(what))??
        .ok_or(WorkerError::Unexpected("the channel closed before an answer"))
}

/// Enrolls with `token` and saves the identity. The private key never leaves this machine.
///
/// # Errors
/// The token is invalid, the controller cannot be reached or refused, or the identity cannot
/// be saved.
pub async fn enroll(cfg: &WorkerConfig, token: &str, executor: &Executor) -> Result<WorkerIdentity, WorkerError> {
    let boot = caps::BootIdentity::new();
    enroll_with_boot(cfg, token, executor, &boot).await
}

async fn enroll_with_boot(
    cfg: &WorkerConfig,
    token: &str,
    executor: &Executor,
    boot: &caps::BootIdentity,
) -> Result<WorkerIdentity, WorkerError> {
    let token = EnrollToken::parse(token)?;
    let (key_pem, csr_pem) = andaime_pki::worker_csr(&cfg.name)?;
    let mut ws = dial(&cfg.controller, andaime_pki::enroll_client_config(&token.ca_fingerprint)?).await?;
    let sandbox = executor.sandboxes().probe().await;
    let repo_actions = executor.tool_names().iter().any(|t| t == "repo");
    let capabilities =
        caps::detect(&cfg.workspace, &cfg.labels, cfg.slots, executor.tool_names(), sandbox, boot, repo_actions);
    let hello = WorkerMsg::Enroll {
        protocol: PROTOCOL_VERSION,
        version: VERSION.into(),
        token: token.encode(),
        name: cfg.name.clone(),
        csr_pem,
        capabilities,
    };
    send(&mut ws, &hello).await?;
    let reply = recv_answer(&mut ws, "waiting for the enrollment answer").await;
    if let Err(e) = ws.close(None).await {
        tracing::debug!(error = %e, "closing the enrollment connection");
    }
    match reply? {
        ControllerMsg::Enrolled { worker_id, cert_pem, ca_pem } => {
            if andaime_pki::fingerprint(andaime_pki::cert_der_from_pem(&ca_pem)?.as_ref()) != token.ca_fingerprint {
                return Err(WorkerError::CaMismatch);
            }
            let id = WorkerIdentity { worker_id, key_pem, cert_pem, ca_pem };
            id.save(&cfg.data_dir)?;
            tracing::info!(worker_id = %id.worker_id, "enrolled");
            Ok(id)
        }
        ControllerMsg::Refused { reason } => Err(WorkerError::Refused(reason)),
        _ => Err(WorkerError::Unexpected("not an enrollment answer")),
    }
}

/// What one session shares with the calls it starts.
struct Shared {
    executor: Arc<Executor>,
    slots: Arc<Semaphore>,
    out: mpsc::Sender<WorkerMsg>,
    draining: std::sync::atomic::AtomicBool,
    /// The same for enrollment and every session of this worker process; a restart changes it.
    boot: caps::BootIdentity,
    updates: Arc<Updates>,
    relay: Arc<Relay>,
    /// What the sandboxes could do when [`keep_sandboxes`] last looked.
    sandboxes: watch::Sender<SandboxCaps>,
}

impl Shared {
    /// What this worker can do, with `sandbox` as what its sandboxes can.
    fn capabilities(&self, cfg: &WorkerConfig, sandbox: SandboxCaps) -> Capabilities {
        let tools = self.executor.tool_names();
        let repo_actions = tools.iter().any(|t| t == "repo");
        let mut capabilities =
            caps::detect(&cfg.workspace, &cfg.labels, cfg.slots, tools, sandbox, &self.boot, repo_actions);
        capabilities.build = self.updates.build_info();
        capabilities
    }
}

/// Runs the worker until `shutdown` fires, then gives running calls a moment to stop.
///
/// # Errors
/// The worker could not start: bad settings, no identity and no token, or a failed enrollment.
/// Once running, lost connections are retried, not returned.
pub async fn run(cfg: WorkerConfig, shutdown: CancellationToken) -> Result<(), WorkerError> {
    run_with(cfg, UpdateSetup::default(), shutdown).await
}

/// As [`run`], on a machine whose side of updates is laid out as `updates` says.
///
/// # Errors
/// As [`run`].
pub async fn run_with(cfg: WorkerConfig, updates: UpdateSetup, shutdown: CancellationToken) -> Result<(), WorkerError> {
    cfg.validate()?;
    let repo = repo::RepoTool::new(&cfg.data_dir, &cfg.workspace, &cfg.controller)
        .map_err(|e| WorkerError::Config(format!("cannot prepare the repo tool in {}: {e}", cfg.data_dir.display())))?;
    let relay = Relay::new(&cfg.controller, cfg.services_port, &cfg.data_dir);
    let executor = Arc::new(
        Executor::with_tools(&cfg.data_dir, &cfg.workspace, vec![Arc::new(repo)])?
            .with_sandboxes(SandboxSettings::new(&cfg.name))
            .with_relay(Arc::clone(&relay)),
    );
    // Containers a previous run left may still run what its agents started: none survives a
    // restart. Reset them before putting back checkouts a previous run held.
    reset_sandboxes(&executor, true).await;
    // Checkouts a previous run held while git ran on them go back before any agent's tools run.
    match crate::repo::restore_held(&cfg.workspace) {
        Ok(restored) if restored > 0 => tracing::warn!(restored, "moved back checkouts held since an earlier run"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "could not restore checkouts held since an earlier run"),
    }
    if let Some(aside) = crate::repo::set_half_made_aside(&cfg.data_dir) {
        // Gigabytes in many small files, so it does not hold up the start.
        tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&aside) {
            Ok(()) => tracing::info!("removed git directories an earlier run left half made"),
            Err(e) => tracing::warn!(error = %e, "git directories an earlier run left half made are still there"),
        });
    }
    // Gate directories are not swept by age at startup: the worker cannot know which checkouts
    // belong to attempts the controller still has active (see `RepoTool::sweep_gate_dirs`). The
    // controller cleans terminal attempt/audit/settle directories after a grace, across runs and
    // once more when a run settles; an operator can run the guarded `repo` `sweep_gates` action
    // (or `clean_gate` for one directory) through `andaime exec` or `/api/workers/{id}/exec`.
    let boot = caps::BootIdentity::new();
    let identity = match WorkerIdentity::load(&cfg.data_dir)? {
        Some(id) => id,
        None => enroll_with_boot(&cfg, cfg.token.as_deref().ok_or(WorkerError::NotEnrolled)?, &executor, &boot).await?,
    };
    let mut ids = Identities::load(&cfg.data_dir, identity)?;
    let (out, mut outbound) = mpsc::channel(OUTBOUND_QUEUE);
    let updates = Arc::new(Updates::new(updates, &cfg.data_dir, &cfg.controller, out.clone()));
    let shared = Arc::new(Shared {
        executor: Arc::clone(&executor),
        slots: Arc::new(Semaphore::new(usize::try_from(cfg.slots).unwrap_or(1))),
        out,
        draining: std::sync::atomic::AtomicBool::new(false),
        boot,
        updates,
        relay,
        sandboxes: watch::Sender::new(SandboxCaps::default()),
    });
    let span = tracing::info_span!("worker", id = %ids.current.worker_id);
    async {
        // A checkout whose move back failed at the end of a call stays in `.andaime-held` until
        // traffic happens to restore it; a small background sweep retries it every half minute.
        let restore_workspace = cfg.workspace.clone();
        let restore_stop = shutdown.clone();
        let restorer = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.tick().await;
            loop {
                tokio::select! {
                    () = restore_stop.cancelled() => break,
                    _ = tick.tick() => {
                        let workspace = restore_workspace.clone();
                        match tokio::task::spawn_blocking(move || crate::repo::restore_held(&workspace)).await {
                            Ok(Ok(0)) => {}
                            Ok(Ok(n)) => tracing::warn!(restored = n, "moved back checkouts held since an earlier call"),
                            Ok(Err(e)) => tracing::warn!(error = %e, "could not restore held checkouts"),
                            Err(e) => tracing::warn!(error = %e, "could not restore held checkouts"),
                        }
                    }
                }
            }
        });
        let keeper = tokio::spawn({
            let (shared, stop) = (Arc::clone(&shared), shutdown.clone());
            async move { stop.run_until_cancelled(keep_sandboxes(shared.executor.sandboxes(), &shared.sandboxes)).await }
                .in_current_span()
        });
        let mut backoff = Duration::from_secs(1);
        // The session a renewal ended stays open until the next one is welcomed, so the
        // controller sees one connection replace the other rather than the worker going away.
        let mut handover = None;
        while !shutdown.is_cancelled() {
            let started = Instant::now();
            let result = session(&cfg, &mut ids, handover.take(), &shared, &mut outbound, &shutdown).await;
            if shutdown.is_cancelled() {
                break;
            }
            match result {
                Ok(Ended::Renewed(old)) => {
                    handover = Some(old);
                    continue;
                }
                Ok(Ended::Closed) => tracing::warn!("the controller closed the control channel"),
                Err(WorkerError::Refused(reason)) if ids.next.is_some() => {
                    tracing::warn!(%reason, "the controller refused the renewed certificate; back to the current one");
                    ids.refused_next(&cfg.data_dir);
                    continue;
                }
                Err(WorkerError::Refused(reason)) => tracing::error!(%reason, "the controller refused this worker"),
                Err(e) => tracing::warn!(error = %e, "control channel lost"),
            }
            if started.elapsed() > STABLE_AFTER {
                backoff = Duration::from_secs(1);
            }
            let wait = backoff + jitter(backoff / 2);
            tracing::info!(in_secs = wait.as_secs_f32(), "reconnecting");
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = shutdown.cancelled() => break,
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
        shared.updates.stop().await;
        executor.stop_all(STOP_GRACE).await;
        shared.relay.close().await;
        restorer.abort();
        keeper.abort();
        reset_sandboxes(&executor, false).await;
        tracing::info!("worker stopped");
    }
    .instrument(span)
    .await;
    Ok(())
}

/// Removes the agents' containers, when the worker starts and when it stops, giving up after a
/// minute. Where Docker is not installed there is nothing to do.
async fn reset_sandboxes(executor: &Executor, starting: bool) {
    let sandboxes = executor.sandboxes();
    match tokio::time::timeout(STOP_GRACE * 6, sandboxes.reset(starting)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(n)) => tracing::info!(removed = n, starting, "removed the agent sandboxes"),
        Ok(Err(e)) => tracing::debug!(error = %e, "could not list the agent sandboxes"),
        Err(_) => tracing::warn!("removing the agent sandboxes took too long"),
    }
}

/// What the sandboxes can do now, `before` being what they could at the last look.
async fn look_at_sandboxes(sandboxes: &Sandboxes, before: &SandboxCaps) -> SandboxCaps {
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
/// missing, removes the containers of gate checkouts nobody uses, and says in `known` what the
/// sandboxes can do now.
async fn keep_sandboxes(sandboxes: &Sandboxes, known: &watch::Sender<SandboxCaps>) {
    let tell = |caps: &SandboxCaps| {
        known.send_if_modified(|known| {
            let changed = known != caps;
            if changed {
                known.clone_from(caps);
            }
            changed
        });
    };
    loop {
        let before = known.borrow().clone();
        let caps = look_at_sandboxes(sandboxes, &before).await;
        tell(&caps);
        if sandboxes.build_missing_image(&caps, async || tell(&sandboxes.probe().await)).await {
            continue;
        }
        let removed = sandboxes.sweep_gate_containers(GATE_IDLE).await;
        if removed > 0 {
            tracing::info!(removed, "removed the sandboxes of gate checkouts nobody uses");
        }
        tokio::time::sleep(SANDBOXES_EVERY).await;
    }
}

fn jitter(max: Duration) -> Duration {
    use rand::RngExt;
    let max_ms = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(rand::rng().random_range(0..=max_ms))
}

/// How a session ended without an error.
enum Ended {
    /// The controller closed the channel, or the worker is stopping.
    Closed,
    /// A renewed certificate was saved: the next session uses it, and closes this socket once it
    /// is welcomed.
    Renewed(Box<Ws>),
}

async fn session(
    cfg: &WorkerConfig,
    ids: &mut Identities,
    handover: Option<Box<Ws>>,
    shared: &Arc<Shared>,
    outbound: &mut mpsc::Receiver<WorkerMsg>,
    shutdown: &CancellationToken,
) -> Result<Ended, WorkerError> {
    use std::sync::atomic::Ordering;
    let tls = ids.active().client_config()?;
    let mut ws = dial(&cfg.controller, Arc::clone(&tls)).await?;
    // Before the probe: a change after it is then heard of below.
    let mut sandboxes = shared.sandboxes.subscribe();
    let sandbox = shared.executor.sandboxes().probe().await;
    if let Some(problem) = &sandbox.problem {
        tracing::info!(%problem, "agent sandboxes are not available on this worker");
    }
    // What the controller knows of the sandboxes; it hears of every change.
    let mut told = sandbox.clone();
    let hello = WorkerMsg::Hello {
        protocol: PROTOCOL_VERSION,
        version: VERSION.into(),
        name: cfg.name.clone(),
        capabilities: shared.capabilities(cfg, sandbox),
        running: shared.executor.running_ids(),
    };
    send(&mut ws, &hello).await?;
    let heartbeat = match recv_answer(&mut ws, "waiting for the welcome").await? {
        ControllerMsg::Welcome { worker_id, heartbeat_secs } => {
            if worker_id != ids.active().worker_id {
                tracing::warn!(got = %worker_id, "the controller knows this worker under another id");
            }
            tracing::info!(controller = %cfg.controller, "connected");
            Duration::from_secs(u64::from(heartbeat_secs.clamp(1, 300)))
        }
        ControllerMsg::Refused { reason } => return Err(WorkerError::Refused(reason)),
        _ => return Err(WorkerError::Unexpected("not a welcome")),
    };
    // Welcomed with a renewed certificate: the controller now refuses the old one, so it goes.
    if ids.accepted(&cfg.data_dir)? {
        tracing::info!("now using the renewed certificate; the old key is gone");
    }
    shared.relay.welcomed(Arc::clone(&tls));
    shared.updates.welcomed(tls).await;
    if let Some(mut old) = handover
        && let Err(e) = (*old).close(None).await
    {
        tracing::debug!(error = %e, "closing the session before the renewal");
    }
    let mut renewer = Renewer::default();
    if ids.current.renewal_due() {
        tracing::info!("the certificate ends soon: asking for a new one");
        ask_renewal(&mut ws, &mut renewer, &cfg.name).await?;
    }
    let mut check = tokio::time::interval_at(Instant::now() + renew::CHECK_EVERY, renew::CHECK_EVERY);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick = tokio::time::interval_at(Instant::now() + heartbeat, heartbeat);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                if let Err(e) = ws.close(None).await {
                    tracing::debug!(error = %e, "closing the control channel");
                }
                return Ok(Ended::Closed);
            }
            _ = check.tick() => {
                if ids.current.renewal_due() && !renewer.waiting() {
                    tracing::info!("the certificate ends soon: asking for a new one");
                    ask_renewal(&mut ws, &mut renewer, &cfg.name).await?;
                }
            }
            _ = tick.tick() => {
                let egress = shared.executor.sandboxes().egress().totals();
                let load = caps::load(shared.executor.running_count(), egress, &cfg.workspace);
                send(&mut ws, &WorkerMsg::Heartbeat { load }).await?;
            }
            Ok(()) = sandboxes.changed() => {
                let now = sandboxes.borrow_and_update().clone();
                if now != told {
                    tracing::info!(ready = now.ready, problem = now.problem.as_deref(), "what the sandboxes can do changed");
                    told.clone_from(&now);
                    send(&mut ws, &WorkerMsg::Capabilities { capabilities: shared.capabilities(cfg, now) }).await?;
                }
            }
            Some(msg) = outbound.recv() => {
                send(&mut ws, &msg).await?;
                if matches!(msg, WorkerMsg::ExecDone { .. })
                    && shared.draining.load(Ordering::Relaxed)
                    && shared.executor.running_count() == 0
                {
                    send(&mut ws, &drained(shared)).await?;
                }
            }
            incoming = recv(&mut ws) => {
                let Some(msg) = incoming? else { return Ok(Ended::Closed) };
                match msg {
                    ControllerMsg::Rekey => {
                        tracing::info!("the controller asked for a new key");
                        ask_renewal(&mut ws, &mut renewer, &cfg.name).await?;
                    }
                    ControllerMsg::Renewed { cert_pem } => match renewer.renewed(&ids.current, &cert_pem) {
                        Ok(next) => {
                            ids.stage(next, &cfg.data_dir)?;
                            tracing::info!("got a renewed certificate; reconnecting with it");
                            return Ok(Ended::Renewed(Box::new(ws)));
                        }
                        Err(e) => tracing::warn!(error = %e, "ignored a renewed certificate"),
                    },
                    ControllerMsg::RenewRefused { reason } => {
                        tracing::warn!(%reason, "the controller did not renew the certificate; the next check asks again");
                    }
                    other => {
                        if let Some(reply) = handle(shared, other)? {
                            send(&mut ws, &reply).await?;
                        }
                    }
                }
            }
        }
    }
}

/// Sends a renewal request with a new key. A key that cannot be made is logged, not fatal: the
/// session goes on, and the next check tries again.
async fn ask_renewal(ws: &mut Ws, renewer: &mut Renewer, name: &str) -> Result<(), WorkerError> {
    match renewer.request(name) {
        Ok(request) => send(ws, &request).await,
        Err(e) => {
            tracing::warn!(error = %e, "could not make a key to renew the certificate");
            Ok(())
        }
    }
}

/// Acts on one controller message; returns what to answer right away, if anything.
fn handle(shared: &Arc<Shared>, msg: ControllerMsg) -> Result<Option<WorkerMsg>, WorkerError> {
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
                        Some("doctor" | "repair_workspace" | "commit" | "task_checkouts" | "tidy_checkouts" | "forget")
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
fn drained(shared: &Arc<Shared>) -> WorkerMsg {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> Result<(String, u16), WorkerError> {
        Address::parse(s).map(|a| (a.host, a.port))
    }

    #[test]
    fn controller_addresses_parse() {
        assert_eq!(addr("10.0.0.1:7301").unwrap(), ("10.0.0.1".into(), 7301));
        assert_eq!(addr("wss://ctl.example:9000/").unwrap(), ("ctl.example".into(), 9000));
        assert_eq!(addr("controller").unwrap(), ("controller".into(), DEFAULT_PORT));
        assert_eq!(addr("[::1]:7400").unwrap(), ("::1".into(), 7400));
        assert_eq!(addr("[::1]").unwrap(), ("::1".into(), DEFAULT_PORT));
        for bad in ["host:notaport", "::1:7301", "", "a b:1", "[::1]x", "user@host:1"] {
            assert!(addr(bad).is_err(), "{bad}");
        }
        assert_eq!(Address::parse("[::1]:1").unwrap().authority(), "[::1]:1");
    }

    fn config() -> WorkerConfig {
        let base = std::env::temp_dir();
        WorkerConfig {
            controller: "ctl:7301".into(),
            token: None,
            data_dir: base.join("data"),
            workspace: base.join("ws"),
            name: "w-test".into(),
            labels: vec!["nl".into()],
            slots: 4,
            services_port: 0,
        }
    }

    #[test]
    fn settings_are_checked() {
        assert!(config().validate().is_ok());
        let bad = [
            WorkerConfig { slots: 0, ..config() },
            WorkerConfig { name: "has space".into(), ..config() },
            WorkerConfig { labels: vec![String::new()], ..config() },
            WorkerConfig { data_dir: "relative".into(), ..config() },
            WorkerConfig { controller: "a:b:c".into(), ..config() },
        ];
        for c in bad {
            assert!(matches!(c.validate(), Err(WorkerError::Config(_))), "{c:?}");
        }
    }

    #[test]
    fn jitter_stays_in_range() {
        for _ in 0..100 {
            assert!(jitter(Duration::from_millis(10)) <= Duration::from_millis(10));
        }
        assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn sandboxes_that_worked_are_not_given_up_after_one_look() {
        let dir = tempfile::tempdir().unwrap();
        let settings = SandboxSettings { docker: dir.path().join("no-docker"), ..SandboxSettings::new("w") };
        let sandboxes = Sandboxes::new(settings, dir.path(), &dir.path().join("data"));
        let took = async |ready: bool| {
            let started = Instant::now();
            let caps = look_at_sandboxes(&sandboxes, &SandboxCaps { ready, ..SandboxCaps::default() }).await;
            assert!(!caps.ready && !caps.gate && caps.problem.is_some(), "{caps:?}");
            started.elapsed()
        };
        assert_eq!(took(false).await, Duration::ZERO, "that is no news");
        assert_eq!(took(true).await, DOUBT_EVERY * DOUBTS);
    }

    /// A `docker` that has no image until one is built, and fails the first build.
    #[cfg(target_os = "linux")]
    const FAKE_DOCKER: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >>"$d/calls"
case "$1 $2" in
  "version "*) echo 27.0 ;;
  "image inspect")
    [ -e "$d/named" ] || { echo "Error response from daemon: No such image: $3" >&2; exit 1; }
    echo '[{"Id":"sha256:1","Config":{"Labels":{"andaime.sandbox.egress-relay":"socat"}}}]' ;;
  "build "*) [ -e "$d/tried" ] || { touch "$d/tried"; echo "no route to deb.debian.org" >&2; exit 1; } ;;
  "tag "*) touch "$d/named" ;;
esac
"#;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_worker_without_the_image_builds_it_and_says_how_far_it_is() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = tempfile::tempdir().unwrap();
        if std::fs::metadata(dir.path()).unwrap().uid() == 0 {
            // Root's sandboxes never are ready.
            return;
        }
        let docker = dir.path().join("docker");
        std::fs::write(&docker, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = SandboxSettings { docker, ..SandboxSettings::new("w") };
        let sandboxes = Sandboxes::new(settings, dir.path(), &dir.path().join("data"));
        let known = watch::Sender::new(SandboxCaps::default());
        let mut heard = known.subscribe();
        let watched = async {
            let mut said = Vec::new();
            loop {
                let caps = heard.borrow_and_update().clone();
                let ready = caps.ready;
                said.push(caps);
                if ready {
                    return said;
                }
                heard.changed().await.unwrap();
                // The wait after a failed build is a minute: skip it. No `docker` runs now, whose
                // time would be up at once.
                if heard.borrow().problem.as_deref().is_some_and(|p| p.contains("could not be built")) {
                    tokio::time::pause();
                    tokio::time::advance(SANDBOXES_EVERY * 2).await;
                    tokio::time::resume();
                }
            }
        };
        let said = tokio::select! {
            said = watched => said,
            () = keep_sandboxes(&sandboxes, &known) => unreachable!(),
        };
        let says = |text: &str| {
            said.iter()
                .any(|c| c.gate && c.preparing && !c.ready && c.problem.as_deref().is_some_and(|p| p.contains(text)))
        };
        assert!(
            says("building the sandbox image") && says("could not be built") && says("no route to deb"),
            "{said:?}"
        );
        let last = said.last().unwrap();
        assert!(last.ready && last.gate && last.egress && !last.preparing && last.problem.is_none(), "{last:?}");
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let named = |c: &&str| c.starts_with("tag ") && c.ends_with(andaime_proto::DEFAULT_IMAGE);
        assert_eq!(calls.lines().filter(named).count(), 1, "{calls}");
        assert_eq!(
            calls.lines().filter(|c| c.starts_with("run --rm")).count(),
            2,
            "checked before it is named: {calls}"
        );
    }
}
