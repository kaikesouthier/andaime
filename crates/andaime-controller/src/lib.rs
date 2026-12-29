//! The Andaime controller: the web panel, the worker hub, the store and the provider limiters,
//! in one daemon.
//!
//! It listens on two ports. The panel port serves HTTPS with the controller's own CA, or plain
//! HTTP behind a reverse proxy. Workers dial the worker port with mutual TLS, so they need no
//! inbound port of their own.

mod assets;
pub mod auth;
pub mod brief;
pub mod config;
pub mod gate;
pub mod git;
pub mod hub;
pub mod overview;
mod packed;
pub mod pages;
pub mod panel;
pub mod pictures;
pub mod project;
pub mod reading;
pub mod releases;
pub mod run;
pub mod sandbox;
pub mod serve;
pub mod services;
mod startup;
mod upkeep;
mod worker_port;

pub use startup::start;

use crate::config::{Config, Env};
use crate::git::{GitError, Repos};
use crate::hub::Hub;
use crate::run::RunCtx;
use crate::services::ServicesError;
use andaime_pki::PkiError;
use andaime_store::{Store, StoreError};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The file in the data dir that holds the owner token.
pub const OWNER_TOKEN_FILE: &str = "owner.token";
/// The folder in the data dir with the CA and the controller's certificate.
pub const PKI_DIR: &str = "pki";
/// How long the runs get to stop: what each takes at most, and a little for its last writes.
const RUNS_GRACE: Duration = run::start::LONGEST_WIND_DOWN.saturating_add(Duration::from_secs(5));
/// How long the worker sessions get to end once the runs have stopped.
const SESSIONS_GRACE: Duration = Duration::from_secs(5);
/// How long the listeners and the background tasks get after that: a listener gives its open
/// requests [`ServeLimits::grace`](serve::ServeLimits::grace).
const TASKS_GRACE: Duration = Duration::from_secs(6);
/// The longest a stop takes, up to the store's close. The unit's `TimeoutStopSec` must leave
/// room for it: past that systemd kills the controller before its last writes.
pub const LONGEST_STOP: Duration = RUNS_GRACE.saturating_add(SESSIONS_GRACE).saturating_add(TASKS_GRACE);

/// Why the controller could not start.
#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error(transparent)]
    Pki(#[from] PkiError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the limits of provider account `{account}`: {message}")]
    Limits { account: String, message: String },
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("cannot listen on {addr} ({what}): {source}")]
    Listen { what: &'static str, addr: SocketAddr, source: std::io::Error },
    #[error(transparent)]
    Models(#[from] run::models::ModelsError),
    #[error("the run cannot start: {0}")]
    Run(#[from] run::start::RunError),
    #[error(transparent)]
    Project(#[from] project::ProjectError),
    #[error(transparent)]
    Services(#[from] ServicesError),
}

/// A started controller.
pub struct Controller {
    pub panel_addr: SocketAddr,
    pub worker_addr: SocketAddr,
    pub panel_tls: bool,
    pub data_dir: PathBuf,
    pub owner_token: String,
    pub ca_fingerprint: String,
    pub ca_pem: String,
    pub store: Store,
    pub hub: Arc<Hub>,
    pub repos: Arc<Repos>,
    /// Every configured project, its runtime and its lifecycle state.
    pub projects: Arc<project::ProjectRegistry>,
    /// The legacy project's run, when the configuration asks for one ([`Config::wants_run`]).
    pub run: Option<RunCtx>,
    tasks: Vec<JoinHandle<()>>,
    /// The controller's stop: no new work, the runs wind down.
    shutdown: CancellationToken,
    /// The workers' stop: their sessions and their port. It fires after the runs have stopped.
    workers: CancellationToken,
}

impl std::fmt::Debug for Controller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Controller")
            .field("panel_addr", &self.panel_addr)
            .field("worker_addr", &self.worker_addr)
            .finish_non_exhaustive()
    }
}

impl Controller {
    /// Waits for `shutdown`, then until everything has stopped: the runs first, while their
    /// workers are still connected, then the worker sessions, the listeners and the background
    /// tasks. Then closes the store, after its queued writes. Takes [`LONGEST_STOP`] at most,
    /// apart from the store's close: what does not stop in time is left behind.
    ///
    /// The workers go last because a run without workers does not wind down, it loses work: its
    /// agents' last calls fail, and the merge gate gives up the checks of workers that went away
    /// instead of leaving them for the next start.
    pub async fn join(self) {
        self.shutdown.cancelled().await;
        self.hub.stop_operations();
        if tokio::time::timeout(RUNS_GRACE, self.projects.shutdown_all()).await.is_err() {
            tracing::warn!("a run did not stop in time; the next start carries it on");
        }
        self.workers.cancel();
        if tokio::time::timeout(SESSIONS_GRACE, self.hub.wait_sessions()).await.is_err() {
            tracing::warn!("some worker sessions did not end in time");
        }
        let tasks = async {
            for task in self.tasks {
                if let Err(e) = task.await {
                    tracing::error!(error = %e, "a controller task failed");
                }
            }
        };
        if tokio::time::timeout(TASKS_GRACE, tasks).await.is_err() {
            tracing::warn!("a listener or a background task did not stop in time");
        }
        self.projects.model_hub().budget().flush().await;
        self.store.close().await;
        tracing::info!("controller stopped");
    }
}

/// The owner token: read from `<data_dir>/owner.token`, created on first start.
///
/// # Errors
/// The file cannot be written, or the random generator failed.
pub fn owner_token(data_dir: &Path) -> Result<String, PkiError> {
    let path = data_dir.join(OWNER_TOKEN_FILE);
    if let Ok(text) = andaime_pki::read_text(&path) {
        let token = text.trim();
        if token.len() >= 32 {
            return Ok(token.to_owned());
        }
    }
    let token = format!("andaime-owner-{}", hex::encode(andaime_pki::random_bytes::<32>()?));
    andaime_pki::write_private(&path, format!("{token}\n").as_bytes())?;
    tracing::info!(path = %path.display(), "created the owner token");
    Ok(token)
}

/// Runs the controller until `shutdown` fires and everything has stopped.
///
/// # Errors
/// As [`start`].
pub async fn run(config: Config, env: Env, shutdown: CancellationToken) -> Result<(), ControllerError> {
    start(config, env, shutdown).await?.join().await;
    Ok(())
}

#[cfg(test)]
mod tests;
