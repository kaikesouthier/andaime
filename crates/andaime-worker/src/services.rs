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

mod address;
mod answer;
mod callers;
mod upload;

pub(crate) use address::{Rewound, for_the_relay};
pub(crate) use answer::Answer;
pub use callers::Bridge;

use crate::docker::Docker;
use crate::egress::{RELAY_HOST, RELAY_PORT};
use crate::packages::{MOST_ASKED, Packages};
use address::{addressed, without_connection};
use answer::Refusal;
use callers::Callers;
use hyper::body::Incoming;
use hyper::header::{HOST, HeaderValue};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::ClientConfig;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use upload::{Moved, Upload, whole};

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

    /// Lets go of the package mirror's oldest files when the disk needs the room.
    pub(crate) async fn trim_packages(&self) {
        self.packages.trim().await;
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

#[cfg(test)]
#[path = "services_tests.rs"]
mod tests;
