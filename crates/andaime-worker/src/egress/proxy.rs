//! One client connection of the egress proxy: read the request head, decide by the agent's
//! profile, connect, and pass bytes both ways until both sides are done or nothing moves for the
//! idle timeout.
//!
//! - `CONNECT host:port`: a tunnel, for HTTPS and anything else over TCP. What goes through it
//!   is never looked at: no TLS interception.
//! - `GET http://host[:port]/path` (any method, absolute URL): plain HTTP forwarding. The
//!   request goes out with the path alone, `Host` set from the URL (the client's own `Host` is
//!   ignored, as HTTP requires of a proxy), hop-by-hop fields removed and `Connection: close`.
//!   **One connection carries one request**, the one checked: its head, then its body as its
//!   `Content-Length` says (a chunked body is refused, 411: where it ends would have to be
//!   parsed). Whatever the client sends after it, such as a second, pipelined request with
//!   another `Host`, is read and dropped, never passed on; the host's answer comes back until
//!   the host closes.
//! - A request with an address of a service with a hidden key goes to the worker's relay
//!   ([`crate::services`]), and so does the rest of its connection. No rule is about it: the
//!   controller decides.
//! - A destination goes through only when a rule of the profile allows its host and port. A
//!   name is resolved only then, and only its globally reachable addresses are used (see
//!   [`is_public`]), never one of the worker's own (read when it starts), unless the worker
//!   allows private ones (tests): a name the profile allows cannot lead to the worker or its
//!   network. An address the profile names is used as it is: that is the owner's choice.

mod addresses;
mod forward;
mod head;
mod pipe;
mod refuse;

pub(crate) use addresses::is_public;
pub(crate) use refuse::{Refusal, reply};

use super::{EgressLimits, Totals, Usage};
use crate::services::{Relay, Rewound, for_the_relay};
use andaime_proto::{Allowlist, Host, canonical_ip};
use async_trait::async_trait;
use forward::forward_one;
use head::{HeadError, Target, body_length, forward_head, parse, read_head};
use pipe::pipe;
use refuse::refusal;
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// The most addresses of one name tried in turn.
const MAX_ADDRESSES: usize = 8;

/// Resolves host names for the proxy.
#[async_trait]
pub trait Resolve: Send + Sync + std::fmt::Debug {
    /// The addresses of `host` (a name), with `port`.
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>>;
}

/// The system's resolver.
#[derive(Debug)]
pub struct SystemResolver;

#[async_trait]
impl Resolve for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }
}

/// An agent's profile, as the proxy applies it.
#[derive(Debug)]
pub(crate) struct Policy {
    pub(crate) profile: String,
    pub(crate) allow: Allowlist,
}

/// What one connection is served with.
#[derive(Clone, Debug)]
pub(crate) struct Ctx {
    pub(crate) agent: String,
    pub(crate) policy: Arc<Policy>,
    pub(crate) usage: Arc<Usage>,
    pub(crate) totals: Arc<Totals>,
    pub(crate) limits: EgressLimits,
    pub(crate) resolver: Arc<dyn Resolve>,
    /// Whether a name may lead to a private address (tests only; never in production).
    pub(crate) private_names: bool,
    /// The worker's own addresses, which a name may never lead to.
    pub(crate) own: Arc<HashSet<IpAddr>>,
    /// Where requests to services with a hidden key go.
    pub(crate) relay: Option<Arc<Relay>>,
}

/// Serves one client connection to the end.
pub(crate) async fn serve<S>(mut client: S, ctx: &Ctx)
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let limits = &ctx.limits;
    let (head, early) =
        match tokio::time::timeout(limits.head_timeout, read_head(&mut client, limits.max_head_bytes)).await {
            Err(_) => {
                let message = format!("the request head did not arrive within {} s", limits.head_timeout.as_secs());
                return reply(&mut client, &refusal(408, message), limits).await;
            }
            Ok(Err(HeadError::TooLarge)) => {
                let message = format!("the request head is larger than {} bytes", limits.max_head_bytes);
                return reply(&mut client, &refusal(431, message), limits).await;
            }
            Ok(Err(HeadError::Closed)) => return,
            Ok(Ok(read)) => read,
        };
    // The whole connection is the relay's then: nothing of it is forwarded to anywhere else.
    if let Some((relay, mut first)) = ctx.relay.as_ref().zip(for_the_relay(&head)) {
        first.extend_from_slice(&early);
        return relay.serve(Rewound { first, rest: client }).await;
    }
    let request = match parse(&head, limits.max_headers) {
        Ok(r) => r,
        Err(r) => return reply(&mut client, &r, limits).await,
    };
    // Where a forwarded request ends, known before anything is decided or counted.
    let body = match &request.target {
        Target::Tunnel { .. } => 0,
        Target::Http { .. } => match body_length(&request.headers) {
            Ok(n) => n,
            Err(r) => return reply(&mut client, &r, limits).await,
        },
    };
    let mut upstream = match open(&request.target, ctx).await {
        Ok(s) => s,
        Err(r) => return reply(&mut client, &r, limits).await,
    };
    match &request.target {
        Target::Tunnel { .. } => {
            let established = b"HTTP/1.1 200 Connection established\r\n\r\n";
            if write_within(&mut client, established, limits.connect_timeout).await.is_err() {
                return;
            }
            if !early.is_empty() && write_within(&mut upstream, &early, limits.connect_timeout).await.is_err() {
                return;
            }
            pipe(client, upstream, limits.idle_timeout).await;
        }
        Target::Http { host, port, path } => {
            let mut first = forward_head(&request, host, *port, path);
            // The start of the body; what follows it was not checked and is dropped.
            let now = usize::try_from(body).unwrap_or(usize::MAX).min(early.len());
            first.extend_from_slice(early.get(..now).unwrap_or_default());
            if write_within(&mut upstream, &first, limits.connect_timeout).await.is_err() {
                return;
            }
            let rest = body.saturating_sub(u64::try_from(now).unwrap_or(u64::MAX));
            forward_one(client, upstream, rest, limits.idle_timeout).await;
        }
    }
}

/// Decides on the destination, counts the decision, and connects.
async fn open(target: &Target, ctx: &Ctx) -> Result<TcpStream, Refusal> {
    let (host, port) = (target.host(), target.port());
    let dest = format!("{host}:{port}");
    let profile = &ctx.policy.profile;
    let blocked = |why: &str| {
        ctx.usage.blocked(&dest);
        ctx.totals.blocked.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(agent = %ctx.agent, %profile, %dest, why, "egress blocked");
        refusal(403, format!("Andaime's egress proxy blocked {dest}: {why}."))
    };
    if ctx.policy.allow.find(host, port).is_none() {
        return Err(blocked(&format!("the network profile `{profile}` does not allow it")));
    }
    // Resolved only now: a name the profile does not allow is never looked up.
    let addrs = match host {
        Host::Ip(ip) => vec![SocketAddr::new(*ip, port)],
        Host::Name(name) => {
            let found = tokio::time::timeout(ctx.limits.connect_timeout, ctx.resolver.resolve(name, port)).await;
            let found = match found {
                Ok(Ok(found)) => found,
                Ok(Err(e)) => {
                    count_allowed(ctx, &dest);
                    return Err(refusal(502, format!("Andaime's egress proxy cannot resolve {name}: {e}")));
                }
                Err(_) => {
                    count_allowed(ctx, &dest);
                    return Err(refusal(504, format!("Andaime's egress proxy could not resolve {name} in time")));
                }
            };
            let public: Vec<SocketAddr> = found
                .into_iter()
                .map(|a| SocketAddr::new(canonical_ip(a.ip()), a.port()))
                .filter(|a| ctx.private_names || (is_public(a.ip()) && !ctx.own.contains(&a.ip())))
                .collect();
            if public.is_empty() {
                return Err(blocked(&format!("{name} has no public address")));
            }
            public
        }
    };
    count_allowed(ctx, &dest);
    connect(&addrs, ctx.limits.connect_timeout)
        .await
        .map_err(|r| Refusal { message: format!("Andaime's egress proxy could not reach {dest}: {}", r.message), ..r })
}

fn count_allowed(ctx: &Ctx, dest: &str) {
    ctx.usage.allowed();
    ctx.totals.allowed.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(agent = %ctx.agent, profile = %ctx.policy.profile, %dest, "egress allowed");
}

/// The first address of `addrs` that answers, all within `timeout`.
async fn connect(addrs: &[SocketAddr], timeout: Duration) -> Result<TcpStream, Refusal> {
    let attempt = async {
        let mut last = None;
        for addr in addrs.iter().take(MAX_ADDRESSES) {
            match TcpStream::connect(addr).await {
                Ok(s) => return Ok(s),
                Err(e) => last = Some(e),
            }
        }
        Err(last.map_or_else(|| "no address".to_owned(), |e| e.to_string()))
    };
    match tokio::time::timeout(timeout, attempt).await {
        Ok(Ok(s)) => {
            if let Err(e) = s.set_nodelay(true) {
                tracing::trace!(error = %e, "could not set TCP_NODELAY");
            }
            Ok(s)
        }
        Ok(Err(e)) => Err(refusal(502, e)),
        Err(_) => Err(refusal(504, format!("no answer within {} s", timeout.as_secs()))),
    }
}

async fn write_within<S: AsyncWrite + Unpin>(s: &mut S, bytes: &[u8], within: Duration) -> Result<(), ()> {
    match tokio::time::timeout(within, s.write_all(bytes)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;
