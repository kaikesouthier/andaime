//! The controller's start: its parts one after the other, then both ports and the background tasks.

use crate::config::{Config, ControllerSection, Env, StoreSync, WebProxy};
use crate::git::{self, Repos};
use crate::hub::{self, Hub};
use crate::overview::OverviewSource;
use crate::pages::{self, Pages};
use crate::panel::{self, PanelState};
use crate::pictures::Pictures;
use crate::project::ProjectRegistry;
use crate::releases::Releases;
use crate::run::budget::{Budget, SystemClock};
use crate::run::model_hub::ModelHub;
use crate::serve::{self, ServeLimits};
use crate::services::Services;
use crate::upkeep::{Keep, desk_tidy_loop, offline_after, prune_loop, reap_loop};
use crate::worker_port::worker_router;
use crate::{Controller, ControllerError, PKI_DIR, owner_token};
use andaime_pki::{Ca, ServerIdentity};
use andaime_provider::Limiter;
use andaime_store::{Level, NewEvent, Store};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Opens the store, the CA and both listeners, and starts serving until `shutdown` fires.
///
/// # Errors
/// A file, the store, a port or a provider's limits failed; the error says which.
pub async fn start(config: Config, env: Env, shutdown: CancellationToken) -> Result<Controller, ControllerError> {
    andaime_pki::install_default_provider();
    let config = Arc::new(config);
    let own = Credentials::open(&config)?;
    let parts = Parts::open(config, env, shutdown, &own).await?;
    let c = &parts.config.controller;
    let ports = Ports::bind(c).await?;

    if !parts.config.wants_run() {
        tracing::info!("no run of its own: the configuration has no [roles] section or no project.goal");
    }
    parts.projects.start_wanted().await;
    match parts.projects.tidy_desk_cards().await {
        Ok(0) => {}
        Ok(cards) => tracing::info!(%cards, "took stale cards off the owner's desk"),
        Err(e) => tracing::warn!(error = %e, "could not take stale cards off the owner's desk"),
    }
    parts.hub.set_releases(Releases::new(&c.data_dir, &c.release_key));

    let (panel_addr, worker_addr) = (ports.panel_addr, ports.worker_addr);
    let pages = Pages::new(&parts.config, &parts.env);
    let mut tasks = ports.serve(&parts, parts.panel(&own, pages.clone()), &own.identity)?;
    tasks.extend(parts.background(pages));
    let run = parts.projects.run_ctx(&parts.config.project.name);
    record_the_start(&parts.store, panel_addr, worker_addr).await;
    log_the_ports(c.panel_tls, panel_addr, worker_addr, &own)?;
    Ok(Controller {
        panel_addr,
        worker_addr,
        panel_tls: c.panel_tls,
        data_dir: c.data_dir.clone(),
        owner_token: own.owner_token,
        ca_fingerprint: own.ca.fingerprint(),
        ca_pem: own.ca.cert_pem().to_owned(),
        store: parts.store,
        hub: parts.hub,
        repos: parts.repos,
        projects: parts.projects,
        run,
        tasks,
        shutdown: parts.shutdown,
        workers: parts.workers,
    })
}

/// What the controller is known by: its CA, the certificate both ports show, and the owner's token.
struct Credentials {
    ca: Arc<Ca>,
    identity: ServerIdentity,
    owner_token: String,
}

impl Credentials {
    /// Reads them from the data dir. The first start makes them.
    fn open(config: &Config) -> Result<Self, ControllerError> {
        let data_dir = &config.controller.data_dir;
        let pki_dir = data_dir.join(PKI_DIR);
        andaime_pki::create_private_dir(&pki_dir)?;
        let ca = Arc::new(Ca::load_or_create(&pki_dir)?);
        let identity = ca.load_or_issue_server_cert(&pki_dir, &config.cert_names())?;
        let owner_token = owner_token(data_dir)?;
        Ok(Self { ca, identity, owner_token })
    }
}

/// The controller's parts, as its ports and its background tasks share them.
struct Parts {
    config: Arc<Config>,
    env: Env,
    store: Store,
    repos: Arc<Repos>,
    hub: Arc<Hub>,
    limiters: Vec<Arc<Limiter>>,
    pictures: Pictures,
    services: Option<Arc<Services>>,
    overview: Arc<OverviewSource>,
    projects: Arc<ProjectRegistry>,
    shutdown: CancellationToken,
    /// The workers' own stop, not `shutdown`: see [`Controller::join`].
    workers: CancellationToken,
}

impl Parts {
    async fn open(
        config: Arc<Config>,
        env: Env,
        shutdown: CancellationToken,
        own: &Credentials,
    ) -> Result<Self, ControllerError> {
        let c = &config.controller;
        let store = open_store(c, &own.owner_token).await?;
        let limiters = limiters(&config)?;
        warn_of_missing_endpoints(&config, &env);
        let repos = open_repos(&config).await?;

        let heartbeat = Duration::from_secs(u64::from(c.heartbeat_secs));
        let workers = CancellationToken::new();
        let hub = Hub::new(store.clone(), Arc::clone(&own.ca), heartbeat, workers.clone());
        hub.set_web_proxy(WebProxy::new(&config.web, &env));
        let pictures = Pictures::new(&c.data_dir);
        hub.set_pictures(pictures.clone());
        let services = Services::open(&config, &env, store.clone()).await?;
        if let Some(services) = &services {
            hub.set_services(Arc::clone(services));
        }
        let overview =
            Arc::new(OverviewSource::new(Arc::clone(&config), store.clone(), Arc::clone(&hub), limiters.clone()));

        // What the provider accounts allow, once for every project's run.
        let budget = Budget::load(&config, &env, store.clone(), Arc::new(SystemClock)).await?;
        let models = ModelHub::new(&config, &env, &limiters, budget)?;
        let projects = Arc::new(ProjectRegistry::new(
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
        open_more_repos(&config, &projects, &repos).await;
        Ok(Self { config, env, store, repos, hub, limiters, pictures, services, overview, projects, shutdown, workers })
    }

    /// What the panel's handlers share.
    fn panel(&self, own: &Credentials, pages: Pages) -> PanelState {
        PanelState {
            store: self.store.clone(),
            hub: Arc::clone(&self.hub),
            overview: Arc::clone(&self.overview),
            repos: Arc::clone(&self.repos),
            owner_token: Arc::from(own.owner_token.as_str()),
            ca_fingerprint: Arc::from(own.ca.fingerprint()),
            secure_cookie: true,
            login_gate: Arc::default(),
            live_every: Duration::from_secs(2),
            shutdown: self.shutdown.clone(),
            projects: Arc::clone(&self.projects),
            pages,
        }
    }

    /// Starts what goes on beside the ports, until the controller stops.
    fn background(&self, pages: Pages) -> Vec<JoinHandle<()>> {
        let (hub, stop) = (&self.hub, &self.shutdown);
        let keep = Keep::of(&self.config.controller);
        let budget = Arc::clone(self.projects.model_hub().budget());
        let mut tasks = vec![
            tokio::spawn(reap_loop(Arc::clone(hub), offline_after(&self.config), stop.clone())),
            tokio::spawn(desk_tidy_loop(self.store.clone(), stop.clone())),
            tokio::spawn(prune_loop(self.store.clone(), self.pictures.clone(), keep, stop.clone())),
            tokio::spawn(pages::sample_loop(pages, self.limiters.clone(), stop.clone())),
            tokio::spawn(hub::doctor_loop(Arc::clone(hub), stop.clone())),
            tokio::spawn(hub::leftovers_loop(Arc::clone(hub), stop.clone())),
            tokio::spawn(hub::gone_loop(Arc::clone(hub), stop.clone())),
            tokio::spawn(budget.balance_loop(stop.clone())),
            tokio::spawn({
                let projects = Arc::clone(&self.projects);
                async move { projects.forget_loop().await }
            }),
        ];
        if let Some(services) = self.services.clone() {
            // Until the workers' stop: the runs' last calls end while they wind down.
            tasks.push(tokio::spawn(Arc::clone(&services).tend(Arc::clone(hub), self.workers.clone())));
            let stop = self.workers.clone();
            tasks.push(tokio::spawn(async move { services.reading().tend(stop).await }));
        }
        tasks
    }
}

async fn open_store(c: &ControllerSection, owner_token: &str) -> Result<Store, ControllerError> {
    let sync = match c.store_sync {
        StoreSync::Full => andaime_store::Durability::Full,
        StoreSync::Normal => andaime_store::Durability::Normal,
    };
    let store = Store::open_with_durability(&c.data_dir.join("andaime.db"), sync).await?;
    store.mark_all_workers_offline().await?;
    if let Err(e) = store.set_meta("owner.token_hash", &andaime_store::hash_secret(owner_token)).await {
        tracing::warn!(error = %e, "could not record the owner token hash");
    }
    tracing::info!(data_dir = %c.data_dir.display(), "store open");
    Ok(store)
}

/// One limiter per provider account (legacy), or per key / billing account for explicit key
/// pools: the names match the [`ModelHub`]'s limiter names.
fn limiters(config: &Config) -> Result<Vec<Arc<Limiter>>, ControllerError> {
    let mut limiters = Vec::new();
    for (name, limits) in config.limiter_specs() {
        let limiter = Limiter::new(name.clone(), limits)
            .map_err(|e| ControllerError::Limits { account: name.clone(), message: e.to_string() })?;
        limiters.push(limiter);
    }
    Ok(limiters)
}

fn warn_of_missing_endpoints(config: &Config, env: &Env) {
    for (id, p) in &config.providers {
        if p.keys.is_empty() {
            if p.base_url(env).is_none() {
                tracing::warn!(provider = %id, "the provider has no endpoint yet: its base_url_env variable is unset");
            }
        } else {
            for key in p.resolved_keys(id) {
                if key.enabled && key.base_url(env).is_none() {
                    tracing::warn!(provider = %id, key = %key.id, "the provider key has no endpoint yet: its base_url_env variable is unset");
                }
            }
        }
    }
}

/// The repositories, with that of the settings' own project.
async fn open_repos(config: &Config) -> Result<Arc<Repos>, ControllerError> {
    let repos = Arc::new(Repos::new(&config.controller.data_dir)?);
    if config.names_no_project {
        // All projects are made in the panel.
    } else if git::valid_project(&config.project.name) {
        repos.init(&config.project.name).await?;
    } else {
        tracing::warn!(project = %config.project.name, "the project name cannot name a repository; git hosting is off");
    }
    Ok(repos)
}

/// The repositories of all other projects. One that fails keeps nobody else from starting.
async fn open_more_repos(config: &Config, projects: &ProjectRegistry, repos: &Repos) {
    for id in projects.ids() {
        if id != config.project.name
            && projects.project_config(&id).is_some()
            && git::valid_project(&id)
            && let Err(e) = repos.init(&id).await
        {
            tracing::warn!(project = %id, error = %e, "could not initialize a project's repository");
        }
    }
}

/// Both ports, open but not served yet.
struct Ports {
    panel: TcpListener,
    workers: TcpListener,
    panel_addr: SocketAddr,
    worker_addr: SocketAddr,
}

impl Ports {
    async fn bind(c: &ControllerSection) -> Result<Self, ControllerError> {
        let bind = |what, addr| async move {
            TcpListener::bind(addr).await.map_err(|source| ControllerError::Listen { what, addr, source })
        };
        let panel = bind("panel", c.panel_listen).await?;
        let workers = bind("workers", c.worker_listen).await?;
        let local = |l: &TcpListener, what, addr| {
            l.local_addr().map_err(|source| ControllerError::Listen { what, addr, source })
        };
        let panel_addr = local(&panel, "panel", c.panel_listen)?;
        let worker_addr = local(&workers, "workers", c.worker_listen)?;
        Ok(Self { panel, workers, panel_addr, worker_addr })
    }

    /// Serves the panel until the controller's stop, and the workers until theirs.
    fn serve(
        self,
        parts: &Parts,
        panel: PanelState,
        identity: &ServerIdentity,
    ) -> Result<Vec<JoinHandle<()>>, ControllerError> {
        let panel_tls = if parts.config.controller.panel_tls { Some(identity.panel_config()?) } else { None };
        let worker_tls = identity.worker_listener_config()?;
        let limits = ServeLimits::default();
        let panel_limits = ServeLimits { anonymous: Some(serve::AnonymousLimits::PANEL_PORT), ..limits };
        let worker_limits = ServeLimits { anonymous: Some(serve::AnonymousLimits::WORKER_PORT), ..limits };
        let panel_stop = parts.shutdown.clone();
        let panel = serve::serve(self.panel, panel_tls, panel::router(panel), panel_limits, panel_stop);
        let router = worker_router(Arc::clone(&parts.hub), Arc::clone(&parts.repos));
        let workers = serve::serve(self.workers, Some(worker_tls), router, worker_limits, parts.workers.clone());
        Ok(vec![tokio::spawn(panel), tokio::spawn(workers)])
    }
}

async fn record_the_start(store: &Store, panel_addr: SocketAddr, worker_addr: SocketAddr) {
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
}

fn log_the_ports(
    panel_tls: bool,
    panel_addr: SocketAddr,
    worker_addr: SocketAddr,
    own: &Credentials,
) -> Result<(), ControllerError> {
    if panel_tls {
        // What a browser shows as the certificate's SHA-256 fingerprint, to check on first visit.
        let panel_cert = andaime_pki::cert_der_from_pem(&own.identity.cert_pem)?;
        let sha256 = colon_hex(&andaime_pki::fingerprint(panel_cert.as_ref()));
        tracing::info!(%panel_addr, cert_sha256 = %sha256, "panel serving HTTPS");
    } else if panel_addr.ip().is_loopback() {
        tracing::info!(%panel_addr, "panel serving plain HTTP on loopback only");
    } else {
        tracing::warn!(%panel_addr, "panel serving plain HTTP: put it behind a TLS proxy, or bind it to loopback");
    }
    tracing::info!(%worker_addr, ca_sha256 = %own.ca.fingerprint(), "worker port listening (mutual TLS)");
    Ok(())
}

/// `ab12…` as `AB:12:…`, the way browsers print fingerprints.
pub(super) fn colon_hex(hex: &str) -> String {
    let upper: Vec<char> = hex.to_ascii_uppercase().chars().collect();
    upper.chunks(2).map(|pair| pair.iter().collect::<String>()).collect::<Vec<_>>().join(":")
}
