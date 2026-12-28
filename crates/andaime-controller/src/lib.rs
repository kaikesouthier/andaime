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

use crate::config::{Config, ControllerSection, Env, WebProxy};
use crate::git::{GitError, GitRequest, Repos};
use crate::hub::Hub;
use crate::overview::OverviewSource;
use crate::panel::PanelState;
use crate::pictures::Pictures;
use crate::releases::Releases;
use crate::run::RunCtx;
use crate::run::budget::{Budget, SystemClock};
use crate::run::model_hub::ModelHub;
use crate::serve::{Peer, ServeLimits};
use crate::services::{Services, ServicesError};
use andaime_pki::{Ca, PkiError};
use andaime_provider::Limiter;
use andaime_store::{Level, NewEvent, Store, StoreError, now_ms};
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::IntoResponse;
use axum::routing::{any, get};
use axum::{Extension, Router};
use config::StoreSync;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The file in the data dir that holds the owner token.
pub const OWNER_TOKEN_FILE: &str = "owner.token";
/// The folder in the data dir with the CA and the controller's certificate.
pub const PKI_DIR: &str = "pki";
/// How often stale worker connections are dropped.
const REAP_EVERY: Duration = Duration::from_secs(5);
/// A sent exec gets this long past its own timeout before it is failed: the worker enforces
/// the timeout, so a connected worker answers well within it.
const EXEC_GRACE: Duration = Duration::from_secs(120);
/// An exec waiting for a worker that stays away this long is failed, not run.
const EXEC_OFFLINE_DEADLINE: Duration = Duration::from_secs(6 * 3600);
/// No exec is judged offline this soon after the controller starts.
const EXEC_OFFLINE_DEADLINE_AFTER_START: Duration = Duration::from_secs(600);
/// How often old history is pruned.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// How often the store's statistics are looked at again. They are also taken at each start.
const OPTIMIZE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// The most gate cache entries one project keeps between prunes.
const GATE_CACHE_MAX_ENTRIES: usize = 4096;
/// How long the runs get to stop: what each takes at most, and a little for its last writes.
const RUNS_GRACE: Duration = run::start::LONGEST_WIND_DOWN.saturating_add(Duration::from_secs(5));
/// How long the worker sessions get to end once the runs have stopped.
const SESSIONS_GRACE: Duration = Duration::from_secs(5);
/// How long the listeners and the background tasks get after that: a listener gives its open
/// requests [`ServeLimits::grace`].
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

/// Opens the store, the CA and both listeners, and starts serving until `shutdown` fires.
///
/// # Errors
/// A file, the store, a port or a provider's limits failed; the error says which.
pub async fn start(config: Config, env: Env, shutdown: CancellationToken) -> Result<Controller, ControllerError> {
    andaime_pki::install_default_provider();
    let config = Arc::new(config);
    let c = &config.controller;
    let data_dir = c.data_dir.clone();
    let pki_dir = data_dir.join(PKI_DIR);
    andaime_pki::create_private_dir(&pki_dir)?;

    let ca = Arc::new(Ca::load_or_create(&pki_dir)?);
    let identity = ca.load_or_issue_server_cert(&pki_dir, &config.cert_names())?;
    let owner_token = owner_token(&data_dir)?;

    let sync = match c.store_sync {
        StoreSync::Full => andaime_store::Durability::Full,
        StoreSync::Normal => andaime_store::Durability::Normal,
    };
    let store = Store::open_with_durability(&data_dir.join("andaime.db"), sync).await?;
    store.mark_all_workers_offline().await?;
    if let Err(e) = store.set_meta("owner.token_hash", &andaime_store::hash_secret(&owner_token)).await {
        tracing::warn!(error = %e, "could not record the owner token hash");
    }
    tracing::info!(data_dir = %data_dir.display(), "store open");

    // One limiter per provider account (legacy), or per key / billing account for explicit key
    // pools: the names match the ModelHub's limiter names.
    let mut limiters = Vec::new();
    for (name, limits) in config.limiter_specs() {
        let limiter = Limiter::new(name.clone(), limits)
            .map_err(|e| ControllerError::Limits { account: name.clone(), message: e.to_string() })?;
        limiters.push(limiter);
    }
    for (id, p) in &config.providers {
        if p.keys.is_empty() {
            if p.base_url(&env).is_none() {
                tracing::warn!(provider = %id, "the provider has no endpoint yet: its base_url_env variable is unset");
            }
        } else {
            for key in p.resolved_keys(id) {
                if key.enabled && key.base_url(&env).is_none() {
                    tracing::warn!(provider = %id, key = %key.id, "the provider key has no endpoint yet: its base_url_env variable is unset");
                }
            }
        }
    }

    let repos = Arc::new(Repos::new(&data_dir)?);
    if config.names_no_project {
        // All projects are made in the panel.
    } else if git::valid_project(&config.project.name) {
        repos.init(&config.project.name).await?;
    } else {
        tracing::warn!(project = %config.project.name, "the project name cannot name a repository; git hosting is off");
    }

    let heartbeat = Duration::from_secs(u64::from(c.heartbeat_secs));
    // The workers' own stop, not `shutdown`: see [`Controller::join`].
    let workers = CancellationToken::new();
    let hub = Hub::new(store.clone(), Arc::clone(&ca), heartbeat, workers.clone());
    hub.set_web_proxy(WebProxy::new(&config.web, &env));
    let pictures = Pictures::new(&data_dir);
    hub.set_pictures(pictures.clone());
    let services = Services::open(&config, &env, store.clone()).await?;
    if let Some(services) = &services {
        hub.set_services(Arc::clone(services));
    }
    let overview =
        Arc::new(OverviewSource::new(Arc::clone(&config), store.clone(), Arc::clone(&hub), limiters.clone()));

    // What the provider accounts allow, once for every project's run.
    let budget = Budget::load(&config, &env, store.clone(), Arc::new(SystemClock)).await?;
    let models = ModelHub::new(&config, &env, &limiters, Arc::clone(&budget))?;

    let projects = Arc::new(project::ProjectRegistry::new(
        Arc::clone(&config),
        Arc::new(env.clone()),
        store.clone(),
        Arc::clone(&hub),
        Arc::clone(&repos),
        models,
        shutdown.clone(),
    )?);
    projects.sync_store().await?;
    if let Some(services) = &services {
        services.warn_unknown_projects(&projects.ids());
    }
    for id in projects.ids() {
        if id != config.project.name
            && projects.project_config(&id).is_some()
            && git::valid_project(&id)
            && let Err(e) = repos.init(&id).await
        {
            tracing::warn!(project = %id, error = %e, "could not initialize a project's repository");
        }
    }

    let bind = |what, addr| async move {
        TcpListener::bind(addr).await.map_err(|source| ControllerError::Listen { what, addr, source })
    };
    let panel_listener = bind("panel", c.panel_listen).await?;
    let worker_listener = bind("workers", c.worker_listen).await?;
    let local =
        |l: &TcpListener, what, addr| l.local_addr().map_err(|source| ControllerError::Listen { what, addr, source });
    let panel_addr = local(&panel_listener, "panel", c.panel_listen)?;
    let worker_addr = local(&worker_listener, "workers", c.worker_listen)?;

    if !config.wants_run() {
        tracing::info!("no run of its own: the configuration has no [roles] section or no project.goal");
    }
    projects.start_wanted().await;
    hub.set_releases(Releases::new(&data_dir, &c.release_key));

    let pages = pages::Pages::new(&config, &env);
    let panel_state = PanelState {
        store: store.clone(),
        hub: Arc::clone(&hub),
        overview,
        repos: Arc::clone(&repos),
        owner_token: Arc::from(owner_token.as_str()),
        ca_fingerprint: Arc::from(ca.fingerprint()),
        secure_cookie: true,
        login_gate: Arc::default(),
        live_every: Duration::from_secs(2),
        shutdown: shutdown.clone(),
        projects: Arc::clone(&projects),
        pages: pages.clone(),
    };
    let panel_tls = if c.panel_tls { Some(identity.panel_config()?) } else { None };
    let worker_tls = identity.worker_listener_config()?;
    let limits = ServeLimits::default();
    let panel_limits = ServeLimits { anonymous: Some(serve::AnonymousLimits::PANEL_PORT), ..limits };

    let mut tasks = vec![
        tokio::spawn(serve::serve(
            panel_listener,
            panel_tls,
            panel::router(panel_state),
            panel_limits,
            shutdown.clone(),
        )),
        tokio::spawn(serve::serve(
            worker_listener,
            Some(worker_tls),
            worker_router(Arc::clone(&hub), Arc::clone(&repos)),
            ServeLimits { anonymous: Some(serve::AnonymousLimits::WORKER_PORT), ..limits },
            workers.clone(),
        )),
        tokio::spawn(reap_loop(Arc::clone(&hub), offline_after(&config), shutdown.clone())),
        tokio::spawn(prune_loop(store.clone(), pictures, Keep::of(c), shutdown.clone())),
        tokio::spawn(pages::sample_loop(pages, limiters, shutdown.clone())),
        tokio::spawn(hub::doctor_loop(Arc::clone(&hub), shutdown.clone())),
        tokio::spawn(hub::gone_loop(Arc::clone(&hub), shutdown.clone())),
        tokio::spawn(budget.balance_loop(shutdown.clone())),
        tokio::spawn({
            let projects = Arc::clone(&projects);
            async move { projects.forget_loop().await }
        }),
    ];
    if let Some(services) = services {
        // Until the workers' stop: the runs' last calls end while they wind down.
        tasks.push(tokio::spawn(Arc::clone(&services).tend(Arc::clone(&hub), workers.clone())));
        let stop = workers.clone();
        tasks.push(tokio::spawn(async move { services.reading().tend(stop).await }));
    }
    let run_ctx = projects.run_ctx(&config.project.name);

    if let Err(e) = store
        .add_event(NewEvent {
            level: Level::Info,
            kind: "controller",
            subject: "controller".into(),
            title: "Controller started".into(),
            detail: format!("panel on {panel_addr}, workers on {worker_addr}"),
            link: "",
        })
        .await
    {
        tracing::warn!(error = %e, "could not record the start");
    }
    if c.panel_tls {
        // What a browser shows as the certificate's SHA-256 fingerprint, to check on first visit.
        let panel_cert = andaime_pki::cert_der_from_pem(&identity.cert_pem)?;
        let sha256 = colon_hex(&andaime_pki::fingerprint(panel_cert.as_ref()));
        tracing::info!(%panel_addr, cert_sha256 = %sha256, "panel serving HTTPS");
    } else if panel_addr.ip().is_loopback() {
        tracing::info!(%panel_addr, "panel serving plain HTTP on loopback only");
    } else {
        tracing::warn!(%panel_addr, "panel serving plain HTTP: put it behind a TLS proxy, or bind it to loopback");
    }
    tracing::info!(%worker_addr, ca_sha256 = %ca.fingerprint(), "worker port listening (mutual TLS)");
    Ok(Controller {
        panel_addr,
        worker_addr,
        panel_tls: c.panel_tls,
        data_dir,
        owner_token,
        ca_fingerprint: ca.fingerprint(),
        ca_pem: ca.cert_pem().to_owned(),
        store,
        hub,
        repos,
        projects,
        run: run_ctx,
        tasks,
        shutdown,
        workers,
    })
}

/// Runs the controller until `shutdown` fires and everything has stopped.
///
/// # Errors
/// As [`start`].
pub async fn run(config: Config, env: Env, shutdown: CancellationToken) -> Result<(), ControllerError> {
    start(config, env, shutdown).await?.join().await;
    Ok(())
}

/// `ab12…` as `AB:12:…`, the way browsers print fingerprints.
fn colon_hex(hex: &str) -> String {
    let upper: Vec<char> = hex.to_ascii_uppercase().chars().collect();
    upper.chunks(2).map(|pair| pair.iter().collect::<String>()).collect::<Vec<_>>().join(":")
}

fn offline_after(config: &Config) -> Duration {
    Duration::from_secs(u64::from(config.controller.offline_after_secs))
}

async fn reap_loop(hub: Arc<Hub>, offline_after: Duration, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(REAP_EVERY);
    let started = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                hub.reap(offline_after);
                // Right after a start no worker is back yet: give them time before judging the
                // ones that are away.
                let offline = if started.elapsed() < EXEC_OFFLINE_DEADLINE_AFTER_START {
                    Duration::MAX
                } else {
                    EXEC_OFFLINE_DEADLINE
                };
                if let Err(e) = hub.expire_execs(EXEC_GRACE, offline).await {
                    tracing::warn!(error = %e, "could not expire stale execs");
                }
            }
            () = shutdown.cancelled() => return,
        }
    }
}

/// For how many days the store keeps what: see the settings of these names.
#[derive(Clone, Copy)]
struct Keep {
    history: u32,
    output: Option<u32>,
    messages: Option<u32>,
}

impl Keep {
    fn of(c: &ControllerSection) -> Self {
        Self { history: c.keep_history_days, output: c.keep_output_days, messages: c.keep_messages_days }
    }
}

/// The store's upkeep, until `shutdown`. It works in small batches, so stopping between two of them
/// loses nothing: the next start goes on.
async fn prune_loop(store: Store, pictures: Pictures, keep: Keep, shutdown: CancellationToken) {
    let upkeep = async {
        let mut tick = tokio::time::interval(PRUNE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut optimized = tokio::time::Instant::now();
        loop {
            tick.tick().await;
            prune_once(&store, keep).await;
            pictures.sweep().await;
            if optimized.elapsed() >= OPTIMIZE_EVERY {
                optimized = tokio::time::Instant::now();
                if let Err(e) = store.optimize().await {
                    tracing::warn!(error = %e, "could not take the store's statistics");
                }
            }
        }
    };
    tokio::select! {
        () = upkeep => {}
        () = shutdown.cancelled() => {}
    }
}

async fn prune_once(store: &Store, keep: Keep) {
    let days_ago = |days: u32| now_ms() - i64::from(days) * 24 * 3_600_000;
    match store.prune(days_ago(keep.history)).await {
        Ok(p) => tracing::debug!(
            events = p.events,
            execs = p.execs,
            sessions = p.sessions,
            blocked = p.blocked,
            cards = p.cards,
            "pruned history"
        ),
        Err(e) => tracing::warn!(error = %e, "could not prune history"),
    }
    if let Some(days) = keep.output {
        match store.drop_outputs(days_ago(days)).await {
            Ok(outputs) if outputs > 0 => tracing::info!(outputs, days, "dropped old outputs"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not drop old outputs"),
        }
    }
    if let Some(days) = keep.messages {
        match store.drop_messages(days_ago(days)).await {
            Ok(messages) if messages > 0 => tracing::info!(messages, days, "dropped old messages"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not drop old messages"),
        }
    }
    match store.gate_cache_prune(now_ms(), GATE_CACHE_MAX_ENTRIES).await {
        Ok(entries) => tracing::debug!(entries, "pruned the gate cache"),
        Err(e) => tracing::warn!(error = %e, "could not prune the gate cache"),
    }
}

fn worker_router(hub: Arc<Hub>, repos: Arc<Repos>) -> Router {
    Router::new()
        .route(andaime_proto::CONTROL_PATH, any(control))
        .route("/v1/health", get(|| async { "ok" }))
        .route(&format!("{}/{{*path}}", andaime_proto::GIT_PATH), any(git_http))
        .route(&format!("{}/{{sha256}}", andaime_proto::RELEASE_PATH), get(release))
        .route(&format!("{}/{{*path}}", andaime_proto::SERVICE_PATH), any(service))
        .with_state(WorkerPort { hub, repos })
}

/// What the worker port's handlers share.
#[derive(Clone)]
struct WorkerPort {
    hub: Arc<Hub>,
    repos: Arc<Repos>,
}

/// Clones, fetches and pushes of the project repositories, for enrolled workers only.
async fn git_http(
    State(port): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    axum::extract::Path(path): axum::extract::Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let worker = match port.hub.worker_of(&peer).await {
        Ok(w) => w,
        Err(reason) => return (axum::http::StatusCode::FORBIDDEN, reason).into_response(),
    };
    let req = GitRequest { worker, peer, method, path: format!("/{path}"), query, headers, body };
    port.repos.http(req).await
}

/// The binary of a release, for the worker that is being updated to it.
async fn release(
    State(port): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    axum::extract::Path(sha256): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let worker = match port.hub.worker_of(&peer).await {
        Ok(w) => w,
        Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
    };
    match port.hub.release_for(&worker, &sha256).await {
        Ok(Some(binary)) => releases::send(&binary, &headers).await,
        Ok(None) => (StatusCode::FORBIDDEN, "this worker is not being updated to that release").into_response(),
        Err(e) => {
            tracing::warn!(%worker, error = %e, "could not look up a worker's update");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// A request to a service with a hidden key, from the relay of an enrolled worker.
async fn service(
    State(port): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let worker = match port.hub.worker_of(&peer).await {
        Ok(w) => w,
        Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
    };
    match port.hub.services() {
        Some(services) => services.answer(&worker, request).await,
        None => (StatusCode::NOT_FOUND, "this controller has no services").into_response(),
    }
}

/// The largest message a peer without a certificate may send: it can only enroll.
const ENROLL_MESSAGE_BYTES: usize = 64 << 10;

async fn control(
    State(WorkerPort { hub, .. }): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    Extension(hold): Extension<serve::Hold>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let max = if peer.cert_fingerprint.is_some() { andaime_proto::MAX_MESSAGE_BYTES } else { ENROLL_MESSAGE_BYTES };
    ws.max_message_size(max).max_frame_size(max).on_upgrade(move |socket| async move {
        hub.control(socket, peer).await;
        drop(hold);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_gives_the_controller_time_to_stop() {
        let unit = include_str!("../../../deploy/andaime-controller.service");
        let secs = unit.lines().find_map(|l| l.trim().strip_prefix("TimeoutStopSec=")).unwrap();
        let allowed = Duration::from_secs(secs.parse().unwrap());
        // The rest is for the store's last writes and its close.
        assert!(LONGEST_STOP + Duration::from_secs(10) <= allowed, "{LONGEST_STOP:?} does not fit in {allowed:?}");
    }

    /// Outputs are only dropped when the owner chose how long to keep them.
    #[tokio::test]
    async fn outputs_are_kept_unless_the_owner_chose_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let token =
            andaime_store::NewToken { id: "t", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
        store.create_token(token).await.unwrap();
        let worker = andaime_store::Enrollment {
            token_id: "t".into(),
            secret: "s".into(),
            name: "vm-1".into(),
            capabilities: serde_json::json!({}),
        };
        store.enroll_worker(worker, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
        let worker_id = store.list_workers().await.unwrap().remove(0).id;
        let call = andaime_store::NewExec {
            id: Some("call".into()),
            worker_id,
            tool: "read".into(),
            input: serde_json::json!({}),
            cwd: None,
            timeout_secs: 1,
            requested_by: "owner".into(),
        };
        store.create_exec(call).await.unwrap();
        assert!(store.finish_exec("call", &andaime_core::ToolOutput::error("no such file"), 1).await.unwrap());
        tokio::time::sleep(Duration::from_millis(5)).await;

        let output = async || store.exec("call").await.unwrap().unwrap().output;
        let keep = Keep { history: 30, output: None, messages: Some(0) };
        prune_once(&store, keep).await;
        assert!(output().await.is_some(), "the default keeps it, and the agents' messages are another choice");
        prune_once(&store, Keep { output: Some(0), messages: None, ..keep }).await;
        assert!(output().await.is_none());
    }

    #[test]
    fn fingerprints_print_as_browsers_show_them() {
        assert_eq!(colon_hex("ab12cd"), "AB:12:CD");
        assert_eq!(colon_hex(""), "");
    }

    #[test]
    fn the_owner_token_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let first = owner_token(dir.path()).unwrap();
        assert!(first.len() > 64);
        assert_eq!(owner_token(dir.path()).unwrap(), first);
    }
}
