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

use super::{EgressLimits, Totals, Usage};
use crate::services::{Relay, Rewound, for_the_relay};
use andaime_proto::{Allowlist, Host, canonical_ip};
use async_trait::async_trait;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Instant;

/// The most addresses of one name tried in turn.
const MAX_ADDRESSES: usize = 8;
/// The most bytes read and dropped after a refusal, while waiting for the client to close.
const DRAIN_BYTES: usize = 64 * 1024;
/// Fields that concern only one hop, never forwarded.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "te",
    "trailer",
    "upgrade",
    "host",
];
/// Fields that frame the body, which is passed on as it is: kept even if `Connection` names them.
const FRAMING: [&str; 2] = ["content-length", "transfer-encoding"];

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

/// Where a request goes.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// `CONNECT host:port`.
    Tunnel { host: Host, port: u16 },
    /// An absolute `http://` URL; `path` is what the request line gets (`/x?y`).
    Http { host: Host, port: u16, path: String },
}

impl Target {
    fn host(&self) -> &Host {
        match self {
            Self::Tunnel { host, .. } | Self::Http { host, .. } => host,
        }
    }

    fn port(&self) -> u16 {
        match self {
            Self::Tunnel { port, .. } | Self::Http { port, .. } => *port,
        }
    }
}

/// A parsed request head.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    method: String,
    target: Target,
    headers: Vec<(String, String)>,
}

/// An answer instead of passing a request on: its status and a line for whoever reads it (the
/// agent's tool output).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) message: String,
}

fn refusal(status: u16, message: impl Into<String>) -> Refusal {
    Refusal { status, message: message.into() }
}

fn bad(message: impl Into<String>) -> Refusal {
    refusal(400, message)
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

/// The length of a forwarded request's body: its one `Content-Length`, or none. A chunked body
/// is refused: the proxy passes on one request, and must know where it ends.
fn body_length(headers: &[(String, String)]) -> Result<u64, Refusal> {
    if headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding")) {
        return Err(refusal(411, "the proxy passes on a request body only with a Content-Length, never chunked"));
    }
    let mut lengths = headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    match (lengths.next(), lengths.next()) {
        (None, _) => Ok(0),
        (Some((_, value)), None) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
            value.parse().map_err(|_| bad("the Content-Length is too large"))
        }
        _ => Err(bad("a request has at most one Content-Length, and it is a number")),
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

/// Whether `ip` is globally reachable unicast, as IANA's special-purpose address registries
/// say, judged strictly: anything they do not mark global is refused, and so is every form that
/// carries an IPv4 address for a translator or relay to reach (NAT64, local-use NAT64, 6to4,
/// Teredo), which could lead into the network of whoever translates it. An IPv4-mapped IPv6
/// address (`::ffff:a.b.c.d`) is judged as the IPv4 address it is.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let special = a == 0 // "this network"
        || a == 10 // private
        || (a == 100 && (64..=127).contains(&b)) // shared address space (carrier NAT)
        || a == 127 // loopback
        || (a == 169 && b == 254) // link-local
        || (a == 172 && (16..=31).contains(&b)) // private
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // documentation
        || (a == 192 && b == 88 && c == 99) // the old 6to4 relays
        || (a == 192 && b == 168) // private
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || (a == 198 && b == 51 && c == 100) // documentation
        || (a == 203 && b == 0 && c == 113) // documentation
        || a >= 224; // multicast, reserved, broadcast
    !special
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    // Only global unicast (2000::/3) can be: this leaves out the unspecified and loopback
    // addresses, IPv4-compatible and -translated forms, NAT64 (64:ff9b::/96 and 64:ff9b:1::/48),
    // discard (100::/64), unique local, link-local, site-local, multicast and SRv6 (5f00::/16).
    let global_unicast = first & 0xe000 == 0x2000;
    let special = (first == 0x2001 && second < 0x0200) // IETF protocol assignments: Teredo, benchmarking, ...
        || (first == 0x2001 && second == 0x0db8) // documentation
        || first == 0x2002 // 6to4
        || (first == 0x3fff && second < 0x1000); // documentation
    global_unicast && !special
}

#[derive(Debug)]
enum HeadError {
    /// The client went away (or the read failed) before a whole head came.
    Closed,
    TooLarge,
}

/// Reads up to the end of the head (the empty line). Returns the head, and whatever the client
/// sent after it (the start of a body, or of a TLS handshake).
async fn read_head<S: AsyncRead + Unpin>(client: &mut S, max: usize) -> Result<(Vec<u8>, Vec<u8>), HeadError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = client.read(&mut chunk).await.map_err(|_| HeadError::Closed)?;
        if n == 0 {
            return Err(HeadError::Closed);
        }
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
        if let Some(at) = buf.get(from..).and_then(|tail| tail.windows(4).position(|w| w == b"\r\n\r\n")) {
            let end = from + at + 4;
            if end > max {
                return Err(HeadError::TooLarge);
            }
            let rest = buf.split_off(end);
            return Ok((buf, rest));
        }
        if buf.len() > max {
            return Err(HeadError::TooLarge);
        }
    }
}

/// A token, as HTTP names methods and fields.
fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Parses a request head, strictly: CRLF line ends, no folded or malformed fields, at most
/// `max_headers` fields.
fn parse(head: &[u8], max_headers: usize) -> Result<Request, Refusal> {
    let text = std::str::from_utf8(head).map_err(|_| bad("the request head is not UTF-8"))?;
    let text = text.strip_suffix("\r\n\r\n").ok_or_else(|| bad("the request head does not end"))?;
    let mut lines = text.split("\r\n");
    let line = lines.next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad("a request line is `METHOD target HTTP/1.1`"));
    };
    if !is_token(method) || !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(bad("a request line is `METHOD target HTTP/1.1`"));
    }
    if target.is_empty() || target.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(bad("the request target is malformed"));
    }
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() >= max_headers {
            return Err(refusal(431, format!("the request has more than {max_headers} header fields")));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(bad("a header field is `Name: value`"));
        };
        // A name with spaces around it, or a folded line, is no token.
        if !is_token(name) || line.contains(['\r', '\n']) {
            return Err(bad("a header field is malformed"));
        }
        let value = value.trim_matches([' ', '\t']);
        if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(bad("a header field holds a control character"));
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    let target = if method == "CONNECT" {
        let (host, port) = authority(target, None)?;
        Target::Tunnel { host, port }
    } else {
        absolute(target)?
    };
    Ok(Request { method: method.to_owned(), target, headers })
}

/// An absolute `http://` URL, as a forward proxy gets it.
fn absolute(target: &str) -> Result<Target, Refusal> {
    let Some((scheme, rest)) = target.split_once("://") else {
        return Err(bad("send the whole URL (`http://host/path`) to the proxy, or use CONNECT"));
    };
    if scheme.eq_ignore_ascii_case("https") {
        return Err(bad("HTTPS goes through CONNECT: the proxy does not open TLS itself"));
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(bad(format!("the proxy forwards only http:// URLs and CONNECT, not {scheme}://")));
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, path) = rest.split_at_checked(end).ok_or_else(|| bad("the URL is malformed"))?;
    if path.contains('#') {
        return Err(bad("a URL sent to the proxy has no fragment"));
    }
    let path = match path {
        "" => "/".to_owned(),
        p if p.starts_with('?') => format!("/{p}"),
        p => p.to_owned(),
    };
    let (host, port) = authority(auth, Some(80))?;
    Ok(Target::Http { host, port, path })
}

/// `host:port`, `[v6]:port`, or without the port when there is a default.
fn authority(auth: &str, default_port: Option<u16>) -> Result<(Host, u16), Refusal> {
    if auth.contains('@') {
        return Err(bad("a proxy request names no user"));
    }
    let (host, port) = if let Some(rest) = auth.strip_prefix('[') {
        let (inner, after) = rest.split_once(']').ok_or_else(|| bad("an IPv6 address needs its closing `]`"))?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or_else(|| bad("a port follows `:`"))?),
        };
        (format!("[{inner}]"), port)
    } else {
        match auth.rsplit_once(':') {
            Some((h, _)) if h.contains(':') => return Err(bad("an IPv6 address goes in brackets")),
            Some((h, p)) => (h.to_owned(), Some(p)),
            None => (auth.to_owned(), None),
        }
    };
    let port = match (port, default_port) {
        (Some(p), _) => {
            let ok = !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
            p.parse::<u16>().ok().filter(|&p| ok && p > 0).ok_or_else(|| bad(format!("`{p}` is not a port")))?
        }
        (None, Some(d)) => d,
        (None, None) => return Err(bad("CONNECT needs `host:port`")),
    };
    let host = Host::parse(&host).ok_or_else(|| bad(format!("`{host}` is not a host name or address")))?;
    Ok((host, port))
}

/// The head that goes to the host: the path alone, `Host` from the URL, no hop-by-hop fields
/// (nor those `Connection` names), and `Connection: close`.
fn forward_head(request: &Request, host: &Host, port: u16, path: &str) -> Vec<u8> {
    let authority = if port == 80 { host.to_string() } else { format!("{host}:{port}") };
    let mut out = format!("{} {path} HTTP/1.1\r\nHost: {authority}\r\n", request.method);
    let named: Vec<String> = request
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("proxy-connection"))
        .flat_map(|(_, value)| value.split(',').map(|t| t.trim().to_ascii_lowercase()))
        .filter(|t| !FRAMING.contains(&t.as_str()))
        .collect();
    for (name, value) in &request.headers {
        let lower = name.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) || named.contains(&lower) {
            continue;
        }
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}

/// The reason phrase of a status the proxy answers with.
fn reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        403 => "Forbidden",
        408 => "Request Timeout",
        411 => "Length Required",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

/// A whole response for `r`, closing the connection.
pub(crate) fn response(r: &Refusal) -> Vec<u8> {
    let kind = if r.status == 403 { "blocked" } else { "error" };
    let body = format!("{}\n", r.message);
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\
         X-Andaime-Egress: {kind}\r\n\r\n{body}",
        r.status,
        reason(r.status),
        body.len()
    )
    .into_bytes()
}

/// Answers with `r` and closes, giving a client that does not read a bounded time.
pub(crate) async fn reply<S: AsyncRead + AsyncWrite + Unpin>(client: &mut S, r: &Refusal, limits: &EgressLimits) {
    if write_within(client, &response(r), limits.connect_timeout).await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(limits.connect_timeout, client.shutdown()).await;
    // What the client still sends is read and dropped until it closes too, within bounds:
    // closing with input unread resets the connection, and the client could lose the answer.
    let drain = async {
        let mut buf = [0u8; 4096];
        let mut left = DRAIN_BYTES;
        while left > 0 {
            match client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    };
    let _ = tokio::time::timeout(limits.head_timeout, drain).await;
}

async fn write_within<S: AsyncWrite + Unpin>(s: &mut S, bytes: &[u8], within: Duration) -> Result<(), ()> {
    match tokio::time::timeout(within, s.write_all(bytes)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

/// Passes the rest of one request's body (`body` bytes) to the host, and the host's answer to
/// the client until the host is done, or nothing moved for `idle`. Whatever more the client
/// sends is read and dropped; when it closes its side, so does the proxy towards the host.
async fn forward_one<C, U>(client: C, upstream: U, body: u64, idle: Duration)
where
    C: AsyncRead + AsyncWrite + Unpin + Send,
    U: AsyncRead + AsyncWrite + Unpin + Send,
{
    let activity = Activity::new();
    let (mut client_r, mut client_w) = tokio::io::split(Watched { inner: client, activity: &activity });
    let (mut host_r, mut host_w) = tokio::io::split(Watched { inner: upstream, activity: &activity });
    let request = async {
        if tokio::io::copy(&mut (&mut client_r).take(body), &mut host_w).await.is_err() {
            return;
        }
        let _ = tokio::io::copy(&mut client_r, &mut tokio::io::sink()).await;
        let _ = host_w.shutdown().await;
        // The answer decides when the exchange ends.
        std::future::pending::<()>().await;
    };
    let answer = async {
        if let Err(e) = forward_response(&mut host_r, &mut client_w).await {
            tracing::trace!(error = %e, "a forwarded answer ended with an error");
        }
        let _ = client_w.shutdown().await;
    };
    tokio::select! {
        () = answer => {}
        () = request => {}
        () = activity.idle_for(idle) => tracing::debug!("closed a forwarded request that sat idle"),
    }
}

/// Copies the host's answer to the client, removing the proxy's own `X-Andaime-Egress` field
/// from the response head: an origin that sends it cannot make the answer look like the proxy's
/// refusal. Everything else (the body included) passes as it is.
async fn forward_response<R, W>(from: &mut R, to: &mut W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut filter = ResponseFilter::fresh();
    let mut buf = [0u8; 8192];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            let mut tail = Vec::new();
            filter.finish(&mut tail);
            if !tail.is_empty() {
                to.write_all(&tail).await?;
            }
            break;
        }
        let out = filter.push(buf.get(..n).unwrap_or_default());
        if !out.is_empty() {
            to.write_all(&out).await?;
        }
    }
    to.flush().await
}

/// Streaming filter for one HTTP response head: drops every `X-Andaime-Egress` header field
/// (any case) and passes the rest of the head and the body through unchanged.
#[derive(Debug, Default)]
struct ResponseFilter {
    /// The blank line ending the head has passed: everything is body.
    in_body: bool,
    /// Skipping the rest of a forbidden header line.
    skip: bool,
    /// The current line's verdict is known (not skipping): pass through.
    decided: bool,
    /// Bytes of a possible header name at the start of a line, not yet classified.
    pending: Vec<u8>,
    /// Nothing but the line's CR has been seen yet (so CRLF immediately ends the head).
    line_empty: bool,
    /// The previous line was dropped: a folded continuation of it is dropped too.
    fold: bool,
}

/// The internal header naming the egress proxy's verdict; never forwarded from an origin.
const TRUSTED_HEADER: &[u8] = b"x-andaime-egress";

impl ResponseFilter {
    /// Starts a fresh head with an empty first line.
    fn fresh() -> Self {
        Self { line_empty: true, ..Self::default() }
    }

    fn reset_line(&mut self) {
        self.skip = false;
        self.decided = false;
        self.pending.clear();
        self.line_empty = true;
    }

    fn push(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            if self.in_body {
                out.push(b);
                continue;
            }
            if self.skip {
                if b == b'\n' {
                    self.reset_line();
                }
                continue;
            }
            if self.decided {
                out.push(b);
                if b == b'\n' {
                    self.reset_line();
                }
                continue;
            }
            if b == b':' {
                if self.pending.eq_ignore_ascii_case(TRUSTED_HEADER) {
                    self.pending.clear();
                    self.skip = true;
                    self.fold = true;
                } else {
                    out.extend_from_slice(&self.pending);
                    self.pending.clear();
                    out.push(b);
                    self.decided = true;
                }
                self.line_empty = false;
                continue;
            }
            // A folded continuation of a dropped field goes with it.
            if self.line_empty && (b == b' ' || b == b'\t') && self.fold {
                self.skip = true;
                self.line_empty = false;
                continue;
            }
            if self.line_empty && b != b' ' && b != b'\t' && b != b'\r' && b != b'\n' {
                self.fold = false;
            }
            if b == b'\r' || b == b'\n' {
                out.extend_from_slice(&self.pending);
                self.pending.clear();
                out.push(b);
                if b == b'\n' {
                    let empty = self.line_empty;
                    self.reset_line();
                    if empty {
                        self.in_body = true;
                    }
                }
                continue;
            }
            let name_byte = b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
            if name_byte && self.pending.len() < TRUSTED_HEADER.len() + 1 {
                self.pending.push(b);
                self.line_empty = false;
            } else {
                out.extend_from_slice(&self.pending);
                self.pending.clear();
                out.push(b);
                self.decided = true;
                self.line_empty = false;
            }
        }
        out
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        if !self.in_body && !self.skip {
            out.extend_from_slice(&self.pending);
        }
        self.pending.clear();
    }
}

/// Passes bytes both ways until both directions have ended, or nothing moved for `idle`.
async fn pipe<A, B>(a: A, b: B, idle: Duration)
where
    A: AsyncRead + AsyncWrite + Unpin + Send,
    B: AsyncRead + AsyncWrite + Unpin + Send,
{
    let activity = Activity::new();
    let mut a = Watched { inner: a, activity: &activity };
    let mut b = Watched { inner: b, activity: &activity };
    tokio::select! {
        done = tokio::io::copy_bidirectional(&mut a, &mut b) => {
            if let Err(e) = done {
                tracing::trace!(error = %e, "a proxied connection ended with an error");
            }
        }
        () = activity.idle_for(idle) => tracing::debug!("closed a proxied connection that sat idle"),
    }
}

/// When bytes last moved on a connection.
#[derive(Debug)]
struct Activity {
    start: Instant,
    /// Milliseconds after `start`.
    last_ms: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self { start: Instant::now(), last_ms: AtomicU64::new(0) }
    }

    fn touch(&self) {
        let ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.store(ms, Ordering::Relaxed);
    }

    fn last(&self) -> Instant {
        self.start + Duration::from_millis(self.last_ms.load(Ordering::Relaxed))
    }

    /// Returns once nothing has moved for `idle`.
    async fn idle_for(&self, idle: Duration) {
        loop {
            let last = self.last();
            tokio::time::sleep_until(last + idle).await;
            if self.last() == last {
                return;
            }
        }
    }
}

/// A stream that records when bytes move through it.
struct Watched<'a, S> {
    inner: S,
    activity: &'a Activity,
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<'_, S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            this.activity.touch();
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<'_, S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        if matches!(polled, Poll::Ready(Ok(n)) if n > 0) {
            this.activity.touch();
        }
        polled
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(text: &str) -> Vec<u8> {
        text.replace('\n', "\r\n").into_bytes()
    }

    fn parsed(text: &str) -> Result<Request, Refusal> {
        parse(&head(text), 100)
    }

    fn name(s: &str) -> Host {
        Host::Name(s.into())
    }

    #[test]
    fn connect_and_absolute_urls_are_understood() {
        let r = parsed("CONNECT Example.com:443 HTTP/1.1\nHost: example.com:443\n\n").unwrap();
        assert_eq!(r.target, Target::Tunnel { host: name("example.com"), port: 443 });
        assert_eq!(r.headers, [("Host".to_owned(), "example.com:443".to_owned())]);
        let r = parsed("GET http://example.com/a/b?c=d HTTP/1.1\n\n").unwrap();
        assert_eq!(r.target, Target::Http { host: name("example.com"), port: 80, path: "/a/b?c=d".into() });
        let r = parsed("POST http://[::1]:8080?q HTTP/1.0\n\n").unwrap();
        assert_eq!(
            r.target,
            Target::Http { host: Host::Ip(Ipv6Addr::LOCALHOST.into()), port: 8080, path: "/?q".into() }
        );
        let r = parsed("GET HTTP://10.0.0.1 HTTP/1.1\n\n").unwrap();
        assert_eq!(r.target, Target::Http { host: Host::Ip([10, 0, 0, 1].into()), port: 80, path: "/".into() });
    }

    #[test]
    fn malformed_requests_are_refused_with_a_reason() {
        for (text, status) in [
            ("GET / HTTP/1.1\n\n", 400),
            ("GET https://example.com/ HTTP/1.1\n\n", 400),
            ("GET ftp://example.com/ HTTP/1.1\n\n", 400),
            ("CONNECT example.com HTTP/1.1\n\n", 400),
            ("CONNECT example.com:0 HTTP/1.1\n\n", 400),
            ("CONNECT example.com:99999 HTTP/1.1\n\n", 400),
            ("CONNECT ::1:443 HTTP/1.1\n\n", 400),
            ("CONNECT user@example.com:443 HTTP/1.1\n\n", 400),
            ("CONNECT 2130706433:443 HTTP/1.1\n\n", 400),
            ("GET http://example.com/#frag HTTP/1.1\n\n", 400),
            ("GET  http://example.com/ HTTP/1.1\n\n", 400),
            ("GET http://example.com/ HTTP/2\n\n", 400),
            ("G(T http://example.com/ HTTP/1.1\n\n", 400),
            ("GET http://example.com/ HTTP/1.1\nBad Name: x\n\n", 400),
            ("GET http://example.com/ HTTP/1.1\nX: a\n folded\n\n", 400),
            ("GET http://example.com/ HTTP/1.1\nNoColon\n\n", 400),
            ("GET http://example.com/ HTTP/1.1\nX: a\u{1}b\n\n", 400),
        ] {
            let r = parsed(text).unwrap_err();
            assert_eq!(r.status, status, "{text:?}: {}", r.message);
            assert!(!r.message.is_empty());
        }
        assert_eq!(parse(b"GET http://x.org/ HTTP/1.1\r\nA: \xff\r\n\r\n", 10).unwrap_err().status, 400);
        let many = format!("GET http://x.org/ HTTP/1.1\n{}\n", "A: b\n".repeat(11));
        assert_eq!(parse(&head(&many), 10).unwrap_err().status, 431);
    }

    #[test]
    fn a_forwarded_request_keeps_its_fields_but_not_the_hop_by_hop_ones() {
        let r = parsed(
            "POST http://example.com:8080/up HTTP/1.1\nHost: evil.example\nProxy-Connection: keep-alive\n\
             Proxy-Authorization: Basic x\nConnection: X-Secret, Content-Length\nX-Secret: 1\nContent-Length: 4\n\
             Accept: */*\n\n",
        )
        .unwrap();
        let Target::Http { host, port, path } = &r.target else { panic!("http") };
        let out = String::from_utf8(forward_head(&r, host, *port, path)).unwrap();
        assert_eq!(
            out,
            "POST /up HTTP/1.1\r\nHost: example.com:8080\r\nContent-Length: 4\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn a_forwarded_body_has_one_plain_length() {
        let fields = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
        };
        assert_eq!(body_length(&fields(&[("Accept", "*/*")])), Ok(0));
        assert_eq!(body_length(&fields(&[("content-length", "42")])), Ok(42));
        assert_eq!(body_length(&fields(&[("Transfer-Encoding", "chunked")])).unwrap_err().status, 411);
        assert_eq!(
            body_length(&fields(&[("Content-Length", "4"), ("Transfer-Encoding", "chunked")])).unwrap_err().status,
            411
        );
        for bad in [
            &[("Content-Length", "4"), ("Content-Length", "4")][..],
            &[("Content-Length", "-1")],
            &[("Content-Length", "4, 4")],
            &[("Content-Length", "")],
            &[("Content-Length", "99999999999999999999999")],
        ] {
            assert_eq!(body_length(&fields(bad)).unwrap_err().status, 400, "{bad:?}");
        }
    }

    #[test]
    fn only_public_addresses_are_public() {
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8", "2001:4860:4860::8888"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "240.0.0.1",
            "224.0.0.1",
            "192.0.2.1",
            "192.0.0.8",
            "198.18.0.1",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::127.0.0.1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "100::1",
            // Forms that carry a public IPv4 address for a translator or relay to reach.
            "64:ff9b::808:808",
            "64:ff9b:1::808:808",
            "2002:808:808::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "::ffff:0:808:808",
            "::808:808",
            // Not globally reachable, by IANA's registries.
            "2001:2::1",
            "2001:1ff::1",
            "3fff::1",
            "5f00::1",
            "192.88.99.1",
            "192.0.0.9",
            "198.51.100.7",
            "203.0.113.9",
            "239.1.2.3",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idleness_is_measured_from_the_last_bytes() {
        let activity = Activity::new();
        let started = Instant::now();
        tokio::time::sleep(Duration::from_secs(5)).await;
        activity.touch();
        activity.idle_for(Duration::from_secs(10)).await;
        assert_eq!(started.elapsed(), Duration::from_secs(15));
    }

    fn filtered(response: &[u8], chunks: &[usize]) -> Vec<u8> {
        let mut filter = ResponseFilter::fresh();
        let mut out = Vec::new();
        let mut at = 0;
        for &size in chunks {
            let end = (at + size).min(response.len());
            out.extend(filter.push(response.get(at..end).unwrap_or_default()));
            at = end;
        }
        out.extend(filter.push(response.get(at..).unwrap_or_default()));
        let mut tail = Vec::new();
        filter.finish(&mut tail);
        out.extend(tail);
        out
    }

    #[test]
    fn the_internal_egress_header_is_never_forwarded_from_an_origin() {
        let response = b"HTTP/1.1 403 Forbidden\r\nX-Andaime-Egress: blocked\r\nContent-Type: text/plain\r\nx-andaime-egress: error\r\n\r\nX-Andaime-Egress: blocked body\r\n";
        let want = b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nX-Andaime-Egress: blocked body\r\n";
        assert_eq!(filtered(response, &[response.len()]), want);
        // The same whatever the chunk boundaries (even inside the header name).
        for size in [1, 2, 3, 7, 16, 64] {
            let chunks = vec![size; response.len().div_ceil(size)];
            assert_eq!(filtered(response, &chunks), want, "chunk size {size}");
        }
        // A folded continuation of a dropped field goes with it; other fields keep their folds.
        let folded = b"HTTP/1.1 200 OK\r\nX-Andaime-Egress: blocked\r\n and more\r\nX-Other: a\r\n b\r\n\r\nbody";
        assert_eq!(filtered(folded, &[5; 20]), b"HTTP/1.1 200 OK\r\nX-Other: a\r\n b\r\n\r\nbody".to_vec());
        // A response without the field is untouched, byte for byte.
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
        assert_eq!(filtered(plain, &[3, 11, 1]), plain);
    }

    #[tokio::test]
    async fn a_plain_http_forward_strips_the_spoofed_header_end_to_end() {
        let (mut client_side, forwarded_client) = tokio::io::duplex(4096);
        let (forwarded_upstream, mut upstream_side) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            forward_one(forwarded_client, forwarded_upstream, 0, Duration::from_secs(2)).await;
        });
        upstream_side
            .write_all(b"HTTP/1.1 200 OK\r\nX-Andaime-Egress: blocked\r\nContent-Type: text/plain\r\n\r\nhello")
            .await
            .unwrap();
        upstream_side.shutdown().await.unwrap();
        let mut got = Vec::new();
        client_side.read_to_end(&mut got).await.unwrap();
        task.await.unwrap();
        assert_eq!(got, b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nhello");
        drop(client_side);
    }
}
