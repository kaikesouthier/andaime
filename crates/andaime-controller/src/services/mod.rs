//! Services with a hidden key: agents and the tests they write use a real service, and only the
//! controller knows its key.
//!
//! The owner names a service in `[services.<name>]`. A call that runs a command of a
//! project that has some gets, when it is sent, a token of its own and the names of the variables
//! that hold the services' addresses ([`Services::access`]). The worker's relay hands what arrives at such an
//! address to the worker port, and [`Services::answer`] is the go-between there: it holds the
//! request against the call, the project and the rules, adds the key, and passes the answer back
//! without it. A place ([`places`]) is a part of a service that only one call may use at a time.

mod allow;
mod counts;
mod forward;
mod headers;
mod key;
mod places;
mod settings;
#[cfg(test)]
mod tests;
mod token;
mod told;

pub use counts::ServiceUse;
pub(crate) use settings::validate;
pub use settings::{ReleaseSection, ServiceSection};
pub use token::SERVICES_KEY_FILE;

use crate::config::{Config, ConfigError, Env};
use crate::reading::{How, PAGES, PAGES_ENV, Reading};
use andaime_pki::PkiError;
use andaime_proto::{Network, ServiceAccess, ServiceVar};
use andaime_store::{ExecRow, Store, StoreError};
use counts::Counts;
use forward::Client;
use places::Places;
use settings::Service;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Why the services could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum ServicesError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Pki(#[from] PkiError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("services.{service}: {problem}")]
    Client { service: String, problem: String },
}

/// The tools that run a command of the caller's: the commands, the tests, and the server of the
/// project whose pages `look` shows.
const COMMANDS: &[&str] = &["shell", "test", "look"];

/// How long things may take. Tests take less.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// To reach a service, its TLS handshake included.
    pub connect: Duration,
    /// Until its answer begins, from the last piece of the request's body on.
    pub answer: Duration,
    /// Between two pieces of an answer.
    pub idle: Duration,
    /// How long a caller waits for a place before it is told to come back.
    pub place: Duration,
    /// How long a request waits while as many as may are on their way.
    pub turn: Duration,
    /// How long a worker may be away before the places of its calls are taken back.
    pub away: Duration,
    /// Before a release that failed is tried again; it doubles each time, up to the second.
    pub retry: (Duration, Duration),
    /// How often calls that ended unnoticed are looked for.
    pub look: Duration,
}

impl Default for Times {
    fn default() -> Self {
        let secs = Duration::from_secs;
        Self {
            connect: secs(10),
            answer: secs(120),
            idle: secs(60),
            place: secs(60),
            turn: secs(20),
            // A worker with too much to do is silent for up to `COMES_BACK`, and its calls go on.
            away: secs(300),
            retry: (secs(10), secs(600)),
            look: secs(5),
        }
    }
}

/// A service and what is needed to pass requests on to it.
struct Ready {
    service: Service,
    client: Client,
    places: Places,
}

/// Every service of the configuration. One per controller.
pub struct Services {
    store: Store,
    env: Env,
    data_dir: PathBuf,
    times: Times,
    tokens: token::Tokens,
    ready: BTreeMap<String, Ready>,
    /// What reads the web for projects that do it under a limit: a call reaches it as it does a service.
    reading: Reading,
    counts: Counts,
    flights: forward::Flights,
    /// The project of each run seen: it never changes.
    projects: Mutex<HashMap<i64, String>>,
    /// Workers already named in the log as too old to relay.
    old_workers: Mutex<HashSet<String>>,
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Services").field("names", &self.ready.keys()).finish_non_exhaustive()
    }
}

impl Services {
    /// The services of `config`, or `None` if it names none and no `[reading]` either. Problems that may pass, such as a key
    /// that is not there yet, are only logged: the service answers with them until they are gone.
    ///
    /// # Errors
    /// The configuration is wrong, or the store or the data dir failed.
    pub async fn open(config: &Config, env: &Env, store: Store) -> Result<Option<Arc<Self>>, ServicesError> {
        Self::open_with(config, env, store, Times::default()).await
    }

    /// As [`Services::open`], with other times.
    ///
    /// # Errors
    /// As [`Services::open`].
    pub async fn open_with(
        config: &Config,
        env: &Env,
        store: Store,
        times: Times,
    ) -> Result<Option<Arc<Self>>, ServicesError> {
        Self::open_reading(config, env, store, times, &How::default()).await
    }

    /// As [`Services::open_with`], with other ways to read the web.
    ///
    /// # Errors
    /// As [`Services::open`].
    pub(crate) async fn open_reading(
        config: &Config,
        env: &Env,
        store: Store,
        times: Times,
        how: &How,
    ) -> Result<Option<Arc<Self>>, ServicesError> {
        let services = settings::checked(&config.services)?;
        let reading = Reading::open(config, &store, how).await?;
        if services.is_empty() && reading.is_empty() {
            return Ok(None);
        }
        let data_dir = config.controller.data_dir.clone();
        let mut ready = BTreeMap::new();
        let mut counts = Counts::default();
        for (name, service) in services {
            if let Err(problem) = service.key.read(env).await {
                tracing::warn!(service = %name, %problem, "a service has no key yet");
            }
            let local = service.url.host().is_some_and(|h| match h {
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
                url::Host::Domain(d) => d == "localhost",
            });
            if service.url.scheme() == "http" && !local {
                tracing::warn!(service = %name, "a service is asked over plain http: anyone on the way can read its key");
            }
            let client = Client::new(&service, &times)
                .map_err(|problem| ServicesError::Client { service: name.clone(), problem })?;
            let places = Places::load(&store, &service).await?;
            counts.load(&store, &name).await?;
            ready.insert(name, Ready { service, client, places });
        }
        let services = Self {
            tokens: token::Tokens::open(&data_dir)?,
            store,
            env: env.clone(),
            data_dir,
            times,
            ready,
            reading,
            counts,
            flights: forward::Flights::default(),
            projects: Mutex::default(),
            old_workers: Mutex::default(),
        };
        services.clear_header_files().await;
        Ok(Some(Arc::new(services)))
    }

    /// What reads the web for projects that do it under a limit.
    #[must_use]
    pub(crate) fn reading(&self) -> &Reading {
        &self.reading
    }

    /// The projects the configuration names for a service that `known` does not have.
    pub(crate) fn warn_unknown_projects(&self, known: &[String]) {
        for ready in self.ready.values() {
            for project in ready.service.projects.iter().filter(|p| !known.contains(p)) {
                let service = &ready.service.name;
                tracing::warn!(%service, %project, "a service is for a project that does not exist (yet)");
            }
        }
    }

    /// The variables of `project` that give a place of its own to whoever asks: whole machines, mostly.
    pub(crate) fn with_places(&self, project: &str) -> Vec<String> {
        self.of(project).filter(|r| !r.service.places.is_empty()).map(|r| r.service.env.clone()).collect()
    }

    /// The workers from which the places of `project` can be used, where not all are.
    pub(crate) fn place_workers(&self, project: &str) -> Option<BTreeSet<String>> {
        let limited = self.of(project).map(|r| &r.service.workers).filter(|workers| !workers.is_empty());
        limited.cloned().reduce(|a, b| a.intersection(&b).cloned().collect())
    }

    /// The services of `project`.
    fn of<'s>(&'s self, project: &'s str) -> impl Iterator<Item = &'s Ready> {
        self.ready.values().filter(move |r| r.service.projects.contains(project))
    }

    /// What the call `row` gets to use, if it runs a command of a project that has services, on a
    /// worker that can relay (`relays`). Made anew each time it is sent, and kept nowhere.
    pub(crate) async fn access(&self, row: &ExecRow, relays: bool) -> Option<Box<ServiceAccess>> {
        // A sandbox without a network reaches no relay either.
        let offline = row.sandbox.as_ref().is_some_and(|s| matches!(s.network, Network::Disabled | Network::Sealed));
        if offline || !COMMANDS.contains(&row.tool.as_str()) {
            return None;
        }
        let project = self.project_of(&row.id).await?;
        let pages = self.reading.of(&project).map(|_| ServiceVar { env: PAGES_ENV.into(), service: PAGES.into() });
        let vars: Vec<ServiceVar> = self
            .of(&project)
            .map(|r| ServiceVar { env: r.service.env.clone(), service: r.service.name.clone() })
            .chain(pages)
            .collect();
        if vars.is_empty() {
            return None;
        }
        if !relays {
            let first = self.old_workers.lock().unwrap_or_else(PoisonError::into_inner).insert(row.worker_id.clone());
            if first {
                tracing::warn!(
                    worker = %row.worker_id, %project,
                    "the worker is too old to relay services: its calls run without their addresses until it is updated"
                );
            }
            return None;
        }
        Some(Box::new(ServiceAccess { token: self.tokens.of(&row.id), vars }))
    }

    /// The project a call is of; `None` for the owner's own calls.
    async fn project_of(&self, exec_id: &str) -> Option<String> {
        let read = async {
            let Some(run) = self.store.run_of_exec(exec_id).await? else { return Ok(None) };
            if let Some(project) = self.projects.lock().unwrap_or_else(PoisonError::into_inner).get(&run) {
                return Ok(Some(project.clone()));
            }
            let Some(row) = self.store.run_by_id(run).await? else { return Ok(None) };
            self.projects.lock().unwrap_or_else(PoisonError::into_inner).insert(run, row.project.clone());
            Ok::<_, StoreError>(Some(row.project))
        };
        read.await.unwrap_or_else(|e| {
            tracing::warn!(exec = %exec_id, error = %e, "could not read whose a call is; it gets no services");
            None
        })
    }
}
