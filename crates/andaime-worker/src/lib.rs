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
//! `RemoveSandbox`, after a while without a call (a gate checkout's after 10 minutes, an agent's
//! after an hour, the agent's folder staying), and all of them (with whatever still runs in them)
//! when the worker starts and when it stops. The worker builds the image they run by itself, and
//! brings every sandbox the tools its repository declares. When what its sandboxes can do
//! changes, it tells the controller ([`WorkerMsg::Capabilities`]).
//!
//! Commands of a project that has services with a hidden key reach them through the worker's relay
//! ([`services`]).
//!
//! The worker renews its certificate before it ends, over its session ([`renew`]), and takes new
//! versions of itself the same way ([`update`]).

mod calls;
pub mod caps;
mod channel;
mod config;
pub(crate) mod disk;
mod disk_care;
mod docker;
mod docker_api;
#[cfg(test)]
#[cfg(target_os = "linux")]
mod docker_tests;
pub mod egress;
mod enroll;
pub mod executor;
mod image;
mod json_merge;
mod packages;
mod renew;
pub mod repo;
pub mod sandbox;
mod sandbox_care;
pub mod services;
mod session;
mod tools;
mod update;

pub use config::{DEFAULT_PORT, WorkerConfig};
pub use enroll::enroll;
pub use update::UpdateSetup;

pub(crate) use channel::connect;
pub(crate) use config::Address;

use crate::channel::Ws;
use crate::enroll::enroll_with_boot;
use crate::executor::{Executor, ExecutorError};
use crate::renew::Identities;
use crate::sandbox::SandboxSettings;
use crate::sandbox_care::{keep_sandboxes, reset_sandboxes};
use crate::services::Relay;
use crate::session::{Ended, session};
use crate::update::Updates;
use andaime_pki::{PkiError, WorkerIdentity};
use andaime_proto::{Capabilities, CodecError, SandboxCaps, TokenError, WorkerMsg};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// This build's version, sent to the controller.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A session that lasted this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// Messages waiting for the controller, across reconnects.
const OUTBOUND_QUEUE: usize = 256;
/// How long running calls get to stop when the worker shuts down.
const STOP_GRACE: Duration = Duration::from_secs(10);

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
    let (relay, executor) = executor_of(&cfg)?;
    // Containers a previous run left may still run what its agents started: none survives a
    // restart. Reset them before putting back checkouts a previous run held.
    reset_sandboxes(&executor, true).await;
    put_back_held(&cfg.workspace);
    remove_half_made(&cfg.data_dir);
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
        executor,
        slots: Arc::new(Semaphore::new(usize::try_from(cfg.slots).unwrap_or(1))),
        out,
        draining: std::sync::atomic::AtomicBool::new(false),
        boot,
        updates,
        relay,
        sandboxes: watch::Sender::new(SandboxCaps::default()),
    });
    let span = tracing::info_span!("worker", id = %ids.current.worker_id);
    serve(&cfg, &mut ids, &shared, &mut outbound, &shutdown).instrument(span).await;
    Ok(())
}

/// The relay to the services with a hidden key, and what runs the calls that may use them.
fn executor_of(cfg: &WorkerConfig) -> Result<(Arc<Relay>, Arc<Executor>), WorkerError> {
    let repo = Arc::new(repo::RepoTool::new(&cfg.data_dir, &cfg.workspace, &cfg.controller).map_err(|e| {
        WorkerError::Config(format!("cannot prepare the repo tool in {}: {e}", cfg.data_dir.display()))
    })?);
    let relay = Relay::new(&cfg.controller, cfg.services_port, &cfg.data_dir);
    let extra: Vec<Arc<dyn andaime_tools::Tool>> = vec![Arc::clone(&repo) as Arc<dyn andaime_tools::Tool>];
    let executor = Executor::with_tools(&cfg.data_dir, &cfg.workspace, extra)?
        .with_repo_tool(repo)
        .with_sandboxes(SandboxSettings::new(&cfg.name))
        .with_relay(Arc::clone(&relay));
    Ok((relay, Arc::new(executor)))
}

/// Checkouts a previous run held while git ran on them go back before any agent's tools run.
fn put_back_held(workspace: &Path) {
    match crate::repo::restore_held(workspace) {
        Ok(restored) if restored > 0 => tracing::warn!(restored, "moved back checkouts held since an earlier run"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "could not restore checkouts held since an earlier run"),
    }
}

/// Removes the git directories a previous run left half made. Gigabytes in many small files, so
/// it does not hold up the start.
fn remove_half_made(data_dir: &Path) {
    if let Some(aside) = crate::repo::set_half_made_aside(data_dir) {
        tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&aside) {
            Ok(()) => tracing::info!("removed git directories an earlier run left half made"),
            Err(e) => tracing::warn!(error = %e, "git directories an earlier run left half made are still there"),
        });
    }
}

/// Keeps the control channel, and what is done beside it, until `shutdown` fires; then stops
/// everything the worker runs.
async fn serve(
    cfg: &WorkerConfig,
    ids: &mut Identities,
    shared: &Arc<Shared>,
    outbound: &mut mpsc::Receiver<WorkerMsg>,
    shutdown: &CancellationToken,
) {
    let restorer = tokio::spawn(retry_held(cfg.workspace.clone(), shutdown.clone()));
    let keeper = tokio::spawn({
        let (shared, stop) = (Arc::clone(shared), shutdown.clone());
        async move { stop.run_until_cancelled(keep_sandboxes(shared.executor.sandboxes(), &shared.sandboxes)).await }
            .in_current_span()
    });
    let housekeeper = tokio::spawn({
        let (executor, stop) = (Arc::clone(&shared.executor), shutdown.clone());
        async move { stop.run_until_cancelled(disk_care::keep_disk(executor, disk_care::HYGIENE_EVERY)).await }
            .in_current_span()
    });
    // The session a renewal ended stays open until the next one is welcomed, so the
    // controller sees one connection replace the other rather than the worker going away.
    let mut handover = None;
    keep_connected(cfg, ids, &mut handover, shared, outbound, shutdown).await;
    shared.updates.stop().await;
    shared.executor.stop_all(STOP_GRACE).await;
    shared.relay.close().await;
    restorer.abort();
    keeper.abort();
    housekeeper.abort();
    reset_sandboxes(&shared.executor, false).await;
    tracing::info!("worker stopped");
}

/// A checkout whose move back failed at the end of a call stays in `.andaime-held` until
/// traffic happens to restore it; a small background sweep retries it every half minute.
async fn retry_held(workspace: PathBuf, stop: CancellationToken) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.tick().await;
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            _ = tick.tick() => {
                let workspace = workspace.clone();
                match tokio::task::spawn_blocking(move || crate::repo::restore_held(&workspace)).await {
                    Ok(Ok(0)) => {}
                    Ok(Ok(n)) => tracing::warn!(restored = n, "moved back checkouts held since an earlier call"),
                    Ok(Err(e)) => tracing::warn!(error = %e, "could not restore held checkouts"),
                    Err(e) => tracing::warn!(error = %e, "could not restore held checkouts"),
                }
            }
        }
    }
}

/// Holds one session after the other until `shutdown` fires, with a wait between them that grows
/// while they fail.
async fn keep_connected(
    cfg: &WorkerConfig,
    ids: &mut Identities,
    handover: &mut Option<Box<Ws>>,
    shared: &Arc<Shared>,
    outbound: &mut mpsc::Receiver<WorkerMsg>,
    shutdown: &CancellationToken,
) {
    let mut backoff = Duration::from_secs(1);
    while !shutdown.is_cancelled() {
        let started = Instant::now();
        let result = session(cfg, ids, handover.take(), shared, outbound, shutdown).await;
        if shutdown.is_cancelled() {
            break;
        }
        match result {
            Ok(Ended::Renewed(old)) => {
                *handover = Some(old);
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
}

fn jitter(max: Duration) -> Duration {
    use rand::RngExt;
    let max_ms = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(rand::rng().random_range(0..=max_ms))
}

#[cfg(test)]
mod tests;
