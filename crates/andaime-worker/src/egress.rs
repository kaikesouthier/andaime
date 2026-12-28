//! The egress proxy: what an agent on the `proxy` network may reach.
//!
//! - **The container has no network** (`--network none`: only loopback, no DNS). Its one way
//!   out is a Unix socket the worker serves for that agent alone, in [`EGRESS_DIR`] of the
//!   worker's data directory, which the container mounts read-only at [`CONTAINER_DIR`]. A relay
//!   in the container (`socat`, the container's own process, as `nobody`) listens on
//!   [`RELAY_HOST`]:[`RELAY_PORT`] and passes each connection to the socket; `HTTP_PROXY` and `HTTPS_PROXY`
//!   point there.
//! - **The proxy** ([`proxy`]) speaks HTTP `CONNECT` (tunnels, for HTTPS: never opened) and
//!   plain HTTP forwarding, and passes a request on only when the agent's [`EgressProfile`]
//!   allows its host and port, one request per connection for plain HTTP. Names are resolved by
//!   the worker, after the check, and must lead to globally reachable addresses that are not
//!   the worker's own: a container cannot look up or reach anything else.
//! - **Bounded:** connections per agent and in all, the request head's size and field count,
//!   and how long a head, a connection and an idle tunnel may take ([`EgressLimits`]).
//! - **Counted:** requests allowed and blocked, per agent (and per call: [`Egress::begin_call`])
//!   and in all ([`Egress::totals`]), which the worker reports to the controller.
//! - **Services with a hidden key** ([`crate::services`]) are reached through the same socket: a
//!   request to the relay's own address goes to the worker's relay, whatever the profile says.
//! - **The profile can change** while the container runs: the next connection uses the new one.

mod proxy;

pub use proxy::{Resolve, SystemResolver};

use crate::services::Relay;
use andaime_proto::{EgressProfile, EgressTotals, EgressUse, MAX_BLOCKED_HOSTS};
use proxy::{Ctx, Policy, Refusal};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// The folder in the worker's data directory that holds one folder per agent on the `proxy`
/// network, with the socket of its proxy.
pub const EGRESS_DIR: &str = "egress";
/// The socket's name in an agent's folder.
pub const SOCKET: &str = "proxy.sock";
/// Refusals of one agent's connections past its limit being answered at once; past these,
/// such connections are closed unanswered.
const REFUSING: usize = 8;
/// Where a container mounts its agent's folder of [`EGRESS_DIR`].
pub const CONTAINER_DIR: &str = "/run/andaime-egress";
/// Where the relay in the container listens (with [`RELAY_PORT`]): what `HTTP_PROXY` names.
pub const RELAY_HOST: &str = "127.0.0.1";
pub const RELAY_PORT: u16 = 3128;

/// How much the proxy allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressLimits {
    /// The longest request head, in bytes; longer ones are answered 431.
    pub max_head_bytes: usize,
    /// The most header fields of a request; more are answered 431.
    pub max_headers: usize,
    /// How long a client has to send its request head; then 408.
    pub head_timeout: Duration,
    /// How long resolving and connecting to a host may take; then 504.
    pub connect_timeout: Duration,
    /// A connection on which nothing moved for this long is closed.
    pub idle_timeout: Duration,
    /// Open connections of one agent; more are answered 503.
    pub per_agent: usize,
    /// Open connections in all; more are answered 503.
    pub total: usize,
}

impl Default for EgressLimits {
    fn default() -> Self {
        Self {
            max_head_bytes: 16 * 1024,
            max_headers: 100,
            head_timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(300),
            per_agent: 32,
            total: 512,
        }
    }
}

/// Why an agent's proxy cannot be served.
#[derive(Debug, thiserror::Error)]
pub enum EgressError {
    #[error("the egress profile is not valid: {0}")]
    Profile(#[from] andaime_proto::SandboxError),
    #[error("the egress proxy needs Unix sockets, which this system does not have")]
    Unsupported,
    #[error("the egress proxy is closed")]
    Closed,
    #[error("cannot serve the egress proxy at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Requests in all, since the worker started.
#[derive(Debug, Default)]
pub(crate) struct Totals {
    pub(crate) allowed: AtomicU64,
    pub(crate) blocked: AtomicU64,
}

/// One agent's requests: in all, and during the call in progress.
#[derive(Debug, Default)]
pub(crate) struct Usage {
    allowed: AtomicU64,
    blocked: AtomicU64,
    /// `Some` while a call is in progress.
    call: Mutex<Option<CallUse>>,
}

#[derive(Debug, Default)]
struct CallUse {
    allowed: u64,
    blocked: u64,
    hosts: Vec<String>,
}

impl Usage {
    fn call(&self) -> MutexGuard<'_, Option<CallUse>> {
        self.call.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn allowed(&self) {
        self.allowed.fetch_add(1, Ordering::Relaxed);
        if let Some(call) = self.call().as_mut() {
            call.allowed = call.allowed.saturating_add(1);
        }
    }

    pub(crate) fn blocked(&self, dest: &str) {
        self.blocked.fetch_add(1, Ordering::Relaxed);
        if let Some(call) = self.call().as_mut() {
            call.blocked = call.blocked.saturating_add(1);
            if call.hosts.len() < MAX_BLOCKED_HOSTS && !call.hosts.iter().any(|h| h == dest) {
                call.hosts.push(dest.to_owned());
            }
        }
    }
}

/// One agent's proxy.
#[derive(Debug)]
struct Served {
    /// The profile in force, replaced when a new one comes.
    policy: Arc<RwLock<Arc<Policy>>>,
    usage: Arc<Usage>,
    /// Its open connections.
    slots: Arc<Semaphore>,
    /// Ends its listener and connections.
    cancel: CancellationToken,
    dir: PathBuf,
}

impl Served {
    fn policy(&self) -> Arc<Policy> {
        Arc::clone(&self.policy.read().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The worker's egress proxy: one listener per agent on the `proxy` network.
#[derive(Debug)]
pub struct Egress {
    /// [`EGRESS_DIR`] in the data directory.
    root: PathBuf,
    limits: EgressLimits,
    resolver: Arc<dyn Resolve>,
    /// Whether a name may lead to a private address (tests only).
    private_names: bool,
    /// The worker's own addresses, read at start: a name never leads to them.
    own: Arc<HashSet<IpAddr>>,
    totals: Arc<Totals>,
    /// Open connections in all.
    slots: Arc<Semaphore>,
    agents: Mutex<HashMap<String, Served>>,
    /// Agents with a call in progress ([`Egress::begin_call`]), whose proxy may start during it.
    calls: Mutex<HashSet<String>>,
    /// Takes the requests to services with a hidden key, which no profile is about.
    relay: OnceLock<Arc<Relay>>,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl Egress {
    /// A proxy keeping its sockets in `data_dir`, resolving names with the system's resolver.
    #[must_use]
    pub fn new(data_dir: &Path, limits: EgressLimits) -> Self {
        Self::with_resolver(data_dir, limits, Arc::new(SystemResolver))
    }

    /// A proxy resolving names with `resolver`.
    #[must_use]
    pub fn with_resolver(data_dir: &Path, limits: EgressLimits, resolver: Arc<dyn Resolve>) -> Self {
        Self {
            root: data_dir.join(EGRESS_DIR),
            limits,
            resolver,
            private_names: false,
            own: Arc::new(own_addresses()),
            totals: Arc::default(),
            slots: Arc::new(Semaphore::new(limits.total)),
            agents: Mutex::default(),
            calls: Mutex::default(),
            relay: OnceLock::new(),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }
    }

    /// Lets allowed names lead to private addresses, such as the test's own servers.
    #[must_use]
    pub fn allowing_private_names(mut self) -> Self {
        self.private_names = true;
        self
    }

    /// Hands requests to services with a hidden key to `relay`: its sandboxes have no other way
    /// there. Called once, before a proxy is served.
    pub(crate) fn relay_with(&self, relay: Arc<Relay>) {
        let _ = self.relay.set(relay);
    }

    fn agents(&self) -> MutexGuard<'_, HashMap<String, Served>> {
        self.agents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn calls(&self) -> MutexGuard<'_, HashSet<String>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new agent's proxy, counting for the call in progress if there is one.
    fn served(&self, agent: &str, policy: Arc<Policy>) -> Served {
        let usage = Usage::default();
        if self.calls().contains(agent) {
            *usage.call() = Some(CallUse::default());
        }
        Served {
            policy: Arc::new(RwLock::new(policy)),
            usage: Arc::new(usage),
            slots: Arc::new(Semaphore::new(self.limits.per_agent)),
            cancel: self.cancel.child_token(),
            dir: self.dir_of(agent),
        }
    }

    /// The folder of `agent` in [`EGRESS_DIR`]: named after a hash of the agent, so its socket's
    /// path stays short (a Unix socket's path has at most 107 bytes) and the same across
    /// restarts (a running container keeps the folder it mounted).
    #[must_use]
    pub fn dir_of(&self, agent: &str) -> PathBuf {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(agent.as_bytes());
        let name: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        self.root.join(name)
    }

    /// Serves `agent`'s proxy with `profile`, or switches a served one to it. Returns the folder
    /// to mount at [`CONTAINER_DIR`].
    ///
    /// # Errors
    /// The profile is not valid, the system has no Unix sockets, or the socket cannot be made.
    pub fn serve(&self, agent: &str, profile: &EgressProfile) -> Result<PathBuf, EgressError> {
        let policy = Arc::new(Policy { profile: profile.name.clone(), allow: profile.allowlist()? });
        if self.cancel.is_cancelled() {
            return Err(EgressError::Closed);
        }
        let mut agents = self.agents();
        if let Some(served) = agents.get(agent) {
            *served.policy.write().unwrap_or_else(PoisonError::into_inner) = policy;
            return Ok(served.dir.clone());
        }
        let served = self.served(agent, policy);
        let dir = served.dir.clone();
        let listener = listen(&dir)?;
        self.tasks.spawn(accept_loop(listener, self.conn(agent, &served), self.tasks.clone()));
        agents.insert(agent.to_owned(), served);
        tracing::info!(agent, profile = %profile.name, "serving the egress proxy");
        Ok(dir)
    }

    /// What a connection of `agent` needs.
    fn conn(&self, agent: &str, served: &Served) -> Conn {
        Conn {
            agent: agent.to_owned(),
            policy: Arc::clone(&served.policy),
            usage: Arc::clone(&served.usage),
            totals: Arc::clone(&self.totals),
            limits: self.limits,
            resolver: Arc::clone(&self.resolver),
            private_names: self.private_names,
            own: Arc::clone(&self.own),
            relay: self.relay.get().cloned(),
            agent_slots: Arc::clone(&served.slots),
            all_slots: Arc::clone(&self.slots),
            refusing: Arc::new(Semaphore::new(REFUSING)),
            cancel: served.cancel.clone(),
        }
    }

    /// Stops `agent`'s proxy, if it has one, and removes its folder: its connections end.
    pub fn stop(&self, agent: &str) {
        let served = self.agents().remove(agent);
        if let Some(served) = served {
            served.cancel.cancel();
            match std::fs::remove_dir_all(&served.dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    tracing::warn!(agent, error = %e, "could not remove the egress proxy's folder");
                }
                _ => {}
            }
            tracing::info!(agent, "stopped the egress proxy");
        }
    }

    /// The profile `agent`'s proxy applies, if it has one.
    #[must_use]
    pub fn profile_of(&self, agent: &str) -> Option<String> {
        self.agents().get(agent).map(|s| s.policy().profile.clone())
    }

    /// Starts counting `agent`'s requests for a call, which [`Egress::end_call`] returns; also
    /// when its proxy starts during the call.
    pub fn begin_call(&self, agent: &str) {
        self.calls().insert(agent.to_owned());
        if let Some(served) = self.agents().get(agent) {
            *served.usage.call() = Some(CallUse::default());
        }
    }

    /// `agent`'s requests since [`Egress::begin_call`]; `None` when it has no proxy.
    #[must_use]
    pub fn end_call(&self, agent: &str) -> Option<EgressUse> {
        self.calls().remove(agent);
        let agents = self.agents();
        let served = agents.get(agent)?;
        let call = served.usage.call().take().unwrap_or_default();
        Some(EgressUse {
            profile: served.policy().profile.clone(),
            allowed: call.allowed,
            blocked: call.blocked,
            blocked_hosts: call.hosts,
        })
    }

    /// `agent`'s requests since its proxy started: allowed and blocked.
    #[must_use]
    pub fn usage_of(&self, agent: &str) -> Option<EgressTotals> {
        self.agents().get(agent).map(|s| EgressTotals {
            allowed: s.usage.allowed.load(Ordering::Relaxed),
            blocked: s.usage.blocked.load(Ordering::Relaxed),
        })
    }

    /// Requests since the worker started.
    #[must_use]
    pub fn totals(&self) -> EgressTotals {
        EgressTotals {
            allowed: self.totals.allowed.load(Ordering::Relaxed),
            blocked: self.totals.blocked.load(Ordering::Relaxed),
        }
    }

    /// Stops every proxy and waits for their connections to end. Folders stay (running
    /// containers may still have them mounted) until the next start removes them
    /// ([`Egress::remove_stale_dirs`]).
    pub async fn close(&self) {
        self.cancel.cancel();
        let dirs: Vec<PathBuf> = self.agents().drain().map(|(_, s)| s.dir).collect();
        for dir in dirs {
            let _ = std::fs::remove_file(dir.join(SOCKET));
        }
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Removes every agent's folder in [`EGRESS_DIR`]: for when the worker starts, before it
    /// serves any proxy, once the containers that mounted them are gone.
    pub fn remove_stale_dirs(&self) {
        match std::fs::remove_dir_all(&self.root) {
            Ok(()) => tracing::info!(dir = %self.root.display(), "removed the egress folders of an earlier run"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(dir = %self.root.display(), error = %e, "could not remove old egress folders"),
        }
    }

    /// Serves `agent` on `listener` (tests: a TCP listener on any system).
    #[cfg(test)]
    fn serve_on<L: Accept>(&self, agent: &str, profile: &EgressProfile, listener: L) -> Result<(), EgressError> {
        let policy = Arc::new(Policy { profile: profile.name.clone(), allow: profile.allowlist()? });
        let served = self.served(agent, policy);
        self.tasks.spawn(accept_loop(listener, self.conn(agent, &served), self.tasks.clone()));
        self.agents().insert(agent.to_owned(), served);
        Ok(())
    }
}

/// The worker's own addresses, which a name the profile allows may never lead to: public or
/// not, they reach the worker's own services. Read once, when the worker starts, from the
/// kernel's tables (Linux: sandboxes run nowhere else).
fn own_addresses() -> HashSet<IpAddr> {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let mut own = local_v4(&read("/proc/net/fib_trie"));
    own.extend(local_v6(&read("/proc/net/if_inet6")));
    own
}

/// The addresses `/proc/net/fib_trie` lists as this host's own: a `|-- <address>` line
/// followed by a `/32 host LOCAL` one.
fn local_v4(fib_trie: &str) -> HashSet<IpAddr> {
    let mut own = HashSet::new();
    let mut last = None;
    for line in fib_trie.lines().map(str::trim) {
        if let Some(ip) = line.strip_prefix("|-- ") {
            last = ip.trim().parse::<std::net::Ipv4Addr>().ok();
        } else if line.starts_with("/32 host LOCAL")
            && let Some(ip) = last
        {
            own.insert(IpAddr::V4(ip));
        }
    }
    own
}

/// The addresses in `/proc/net/if_inet6`: the first field of each line, 32 hex digits.
fn local_v6(if_inet6: &str) -> HashSet<IpAddr> {
    if_inet6
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|hex| hex.len() == 32)
        .filter_map(|hex| u128::from_str_radix(hex, 16).ok())
        .map(|bits| andaime_proto::canonical_ip(IpAddr::V6(std::net::Ipv6Addr::from(bits))))
        .collect()
}

/// A listener the proxy accepts clients on.
pub(crate) trait Accept: Send + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    fn accept(&mut self) -> impl Future<Output = std::io::Result<Self::Stream>> + Send;
}

#[cfg(unix)]
impl Accept for tokio::net::UnixListener {
    type Stream = tokio::net::UnixStream;

    async fn accept(&mut self) -> std::io::Result<Self::Stream> {
        tokio::net::UnixListener::accept(self).await.map(|(s, _)| s)
    }
}

#[cfg(test)]
impl Accept for tokio::net::TcpListener {
    type Stream = tokio::net::TcpStream;

    async fn accept(&mut self) -> std::io::Result<Self::Stream> {
        tokio::net::TcpListener::accept(self).await.map(|(s, _)| s)
    }
}

/// Makes `dir` and listens on its [`SOCKET`], which any user that can reach the folder may use:
/// the data directory keeps the host's other users out, and a container reaches only its own.
#[cfg(unix)]
fn listen(dir: &Path) -> Result<tokio::net::UnixListener, EgressError> {
    use std::os::unix::fs::PermissionsExt as _;
    let failed = |path: &Path| {
        let path = path.to_path_buf();
        move |source| EgressError::Io { path, source }
    };
    std::fs::create_dir_all(dir).map_err(failed(dir))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).map_err(failed(dir))?;
    let socket = dir.join(SOCKET);
    // One left by a worker before this one.
    match std::fs::remove_file(&socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(&socket)(e)),
        _ => {}
    }
    let listener = tokio::net::UnixListener::bind(&socket).map_err(failed(&socket))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).map_err(failed(&socket))?;
    Ok(listener)
}

#[cfg(not(unix))]
fn listen(_dir: &Path) -> Result<NoListener, EgressError> {
    Err(EgressError::Unsupported)
}

/// Stands in for a Unix listener where there is none: [`listen`] never returns one.
#[cfg(not(unix))]
struct NoListener;

#[cfg(not(unix))]
impl Accept for NoListener {
    type Stream = tokio::io::DuplexStream;

    async fn accept(&mut self) -> std::io::Result<Self::Stream> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Everything a connection of one agent needs.
#[derive(Debug)]
struct Conn {
    agent: String,
    policy: Arc<RwLock<Arc<Policy>>>,
    usage: Arc<Usage>,
    totals: Arc<Totals>,
    limits: EgressLimits,
    resolver: Arc<dyn Resolve>,
    private_names: bool,
    own: Arc<HashSet<IpAddr>>,
    relay: Option<Arc<Relay>>,
    agent_slots: Arc<Semaphore>,
    all_slots: Arc<Semaphore>,
    /// Refusals being answered.
    refusing: Arc<Semaphore>,
    cancel: CancellationToken,
}

impl Conn {
    fn ctx(&self) -> Ctx {
        Ctx {
            agent: self.agent.clone(),
            policy: Arc::clone(&self.policy.read().unwrap_or_else(PoisonError::into_inner)),
            usage: Arc::clone(&self.usage),
            totals: Arc::clone(&self.totals),
            limits: self.limits,
            resolver: Arc::clone(&self.resolver),
            private_names: self.private_names,
            own: Arc::clone(&self.own),
            relay: self.relay.clone(),
        }
    }

    /// A slot for one more connection, of the agent's and of the worker's.
    fn slots(&self) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let agent = Arc::clone(&self.agent_slots).try_acquire_owned().ok()?;
        let all = Arc::clone(&self.all_slots).try_acquire_owned().ok()?;
        Some((agent, all))
    }
}

/// Accepts clients until the agent's proxy stops, each served in its own task.
async fn accept_loop<L: Accept>(mut listener: L, conn: Conn, tasks: TaskTracker) {
    /// How long to wait after a failed accept (such as no file descriptors left) before the next.
    const BACKOFF: Duration = Duration::from_millis(100);
    let conn = Arc::new(conn);
    loop {
        let accepted = tokio::select! {
            () = conn.cancel.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let client = match accepted {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!(agent = %conn.agent, error = %e, "the egress proxy could not accept a client");
                tokio::select! {
                    () = conn.cancel.cancelled() => return,
                    () = tokio::time::sleep(BACKOFF) => continue,
                }
            }
        };
        let Some(slots) = conn.slots() else {
            // Answered while few refusals are; past them, closed unanswered.
            let Ok(refusing) = Arc::clone(&conn.refusing).try_acquire_owned() else { continue };
            let conn = Arc::clone(&conn);
            tasks.spawn(async move {
                let _refusing = refusing;
                let busy = Refusal {
                    status: 503,
                    message: format!(
                        "Andaime's egress proxy has too many open connections: at most {} per agent, {} in all.",
                        conn.limits.per_agent, conn.limits.total
                    ),
                };
                let mut client = client;
                tokio::select! {
                    () = conn.cancel.cancelled() => {}
                    () = proxy::reply(&mut client, &busy, &conn.limits) => {}
                }
            });
            continue;
        };
        let conn = Arc::clone(&conn);
        tasks.spawn(async move {
            let _slots = slots;
            let ctx = conn.ctx();
            tokio::select! {
                () = conn.cancel.cancelled() => {}
                () = proxy::serve(client, &ctx) => {}
            }
        });
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod one_request_and_addresses_tests;
