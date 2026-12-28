//! The accept loop both ports share: TLS (optional on the panel port), then HTTP/1.1 with
//! WebSocket upgrades, served by an axum router.
//!
//! Each request carries a [`Peer`] extension: the client's address and, on the worker port, the
//! fingerprint of the client certificate rustls verified, and a [`Hold`] that keeps the
//! connection's place under the caps: a WebSocket handler moves it into the upgraded socket's
//! task, so an upgraded connection counts until the socket closes. Connections are capped: those
//! without a client certificate have a smaller cap, overall and per address, on both ports (on
//! the panel port sign-in is at the HTTP layer, so every connection counts there), a client gets
//! a fixed time for its TLS handshake and request head, and shutdown lets open requests finish.

use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tower::ServiceExt;

/// Who is on the other end of a request.
#[derive(Clone, Debug)]
pub struct Peer {
    pub addr: SocketAddr,
    /// The fingerprint of a client certificate that chains to the controller's CA (rustls
    /// verified it in the handshake), or `None` if the client sent none.
    pub cert_fingerprint: Option<String>,
    /// The id of that certificate's public key ([`andaime_pki::cert_key_id`]), so a renewal can
    /// refuse to sign the same key again.
    pub cert_key: Option<String>,
}

/// Limits for one listener.
#[derive(Clone, Copy, Debug)]
pub struct ServeLimits {
    /// Open connections at once, upgraded WebSockets included; more wait in the kernel's backlog.
    pub max_connections: usize,
    /// For the TLS handshake and for each request head.
    pub handshake_timeout: Duration,
    /// How long open requests get to finish at shutdown.
    pub grace: Duration,
    /// On a port that asks for client certificates: the caps for connections without one.
    pub anonymous: Option<AnonymousLimits>,
}

/// Caps for connections that sent no client certificate. Past them, a connection is closed
/// right after its handshake.
#[derive(Clone, Copy, Debug)]
pub struct AnonymousLimits {
    pub total: usize,
    pub per_address: usize,
}

impl AnonymousLimits {
    /// For the worker port: only enrollments come without a certificate, and they are rare.
    pub const WORKER_PORT: Self = Self { total: 64, per_address: 8 };
    /// For the panel port: every connection arrives without a client certificate (sign-in is at
    /// the HTTP layer), so this must fit the owner's tabs (each holds its page's keep-alive
    /// connections and one live WebSocket) while stopping one address from taking every slot.
    pub const PANEL_PORT: Self = Self { total: 256, per_address: 64 };
}

/// A connection's place under the caps, released when the last copy is dropped. Every request
/// carries one; a WebSocket handler keeps it for the life of the socket.
#[derive(Clone, Debug)]
pub struct Hold(#[allow(dead_code, reason = "held for its drop")] Arc<Places>);

#[derive(Debug)]
struct Places {
    _slot: OwnedSemaphorePermit,
    _anonymous: Option<AnonymousPlace>,
}

/// Anonymous connections by address.
#[derive(Debug, Default)]
struct Anonymous {
    total: usize,
    by_address: HashMap<IpAddr, usize>,
}

#[derive(Debug)]
struct AnonymousPlace {
    table: Arc<Mutex<Anonymous>>,
    ip: IpAddr,
}

impl AnonymousPlace {
    fn take(table: &Arc<Mutex<Anonymous>>, ip: IpAddr, limits: AnonymousLimits) -> Option<Self> {
        // IPv6 by its /64, the block one machine usually holds.
        let ip = crate::gate::client(ip);
        let mut t = table.lock().unwrap_or_else(PoisonError::into_inner);
        let here = t.by_address.get(&ip).copied().unwrap_or(0);
        if t.total >= limits.total || here >= limits.per_address {
            return None;
        }
        t.total += 1;
        t.by_address.insert(ip, here + 1);
        Some(Self { table: Arc::clone(table), ip })
    }
}

impl Drop for AnonymousPlace {
    fn drop(&mut self) {
        let mut t = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        t.total = t.total.saturating_sub(1);
        if let Some(n) = t.by_address.get_mut(&self.ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                t.by_address.remove(&self.ip);
            }
        }
    }
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            max_connections: 1024,
            handshake_timeout: Duration::from_secs(10),
            grace: Duration::from_secs(5),
            anonymous: None,
        }
    }
}

/// Serves `router` on `listener` until `shutdown` fires, then waits for open connections to end
/// (at most `limits.grace`, after which they are dropped).
pub async fn serve(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    router: Router,
    limits: ServeLimits,
    shutdown: CancellationToken,
) {
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let anonymous = Arc::new(Mutex::new(Anonymous::default()));
    let tracker = TaskTracker::new();
    loop {
        let permit = tokio::select! {
            p = Arc::clone(&slots).acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
            () = shutdown.cancelled() => break,
        };
        let (tcp, addr) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(c) => c,
                Err(e) => {
                    // Out of file descriptors, most likely: back off instead of spinning.
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            () = shutdown.cancelled() => break,
        };
        if let Err(e) = tcp.set_nodelay(true) {
            tracing::debug!(error = %e, "could not set TCP_NODELAY");
        }
        let (router, acceptor, shutdown) = (router.clone(), acceptor.clone(), shutdown.clone());
        let anonymous = Arc::clone(&anonymous);
        tracker.spawn(async move {
            enum Conn {
                Plain(tokio::net::TcpStream),
                Tls(Box<tokio_rustls::server::TlsStream<tokio::net::TcpStream>>),
            }
            // The TLS handshake, when the port has one; the panel port behind a reverse proxy
            // serves plain HTTP.
            let conn = match acceptor {
                None => Conn::Plain(tcp),
                Some(acceptor) => match tokio::time::timeout(limits.handshake_timeout, acceptor.accept(tcp)).await {
                    Ok(Ok(s)) => Conn::Tls(Box::new(s)),
                    Ok(Err(e)) => {
                        tracing::debug!(%addr, error = %e, "TLS handshake failed");
                        return;
                    }
                    Err(_) => {
                        tracing::debug!(%addr, "TLS handshake timed out");
                        return;
                    }
                },
            };
            let client_cert = match &conn {
                Conn::Plain(_) => None,
                Conn::Tls(s) => s.get_ref().1.peer_certificates().and_then(<[_]>::first),
            };
            let cert_fingerprint = client_cert.map(|c| andaime_pki::fingerprint(c.as_ref()));
            let cert_key = client_cert.and_then(|c| andaime_pki::cert_key_id(c.as_ref()).ok());
            let place = match (limits.anonymous, &cert_fingerprint) {
                (Some(caps), None) => {
                    let place = AnonymousPlace::take(&anonymous, addr.ip(), caps);
                    if place.is_none() {
                        tracing::debug!(%addr, "connection over the connection cap; closed");
                        return;
                    }
                    place
                }
                _ => None,
            };
            let peer = Peer { addr, cert_fingerprint, cert_key };
            let hold = Hold(Arc::new(Places { _slot: permit, _anonymous: place }));
            match conn {
                Conn::Plain(tcp) => serve_conn(TokioIo::new(tcp), peer, hold, router, limits, shutdown).await,
                Conn::Tls(tls) => serve_conn(TokioIo::new(*tls), peer, hold, router, limits, shutdown).await,
            }
        });
    }
    tracker.close();
    tracker.wait().await;
}

async fn serve_conn<I>(io: I, peer: Peer, hold: Hold, router: Router, limits: ServeLimits, shutdown: CancellationToken)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(peer.clone());
        req.extensions_mut().insert(hold.clone());
        router.clone().oneshot(req)
    });
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new()).header_read_timeout(limits.handshake_timeout);
    let builder = builder.http1_only();
    let conn = builder.serve_connection_with_upgrades(io, svc);
    tokio::pin!(conn);
    let result = tokio::select! {
        r = conn.as_mut() => r,
        () = shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            match tokio::time::timeout(limits.grace, conn.as_mut()).await {
                Ok(r) => r,
                Err(_) => return,
            }
        }
    };
    if let Err(e) = result {
        tracing::debug!(error = %e, "connection ended with an error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_places_honour_both_caps_and_come_back_when_dropped() {
        let table = Arc::new(Mutex::new(Anonymous::default()));
        let caps = AnonymousLimits { total: 3, per_address: 2 };
        let one = IpAddr::from([127, 0, 0, 1]);
        let two = IpAddr::from([127, 0, 0, 2]);
        let first = AnonymousPlace::take(&table, one, caps);
        assert!(first.is_some());
        let second = AnonymousPlace::take(&table, one, caps);
        assert!(second.is_some());
        assert!(AnonymousPlace::take(&table, one, caps).is_none(), "two per address");
        let other = AnonymousPlace::take(&table, two, caps);
        assert!(other.is_some());
        assert!(AnonymousPlace::take(&table, two, caps).is_none(), "the total cap is reached");
        drop(first);
        let again = AnonymousPlace::take(&table, two, caps);
        assert!(again.is_some(), "a closed connection frees its place");
        drop((second, other, again));

        // One machine's IPv6 addresses share their /64 block.
        let block = AnonymousLimits { total: 4, per_address: 1 };
        let a = "2001:db8:1:2::1".parse().unwrap();
        let b = "2001:db8:1:2::2".parse().unwrap();
        let held = AnonymousPlace::take(&table, a, block);
        assert!(held.is_some());
        assert!(AnonymousPlace::take(&table, b, block).is_none(), "same /64");
        drop(held);
        assert!(AnonymousPlace::take(&table, b, block).is_some(), "the block is free again");
    }

    #[test]
    fn the_panel_cap_fits_several_owner_tabs_and_is_smaller_than_the_worker_ports_slots() {
        let panel = AnonymousLimits::PANEL_PORT;
        assert!(panel.per_address >= 32 && panel.per_address <= panel.total);
        assert!(panel.total < ServeLimits::default().max_connections);
        assert!(panel.total > AnonymousLimits::WORKER_PORT.total);
    }
}
