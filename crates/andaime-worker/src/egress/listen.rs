//! Who comes to an agent's proxy: its socket, and each connection taken while there is room.

#[cfg(unix)]
use super::SOCKET;
use super::proxy::{self, Ctx, Policy, Refusal};
use super::usage::{Totals, Usage};
use super::{EgressError, EgressLimits, Resolve};
use crate::services::Relay;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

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
pub(super) fn listen(dir: &Path) -> Result<tokio::net::UnixListener, EgressError> {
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
pub(super) fn listen(_dir: &Path) -> Result<NoListener, EgressError> {
    Err(EgressError::Unsupported)
}

/// Stands in for a Unix listener where there is none: [`listen`] never returns one.
#[cfg(not(unix))]
pub(super) struct NoListener;

#[cfg(not(unix))]
impl Accept for NoListener {
    type Stream = tokio::io::DuplexStream;

    async fn accept(&mut self) -> std::io::Result<Self::Stream> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Everything a connection of one agent needs.
#[derive(Debug)]
pub(super) struct Conn {
    pub(super) agent: String,
    pub(super) policy: Arc<RwLock<Arc<Policy>>>,
    pub(super) usage: Arc<Usage>,
    pub(super) totals: Arc<Totals>,
    pub(super) limits: EgressLimits,
    pub(super) resolver: Arc<dyn Resolve>,
    pub(super) private_names: bool,
    pub(super) own: Arc<HashSet<IpAddr>>,
    pub(super) relay: Option<Arc<Relay>>,
    pub(super) agent_slots: Arc<Semaphore>,
    pub(super) all_slots: Arc<Semaphore>,
    /// Refusals being answered.
    pub(super) refusing: Arc<Semaphore>,
    pub(super) cancel: CancellationToken,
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
pub(super) async fn accept_loop<L: Accept>(mut listener: L, conn: Conn, tasks: TaskTracker) {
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
