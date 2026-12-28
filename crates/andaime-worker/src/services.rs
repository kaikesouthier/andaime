//! The relay for services with a hidden key: where the commands of a call reach a service of
//! their project, whose key only the controller knows.
//!
//! - **A listener for this machine only.** A sandbox on the `default` network reaches it at the
//!   address of Docker's bridge, a command without a sandbox on loopback. Each listener is bound
//!   to that one address, never to all of them, and turns away whoever does not come from the
//!   bridge's containers or this machine. A sandbox on the `proxy` network has no way there: its
//!   requests come through the egress proxy's socket ([`Relay::serve`]). One on `none` gets no
//!   address at all.
//! - **It only passes on.** Each request goes to the controller's worker port, over a connection
//!   of its own with the worker's certificate, and the answer comes back, both as they arrive.
//!   The relay knows no key and decides nothing but whether an address is one: whose token is
//!   good for what, the controller says.
//! - **Started when first needed.** The package mirror ([`crate::packages`]) is behind the same listener.

use crate::docker::Docker;
use crate::egress::{RELAY_HOST, RELAY_PORT};
use crate::packages::{MOST_ASKED, Missed, Packages, Served};
use andaime_proto::{SERVICE_PATH, is_service_name, is_service_token};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{CONNECTION, CONTENT_TYPE, HOST, HeaderValue, RETRY_AFTER};
use hyper::{HeaderMap, Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::ClientConfig;
use serde::Deserialize;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Where the relay listens, unless the worker is told another port.
pub const DEFAULT_PORT: u16 = 7311;

/// Requests on their way at once, of all calls; those that wait for a place count too. Each is a
/// connection to the controller, whose worker port has 1024 for all workers and all they do.
const MAX_REQUESTS: usize = 64;
/// Open connections at once, of all calls.
const MAX_CONNECTIONS: usize = 1024;
/// How long a caller has to send a request's head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the controller may take until its answer begins, from the last piece of the request's
/// body on. It gives up earlier itself: this is for one that is gone.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);
/// How long the bridge's address is taken for granted: Docker may be set up anew meanwhile.
const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// Why a call gets no address.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("the relay cannot listen on {at}: {source}")]
    Listen { at: SocketAddr, source: std::io::Error },
    #[error("the address of Docker's bridge is not known: {0}")]
    Bridge(String),
    #[error("the relay is closed")]
    Closed,
}

/// The network of Docker's bridge: its own address, which is this machine's, and its containers'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bridge {
    pub gateway: Ipv4Addr,
    /// The first address of the containers' network, and how many bits name it.
    pub network: Ipv4Addr,
    pub bits: u8,
}

impl Bridge {
    /// Whether `ip` is one of its containers, or this machine asking at the bridge's address.
    fn has(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(ip) = ip.to_canonical() else { return false };
        let mask = u32::MAX.checked_shl(32 - u32::from(self.bits.min(32))).unwrap_or(0);
        ip.to_bits() & mask == self.network.to_bits() & mask
    }

    /// Reads `docker network inspect --format '{{json .IPAM.Config}}'`.
    fn parse(json: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Pool {
            subnet: String,
            #[serde(default)]
            gateway: String,
        }
        let pools: Vec<Pool> = serde_json::from_str(json.trim()).map_err(|e| format!("Docker's answer: {e}"))?;
        // An IPv6 pool may stand beside the IPv4 one.
        let found = pools.iter().find_map(|pool| {
            let (network, bits) = pool.subnet.split_once('/')?;
            let network: Ipv4Addr = network.parse().ok()?;
            let bits: u8 = bits.parse().ok().filter(|b| (8..=30).contains(b))?;
            // Docker names no gateway where nobody chose one: it takes the first address.
            let gateway = pool.gateway.split('/').next().and_then(|g| g.parse().ok());
            let gateway = gateway.unwrap_or_else(|| Ipv4Addr::from_bits(network.to_bits().saturating_add(1)));
            Some(Self { gateway, network, bits })
        });
        found.filter(|b| b.has(b.gateway.into())).ok_or_else(|| "it has no IPv4 network".to_owned())
    }
}

/// Who may connect to a listener.
#[derive(Clone, Copy, Debug)]
enum Callers {
    Loopback,
    Bridge(Bridge),
}

impl Callers {
    fn admit(&self, ip: IpAddr) -> bool {
        match self {
            Self::Loopback => ip.to_canonical().is_loopback(),
            Self::Bridge(bridge) => bridge.has(ip),
        }
    }
}

/// A listener at work: where, and what ends it.
#[derive(Debug)]
struct Listening {
    at: SocketAddr,
    stop: CancellationToken,
}

/// The listener on the bridge, and when Docker was last asked about it.
#[derive(Debug)]
struct OnBridge {
    bridge: Bridge,
    listening: Listening,
    looked: Instant,
}

/// A worker's relay.
#[derive(Debug)]
pub struct Relay {
    /// The controller's worker port.
    controller: String,
    port: u16,
    /// The client side of the session that was welcomed last.
    tls: RwLock<Option<Arc<ClientConfig>>>,
    requests: Arc<Semaphore>,
    connections: Arc<Semaphore>,
    loopback: Mutex<Option<Listening>>,
    bridge: Mutex<Option<OnBridge>>,
    packages: Packages,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl Relay {
    /// A relay to `controller`'s worker port that will listen on `port`; 0 takes any free one. What
    /// its package mirror keeps goes to `data_dir`.
    #[must_use]
    pub fn new(controller: &str, port: u16, data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            controller: controller.to_owned(),
            port,
            tls: RwLock::new(None),
            requests: Arc::new(Semaphore::new(MAX_REQUESTS)),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            loopback: Mutex::new(None),
            bridge: Mutex::new(None),
            packages: Packages::new(data_dir),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        })
    }

    /// One with this mirror, and no controller.
    #[cfg(test)]
    pub(crate) fn mirroring(packages: Packages) -> Arc<Self> {
        let relay = Self::new("127.0.0.1:1", 0, Path::new("."));
        let mut relay = Arc::into_inner(relay).expect("nobody else has it yet");
        relay.packages = packages;
        Arc::new(relay)
    }

    /// The controller welcomed a session with `tls`: requests go out with it from now on.
    pub fn welcomed(&self, tls: Arc<ClientConfig>) {
        *self.tls.write().unwrap_or_else(PoisonError::into_inner) = Some(tls);
    }

    /// The relay's address for a command on this machine itself, `http://127.0.0.1:<port>`.
    ///
    /// # Errors
    /// The port cannot be listened on.
    pub async fn on_loopback(self: &Arc<Self>) -> Result<String, RelayError> {
        self.open()?;
        let mut loopback = self.loopback.lock().await;
        let at = if let Some(listening) = &*loopback {
            listening.at
        } else {
            let listening = self.listen(Ipv4Addr::LOCALHOST, Callers::Loopback).await?;
            loopback.insert(listening).at
        };
        Ok(format!("http://{at}"))
    }

    /// The relay's address for a container on Docker's bridge, `http://<gateway>:<port>`.
    ///
    /// # Errors
    /// Docker does not say where its bridge is, or its address cannot be listened on: it is not
    /// this machine's when the worker itself runs in a container beside those it starts.
    pub(crate) async fn on_bridge(self: &Arc<Self>, docker: &Docker) -> Result<String, RelayError> {
        self.open()?;
        let mut on_bridge = self.bridge.lock().await;
        if let Some(on) = on_bridge.as_ref().filter(|on| on.looked.elapsed() < LOOK_AGAIN) {
            return Ok(format!("http://{}", on.listening.at));
        }
        let args = ["network", "inspect", "bridge", "--format", "{{json .IPAM.Config}}"].map(str::to_owned);
        let ran = docker.run_ok("network inspect", &args).await.map_err(|e| RelayError::Bridge(e.to_string()))?;
        let bridge = Bridge::parse(&ran.stdout).map_err(RelayError::Bridge)?;
        if let Some(on) = on_bridge.as_mut().filter(|on| on.bridge == bridge) {
            on.looked = Instant::now();
            return Ok(format!("http://{}", on.listening.at));
        }
        if let Some(old) = on_bridge.take() {
            tracing::warn!(old = ?old.bridge, new = ?bridge, "Docker's bridge moved; the relay goes with it");
            old.listening.stop.cancel();
        }
        let listening = self.listen(bridge.gateway, Callers::Bridge(bridge)).await?;
        let on = on_bridge.insert(OnBridge { bridge, listening, looked: Instant::now() });
        Ok(format!("http://{}", on.listening.at))
    }

    /// The relay's address in a sandbox on the `proxy` network: that of the way out it has.
    #[must_use]
    pub fn through_the_proxy() -> String {
        format!("http://{RELAY_HOST}:{RELAY_PORT}")
    }

    fn open(&self) -> Result<(), RelayError> {
        if self.stop.is_cancelled() { Err(RelayError::Closed) } else { Ok(()) }
    }

    async fn listen(self: &Arc<Self>, ip: Ipv4Addr, callers: Callers) -> Result<Listening, RelayError> {
        let at = SocketAddr::from((ip, self.port));
        let wrong = |source| RelayError::Listen { at, source };
        let listener = TcpListener::bind(at).await.map_err(wrong)?;
        let at = listener.local_addr().map_err(wrong)?;
        let stop = self.stop.child_token();
        tracing::info!(%at, "relaying services to the calls on this machine");
        self.tasks.spawn(Arc::clone(self).accept(listener, callers, stop.clone()));
        Ok(Listening { at, stop })
    }

    async fn accept(self: Arc<Self>, listener: TcpListener, callers: Callers, stop: CancellationToken) {
        loop {
            let accepted = tokio::select! {
                () = stop.cancelled() => return,
                accepted = listener.accept() => accepted,
            };
            let (stream, from) = match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!(error = %e, "the relay could not accept a connection");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            // Linux takes a packet for any of its addresses on any of its interfaces, so a
            // neighbour in the network could route one to the bridge's.
            if !callers.admit(from.ip()) {
                tracing::warn!(%from, "the relay turned away a caller that is not on this machine");
                continue;
            }
            // Closed unanswered past the limit: the caller tries again.
            let Ok(permit) = Arc::clone(&self.connections).try_acquire_owned() else { continue };
            let (relay, stop) = (Arc::clone(&self), stop.clone());
            self.tasks.spawn(async move {
                let _permit = permit;
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = relay.serve(stream) => {}
                }
            });
        }
    }

    /// Serves one caller's connection to its end.
    pub async fn serve<S>(self: &Arc<Self>, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let service = hyper::service::service_fn(move |request| {
            let relay = Arc::clone(self);
            async move { Ok::<_, Infallible>(relay.answer(request).await) }
        });
        let connection = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEAD_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service);
        if let Err(e) = connection.await {
            tracing::debug!(error = %e, "a caller's connection to the relay ended");
        }
    }

    /// Where a container on Docker's bridge finds the package mirror, and the folder with the settings
    /// that send npm and pip there. None if there is no mirror for it: then they ask the registries.
    pub(crate) async fn packages_on_bridge(self: &Arc<Self>, docker: &Docker) -> Option<(String, PathBuf)> {
        let base = match self.on_bridge(docker).await {
            Ok(base) => base,
            Err(error) => {
                tracing::warn!(%error, "the package mirror's address could not be looked up");
                // A sandbox whose settings differ from those it was made with is made again.
                format!("http://{}", self.bridge.lock().await.as_ref().map(|on| on.listening.at)?)
            }
        };
        let settings = self.packages.settings_for(&base)?;
        Some((base, settings))
    }

    /// The package mirror's answer.
    async fn mirrored(&self, request: Request<Incoming>) -> Response<Answer> {
        let (head, body) = request.into_parts();
        let asked = match whole(body, MOST_ASKED).await {
            Ok(asked) => asked,
            Err(refusal) => return refusal.response(),
        };
        let answer = Box::pin(self.packages.answer(&head.method, &head.uri, &head.headers, asked)).await;
        let of_head = head.method == hyper::Method::HEAD;
        answer.map(|served| if of_head { Answer::Own(None) } else { served.into() })
    }

    async fn answer(&self, request: Request<Incoming>) -> Response<Answer> {
        if Packages::has(request.uri()) {
            return self.mirrored(request).await;
        }
        match Box::pin(self.pass(request)).await {
            Ok(response) => response,
            Err(refusal) => refusal.response(),
        }
    }

    /// Passes a request on to the controller, and its answer back.
    async fn pass(&self, request: Request<Incoming>) -> Result<Response<Answer>, Refusal> {
        let path = addressed(request.uri()).ok_or(Refusal {
            status: StatusCode::NOT_FOUND,
            code: "unknown_address",
            error: "no service is here: use the address in the variable, as it is, with a path behind it".to_owned(),
        })?;
        let unavailable = |code, error: String| Refusal { status: StatusCode::SERVICE_UNAVAILABLE, code, error };
        let Ok(permit) = Arc::clone(&self.requests).try_acquire_owned() else {
            return Err(unavailable("busy", format!("the worker passes on {MAX_REQUESTS} requests already")));
        };
        let tls = self.tls.read().unwrap_or_else(PoisonError::into_inner).clone();
        let tls = tls.ok_or_else(|| unavailable("no_controller", "the worker is not connected yet".to_owned()))?;
        let (mut head, body) = request.into_parts();
        head.uri = path;
        without_connection(&mut head.headers);
        head.headers.insert(HOST, HeaderValue::from_static(andaime_pki::CONTROLLER_NAME));
        let gone = |error: String| {
            tracing::warn!(%error, "the relay did not reach the controller");
            unavailable("no_controller", "the controller cannot be reached now; try again".to_owned())
        };
        let stream = crate::connect(&self.controller, tls).await.map_err(|e| gone(e.to_string()))?;
        let moved = Moved::now();
        let body = Upload { body, moved: moved.clone() };
        let ask = async {
            let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
            // It ends with the answer's body, or when that is dropped.
            self.tasks.spawn(async move {
                if let Err(e) = connection.await {
                    tracing::debug!(error = %e, "a connection of the relay to the controller ended");
                }
            });
            sender.send_request(Request::from_parts(head, body)).await
        };
        let response = match moved.wait(ask, ANSWER_TIMEOUT).await {
            Some(Ok(response)) => response,
            Some(Err(e)) => return Err(gone(e.to_string())),
            None => return Err(gone(format!("no answer within {} s", ANSWER_TIMEOUT.as_secs()))),
        };
        let (mut head, body) = response.into_parts();
        without_connection(&mut head.headers);
        Ok(Response::from_parts(head, Answer::Passed { body, _permit: permit }))
    }

    /// Ends every connection and stops listening.
    pub async fn close(&self) {
        self.stop.cancel();
        self.tasks.close();
        if tokio::time::timeout(Duration::from_secs(5), self.tasks.wait()).await.is_err() {
            tracing::warn!("some connections of the relay did not end in time");
        }
    }
}

/// The head of a request that reached the egress proxy, if it is meant for the relay: one with an
/// address of a call as its path, sent to the proxy as to a server. A client that sends everything
/// to its proxy writes the whole URL, which becomes that path.
pub(crate) fn for_the_relay(head: &[u8]) -> Option<Vec<u8>> {
    let end = head.windows(2).position(|w| w == b"\r\n")?;
    let (line, rest) = head.split_at_checked(end)?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    let path = target.strip_prefix(Relay::through_the_proxy().as_str()).unwrap_or(target);
    addressed(&path.parse().ok()?)?;
    let mut head = format!("{method} {path} {version}").into_bytes();
    head.extend_from_slice(rest);
    Some(head)
}

/// Where a request goes at the controller, if its path is a call's address: `/<token>/<service>`
/// and whatever follows. An absolute URL is none.
fn addressed(uri: &Uri) -> Option<Uri> {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return None;
    }
    let mut parts = uri.path().strip_prefix('/')?.splitn(3, '/');
    let (token, service) = (parts.next()?, parts.next()?);
    if !is_service_token(token) || !is_service_name(service) {
        return None;
    }
    format!("{SERVICE_PATH}{}", uri.path_and_query()?).parse().ok()
}

/// Takes out what is about one connection only: the next one has its own.
fn without_connection(headers: &mut HeaderMap) {
    let named: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    let own = [
        "connection",
        "expect",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    for name in own.into_iter().chain(named.iter().map(String::as_str)) {
        // `Connection: content-length` is no reason to forget how long the body is.
        if name != "content-length" {
            headers.remove(name);
        }
    }
}

/// An answer of the relay itself, as short JSON like the controller's.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    code: &'static str,
    error: String,
}

impl Refusal {
    fn response(self) -> Response<Answer> {
        let body = serde_json::json!({"error": self.error, "code": self.code, "from": "andaime"}).to_string();
        let mut response = Response::new(Answer::Own(Some(body.into())));
        *response.status_mut() = self.status;
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("5"));
        }
        response
    }
}

/// When a piece of a request's body went by last. A long upload may take as long as it moves.
#[derive(Clone)]
struct Moved(Arc<StdMutex<Instant>>);

impl Moved {
    fn now() -> Self {
        Self(Arc::new(StdMutex::new(Instant::now())))
    }

    fn last(&self) -> Instant {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What `ask` ends with, or `None` once nothing has moved for `within`.
    async fn wait<T>(&self, ask: impl Future<Output = T>, within: Duration) -> Option<T> {
        let mut ask = std::pin::pin!(ask);
        loop {
            if let Ok(done) = tokio::time::timeout_at(self.last() + within, ask.as_mut()).await {
                return Some(done);
            }
            if self.last() + within <= Instant::now() {
                return None;
            }
        }
    }
}

/// The body of a request on its way to the controller.
struct Upload {
    body: Incoming,
    moved: Moved,
}

impl Body for Upload {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.body).poll_frame(cx);
        if polled.is_ready() {
            *this.moved.0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A request's body as a whole, if it is no longer than `most`.
async fn whole(mut body: Incoming, most: usize) -> Result<Bytes, Refusal> {
    let refusal = |status, code, error: String| Refusal { status, code, error };
    let mut all = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.map_err(|e| refusal(StatusCode::BAD_REQUEST, "broken_request", e.to_string()))?;
        if let Ok(piece) = frame.into_data() {
            all.extend_from_slice(&piece);
        }
        if all.len() > most {
            let error = format!("the request is longer than {most} bytes");
            return Err(refusal(StatusCode::PAYLOAD_TOO_LARGE, "too_long", error));
        }
    }
    Ok(all.into())
}

/// Why the body of an answer broke off.
type Broken = Box<dyn std::error::Error + Send + Sync>;

/// The body of an answer: the relay's own, or the controller's as it comes.
pub(crate) enum Answer {
    Own(Option<Bytes>),
    Passed {
        body: Incoming,
        _permit: OwnedSemaphorePermit,
    },
    /// A file of the package mirror as it is read, and how much of it is left, if that is known.
    Mirrored {
        pieces: mpsc::Receiver<Result<Bytes, Missed>>,
        left: Option<u64>,
    },
}

impl From<Served> for Answer {
    fn from(served: Served) -> Self {
        match served {
            Served::Whole(bytes) => Self::Own(Some(bytes)),
            Served::Pieces(pieces, length) => Self::Mirrored { pieces, left: length },
        }
    }
}

impl Body for Answer {
    type Data = Bytes;
    type Error = Broken;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Broken>>> {
        match self.get_mut() {
            Self::Own(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
            Self::Passed { body, .. } => Pin::new(body).poll_frame(cx).map_err(Broken::from),
            Self::Mirrored { pieces, left } => pieces.poll_recv(cx).map(|piece| {
                let piece = piece?.map_err(Broken::from);
                if let (Some(left), Ok(piece)) = (left.as_mut(), &piece) {
                    *left = left.saturating_sub(piece.len() as u64);
                }
                Some(piece.map(Frame::data))
            }),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Own(bytes) => bytes.is_none(),
            Self::Passed { body, .. } => body.is_end_stream(),
            Self::Mirrored { left, .. } => *left == Some(0),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Own(bytes) => SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64)),
            Self::Passed { body, .. } => body.size_hint(),
            Self::Mirrored { left, .. } => left.map_or_else(SizeHint::default, SizeHint::with_exact),
        }
    }
}

/// A connection some of which was read already: that comes first again.
pub(crate) struct Rewound<S> {
    pub(crate) first: Vec<u8>,
    pub(crate) rest: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewound<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if self.first.is_empty() {
            return Pin::new(&mut self.rest).poll_read(cx, buf);
        }
        let n = self.first.len().min(buf.remaining());
        let now: Vec<u8> = self.first.drain(..n).collect();
        buf.put_slice(&now);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewound<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.rest).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.rest).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.rest).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// What the relay at `base` answers to `request`, without a controller behind it.
    async fn ask(base: &str, request: &str) -> String {
        let at = base.strip_prefix("http://").unwrap();
        let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[test]
    fn the_bridge_is_what_docker_says_it_is() {
        let usual = Bridge::parse(r#"[{"Subnet":"172.17.0.0/16","Gateway":"172.17.0.1"}]"#).unwrap();
        assert_eq!((usual.gateway, usual.bits), (Ipv4Addr::new(172, 17, 0, 1), 16));
        let mixed = r#"[{"Subnet":"fd00::/64","Gateway":"fd00::1"},{"Subnet":"10.200.4.0/22"}]"#;
        let mixed = Bridge::parse(mixed).unwrap();
        assert_eq!(mixed.gateway, Ipv4Addr::new(10, 200, 4, 1), "the first address where none is named");
        for bad in ["", "null", "[]", r#"[{"Subnet":"fd00::/64"}]"#, r#"[{"Subnet":"0.0.0.0/0"}]"#] {
            assert!(Bridge::parse(bad).is_err(), "{bad}");
        }
        let elsewhere = r#"[{"Subnet":"172.17.0.0/16","Gateway":"192.0.2.1"}]"#;
        assert!(Bridge::parse(elsewhere).is_err(), "a gateway outside its own network");
    }

    #[test]
    fn only_this_machine_and_its_containers_are_callers() {
        let bridge = Bridge::parse(r#"[{"Subnet":"172.17.0.0/16","Gateway":"172.17.0.1"}]"#).unwrap();
        let on_bridge = Callers::Bridge(bridge);
        for (ip, good) in [
            ("172.17.0.1", true),
            ("172.17.3.9", true),
            ("::ffff:172.17.3.9", true),
            ("172.18.0.2", false),
            ("192.0.2.7", false),
            ("127.0.0.1", false),
            ("fd00::2", false),
        ] {
            assert_eq!(on_bridge.admit(ip.parse().unwrap()), good, "{ip}");
        }
        assert!(Callers::Loopback.admit("127.0.0.1".parse().unwrap()));
        assert!(!Callers::Loopback.admit("172.17.0.2".parse().unwrap()));
    }

    #[test]
    fn only_an_address_of_a_call_is_passed_on() {
        let to = |uri: &str| addressed(&uri.parse().unwrap()).map(|u| u.to_string());
        assert_eq!(to("/x_1.code/api/v1/a%20b?c=d").unwrap(), "/v1/service/x_1.code/api/v1/a%20b?c=d");
        assert_eq!(to("/x_1.code/api").unwrap(), "/v1/service/x_1.code/api");
        // The path stays as it came: the controller decides about it.
        assert_eq!(to("/x_1.code/api/../../git/x").unwrap(), "/v1/service/x_1.code/api/../../git/x");
        for bad in
            ["/", "/x_1.code", "/x_1.code/", "/x%5f1/api/", "/x_1.code/Api/", "/../git/x", "http://h/x_1.c/api", "*"]
        {
            assert_eq!(to(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_egress_proxy_knows_what_is_for_the_relay() {
        let given = |line: &str| {
            let head = format!("{line}\r\nHost: x\r\n\r\n");
            for_the_relay(head.as_bytes()).map(|h| String::from_utf8(h).unwrap())
        };
        let want = "GET /x_1.code/api/v1?a=b HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(given("GET /x_1.code/api/v1?a=b HTTP/1.1").unwrap(), want);
        assert_eq!(given("GET http://127.0.0.1:3128/x_1.code/api/v1?a=b HTTP/1.1").unwrap(), want);
        for other in [
            "GET / HTTP/1.1",
            "GET http://example.com/x_1.code/api HTTP/1.1",
            "GET http://127.0.0.1:80/x_1.code/api HTTP/1.1",
            "CONNECT example.com:443 HTTP/1.1",
        ] {
            assert_eq!(given(other), None, "{other}");
        }
    }

    #[test]
    fn what_is_about_the_connection_stays_behind() {
        let mut headers = HeaderMap::new();
        for (name, value) in
            [("connection", "close, x-hop, Content-Length"), ("x-hop", "1"), ("content-length", "3"), ("accept", "a")]
        {
            headers.insert(name, HeaderValue::from_static(value));
        }
        without_connection(&mut headers);
        let mut left: Vec<&str> = headers.keys().map(hyper::header::HeaderName::as_str).collect();
        left.sort_unstable();
        assert_eq!(left, ["accept", "content-length"]);
    }

    #[tokio::test]
    async fn it_listens_on_loopback_once_and_answers_in_json() {
        let dir = tempfile::tempdir().unwrap();
        let relay = Relay::new("127.0.0.1:1", 0, dir.path());
        let base = relay.on_loopback().await.unwrap();
        assert!(base.starts_with("http://127.0.0.1:"), "{base}");
        assert_eq!(relay.on_loopback().await.unwrap(), base);

        let nowhere = ask(&base, "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
        assert!(nowhere.starts_with("HTTP/1.1 404 ") && nowhere.contains(r#""from":"andaime""#), "{nowhere}");
        let absolute =
            "GET http://example.com/x_1.code/api/v1 HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n";
        assert!(ask(&base, absolute).await.starts_with("HTTP/1.1 404 "), "it is no proxy");
        let early = ask(&base, "GET /x_1.code/api/v1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
        assert!(early.starts_with("HTTP/1.1 503 ") && early.contains("not connected yet"), "{early}");

        relay.close().await;
        assert!(tokio::net::TcpStream::connect(base.strip_prefix("http://").unwrap()).await.is_err());
        assert!(matches!(relay.on_loopback().await, Err(RelayError::Closed)));
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_may_take_as_long_as_it_moves() {
        let (minute, moved) = (Duration::from_secs(60), Moved::now());
        let upload = async {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_secs(50)).await;
                *moved.0.lock().unwrap() = Instant::now();
            }
            tokio::time::sleep(Duration::from_secs(50)).await;
            "answered"
        };
        assert_eq!(moved.wait(upload, minute).await, Some("answered"), "300 s, never 60 without a piece");
        let begun = Instant::now();
        *moved.0.lock().unwrap() = begun;
        assert_eq!(moved.wait(std::future::pending::<()>(), minute).await, None);
        assert_eq!(begun.elapsed(), minute);
    }

    #[tokio::test]
    async fn a_connection_begins_with_what_was_read_of_it() {
        let (mut far, near) = tokio::io::duplex(64);
        far.write_all(b" world").await.unwrap();
        drop(far);
        let mut text = String::new();
        Rewound { first: b"hello".to_vec(), rest: near }.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "hello world");
    }
}
