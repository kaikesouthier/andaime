//! The go-between: what arrives from a worker's relay, held against the call, the project and the
//! rules, and passed on with the key.

use super::allow::Path;
use super::counts::Fate;
use super::key::Key;
use super::settings::Service;
use super::{Ready, Services, Times, headers};
use crate::reading::{PAGES, Who};
use andaime_core::Mask;
use andaime_pki::PinnedCertVerifier;
use andaime_proto::{HELPER_PATH, PLACE_PATH, SERVICE_PATH};
use andaime_store::{ExecRow, ExecState, now_ms};
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::header::{ALLOW, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// The window of `per_minute`.
const MINUTE: Duration = Duration::from_secs(60);
/// The largest body whose length its sender does not say: it is held in memory until it is whole.
const MAX_HELD: usize = 16 << 20;

/// Why a request was not passed on, as the caller reads it.
#[derive(Debug)]
pub(super) struct Refusal {
    status: StatusCode,
    /// A word for programs.
    code: &'static str,
    /// What is wrong and what to do about it.
    error: String,
    /// What is allowed, where that is the question.
    allowed: Option<Vec<String>>,
    retry_after: Option<u64>,
}

impl Refusal {
    pub(super) fn new(status: StatusCode, code: &'static str, error: impl Into<String>) -> Self {
        Self { status, code, error: error.into(), allowed: None, retry_after: None }
    }

    pub(super) fn retry_after(self, secs: u64) -> Self {
        Self { retry_after: Some(secs), ..self }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.error, "code": self.code, "from": "andaime"});
        if let (Some(allowed), Some(body)) = (self.allowed, body.as_object_mut()) {
            body.insert("allowed".into(), allowed.into());
        }
        let mut response = answer(self.status, &body);
        if let Some(secs) = self.retry_after {
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(secs));
        }
        response
    }
}

/// A short JSON answer of the go-between itself.
fn answer(status: StatusCode, body: &Value) -> Response {
    (status, axum::Json(body)).into_response()
}

/// The way to one service: its connections and its rate.
pub(super) struct Client {
    http: reqwest::Client,
    /// When the requests of the last minute were passed on; only kept with a `per_minute`.
    recent: Mutex<VecDeque<Instant>>,
    /// The turns of those on their way, with an `at_once`.
    turns: Option<Arc<Semaphore>>,
}

impl Client {
    pub(super) fn new(service: &Service, times: &Times) -> Result<Self, String> {
        let mut http = reqwest::Client::builder()
            // The key goes to the service itself: past no proxy of the environment, and to no
            // address a redirect names. The caller gets the redirect and asks again, if it may.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // It would ask for packed answers and unpack them, whatever the caller asked for.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            // Many servers, Proxmox too, close a connection that is idle for 5 s; a request sent just
            // then would be lost.
            .pool_idle_timeout(Duration::from_secs(4))
            .connect_timeout(times.connect)
            .http1_only();
        if let Some(sha256) = &service.cert_sha256 {
            let tls = PinnedCertVerifier::new(sha256).client_config().map_err(|e| e.to_string())?;
            http = http.tls_backend_preconfigured(tls);
        }
        let turns = service.at_once.map(|n| Arc::new(Semaphore::new(usize::try_from(n).unwrap_or(usize::MAX))));
        Ok(Self { http: http.build().map_err(|e| why(&e))?, recent: Mutex::default(), turns })
    }

    /// Takes one of the `per_minute` requests, or says in how many seconds there is one again.
    fn take(&self, per_minute: Option<u32>) -> Result<(), u64> {
        let Some(max) = per_minute else { return Ok(()) };
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        while recent.front().is_some_and(|at| now.duration_since(*at) >= MINUTE) {
            recent.pop_front();
        }
        if recent.len() < usize::try_from(max).unwrap_or(usize::MAX) {
            recent.push_back(now);
            return Ok(());
        }
        let free = recent.front().map_or(MINUTE, |at| MINUTE.saturating_sub(now.duration_since(*at)));
        Err(free.as_secs() + 1)
    }
}

/// The requests on their way to a service, by call. A place is tidied up only once those of its
/// call have been answered: one still on its way could make something in it afterwards.
#[derive(Default)]
pub(super) struct Flights {
    by_call: Arc<Mutex<HashMap<String, usize>>>,
    /// Told when the last one of a call ends, and when a call gives its place back: there may be
    /// a place to tidy up.
    pub(super) ended: Arc<Notify>,
}

pub(super) struct Flight {
    by_call: Arc<Mutex<HashMap<String, usize>>>,
    ended: Arc<Notify>,
    exec_id: String,
}

impl Flights {
    fn begin(&self, exec_id: &str) -> Flight {
        *self.by_call.lock().unwrap_or_else(PoisonError::into_inner).entry(exec_id.to_owned()).or_default() += 1;
        Flight { by_call: Arc::clone(&self.by_call), ended: Arc::clone(&self.ended), exec_id: exec_id.to_owned() }
    }

    pub(super) fn any(&self, exec_id: &str) -> bool {
        self.by_call.lock().unwrap_or_else(PoisonError::into_inner).contains_key(exec_id)
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut flights = self.by_call.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = flights.get_mut(&self.exec_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                flights.remove(&self.exec_id);
                self.ended.notify_one();
            }
        }
    }
}

/// When a piece of a request's body went by last. A long upload may take as long as it moves.
#[derive(Clone)]
struct Moved(Arc<Mutex<Instant>>);

impl Moved {
    fn now() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn last(&self) -> Instant {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// What `ask` ends with, or `None` once nothing has moved for `within`.
    async fn wait<T>(&self, ask: impl Future<Output = T>, within: Duration) -> Option<T> {
        let mut ask = std::pin::pin!(ask);
        loop {
            let until = self.last() + within;
            if let Ok(done) = tokio::time::timeout_at(until, ask.as_mut()).await {
                return Some(done);
            }
            if self.last() + within <= Instant::now() {
                return None;
            }
        }
    }
}

/// A request that may be passed on.
struct Checked {
    /// Held until its answer has ended.
    turn: Option<OwnedSemaphorePermit>,
    url: url::Url,
    key: Key,
    headers: HeaderMap,
    body: reqwest::Body,
    moved: Moved,
}

impl Services {
    /// Answers a request that arrived on the worker port at [`SERVICE_PATH`], from `worker`.
    pub async fn answer(self: &Arc<Self>, worker: &str, request: Request) -> Response {
        let path = request.uri().path();
        let parts = path.strip_prefix(SERVICE_PATH).and_then(|p| p.strip_prefix('/')).and_then(|p| p.split_once('/'));
        let Some((token, rest)) = parts else {
            return unknown_address().into_response();
        };
        let (name, below) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
        let (token, name, below) = (token.to_owned(), name.to_owned(), below.to_owned());
        // Boxed: with what it passes on it is large, and most of the worker port's requests are not
        // of this kind.
        match Box::pin(self.pass(worker, &token, &name, &below, request)).await {
            Ok(response) => response,
            Err(refusal) => {
                tracing::info!(%worker, service = %name, code = refusal.code, "a service's request was not passed on");
                refusal.into_response()
            }
        }
    }

    async fn pass(
        self: &Arc<Self>,
        worker: &str,
        token: &str,
        name: &str,
        below: &str,
        request: Request,
    ) -> Result<Response, Refusal> {
        let refused = |refusal| {
            self.counts.add(name, Fate::Refused, None);
            Err(refusal)
        };
        let Some(exec_id) = self.tokens.call(token) else { return refused(unknown_address()) };
        // Begun before the call is looked up: whoever finds the call ended from now on sees this
        // request, or this request finds the call ended.
        let flight = self.flights.begin(exec_id);
        let call = match self.open_call(exec_id, worker).await {
            Ok(call) => call,
            Err(refusal) => return refused(refusal),
        };
        let project = self.project_of(exec_id).await.unwrap_or_default();
        if name == PAGES
            && let Some(reader) = self.reading.of(&project)
        {
            let who = Who { project, by: call.requested_by };
            let asked = (request.method(), below, request.uri().query());
            return Ok(reader.answer(&who, token, asked).await);
        }
        let Some(ready) = self.ready.get(name).filter(|r| r.service.projects.contains(&project)) else {
            let names: Vec<&str> = self.of(&project).map(|r| r.service.name.as_str()).collect();
            return refused(Refusal::new(
                StatusCode::NOT_FOUND,
                "no_such_service",
                format!("this project has no service `{name}`; it has: {}", names.join(", ")),
            ));
        };
        let user = Some((call.requested_by.as_str(), project.as_str()));
        let refused = |refusal| {
            self.counts.add(name, Fate::Refused, user);
            Err(refusal)
        };
        if ready.places.lost(exec_id).await {
            return refused(Refusal::new(
                StatusCode::CONFLICT,
                "place_taken_back",
                "this call's worker was away for so long that its place was given back; start again in a new call",
            ));
        }
        if below.strip_prefix('/') == Some(PLACE_PATH) {
            drop(flight);
            return self.place(ready, &call, request.method()).await;
        }
        if below.strip_prefix('/') == Some(HELPER_PATH) {
            return helper(&ready.service).await;
        }
        let method = request.method().clone();
        let checked = match self.check(ready, &call, below, request).await {
            Ok(checked) => checked,
            Err(refusal) if refusal.status.is_server_error() => {
                self.counts.add(name, Fate::Failed, user);
                return Err(refusal);
            }
            Err(refusal) => return refused(refusal),
        };
        let sent = self.send(ready, method, checked, flight).await;
        self.counts.add(name, if sent.is_ok() { Fate::Allowed } else { Fate::Failed }, user);
        sent
    }

    /// The call `exec_id`, if it runs on `worker` now.
    async fn open_call(&self, exec_id: &str, worker: &str) -> Result<ExecRow, Refusal> {
        let row = self.store.exec(exec_id).await.map_err(|e| {
            tracing::warn!(exec = %exec_id, error = %e, "could not read the call of a request to a service");
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "try_again", "the call could not be looked up").retry_after(5)
        })?;
        match row {
            Some(row) if row.worker_id == worker && row.state == ExecState::Sent => Ok(row),
            Some(row) if row.worker_id == worker => Err(Refusal::new(
                StatusCode::FORBIDDEN,
                "call_ended",
                "this address was made for a call that has ended; each call gets its own in the variable",
            )),
            _ => Err(unknown_address()),
        }
    }

    /// Holds a request against the rules, and makes what is sent of it.
    async fn check(&self, ready: &Ready, call: &ExecRow, below: &str, request: Request) -> Result<Checked, Refusal> {
        let service = &ready.service;
        let path = Path::parse(below).map_err(|problem| {
            Refusal::new(StatusCode::BAD_REQUEST, "bad_path", format!("{problem}: write the path plainly"))
        })?;
        let method = request.method();
        if !service.allow.iter().any(|rule| rule.allows(method, &path)) {
            return Err(Refusal {
                allowed: Some(service.allow.iter().map(ToString::to_string).collect()),
                ..Refusal::new(
                    StatusCode::FORBIDDEN,
                    "not_allowed",
                    format!("{method} {} is not allowed on `{}`", path.sent(), service.name),
                )
            });
        }
        let url = target(&service.url, &path, request.uri().query()).ok_or_else(|| {
            Refusal::new(StatusCode::BAD_REQUEST, "bad_path", "the path does not stay what it is in a URL")
        })?;
        let too_large = || {
            Refusal::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                format!("a request to `{}` may have at most {} KB", service.name, service.max_body / 1024),
            )
        };
        let length = request.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
        if length.is_some_and(|n| n > service.max_body) {
            return Err(too_large());
        }
        let key = service.key.read(&self.env).await.map_err(|problem| {
            tracing::warn!(service = %service.name, %problem, "a service cannot be used: it has no key");
            let text = format!("`{}` has no key now: only the owner can fix that", service.name);
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "no_key", text)
        })?;
        let (head, body) = request.into_parts();
        let mut headers = headers::to_service(&head.headers, &key.name, &key.value);
        let moved = Moved::now();
        let body = match length {
            Some(0) => reqwest::Body::from(Bytes::new()),
            Some(_) => {
                let moved = moved.clone();
                reqwest::Body::wrap_stream(body.into_data_stream().inspect(move |_| moved.note()))
            }
            // Its sender did not say how long it is, and not every service takes one like that.
            None => {
                let most = service.max_body.min(MAX_HELD);
                let whole = tokio::time::timeout(self.times.answer, axum::body::to_bytes(body, most));
                let slow =
                    |_| Refusal::new(StatusCode::REQUEST_TIMEOUT, "body_too_slow", "the body did not end in time");
                let too_long = |_| {
                    if most == service.max_body {
                        return too_large();
                    }
                    let text = format!(
                        "a body of more than {} KB has to say how long it is: send it with Content-Length",
                        most / 1024
                    );
                    Refusal::new(StatusCode::LENGTH_REQUIRED, "length_required", text)
                };
                whole.await.map_err(slow)?.map_err(too_long)?.into()
            }
        };
        if let Some(n) = length {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(n));
        }
        // Last: only a request that nothing but the service itself can refuse now counts.
        let turn = self.within_limits(ready, call).await?;
        Ok(Checked { turn, url, key, headers, body, moved })
    }

    /// Counts a request against the limits of its service, and holds its turn among those on their
    /// way.
    async fn within_limits(&self, ready: &Ready, call: &ExecRow) -> Result<Option<OwnedSemaphorePermit>, Refusal> {
        let service = &ready.service;
        let over = |code, limit: String, secs: u64| {
            let text = format!("`{}` takes {limit} from all its users together; ask again in {secs} s", service.name);
            Refusal::new(StatusCode::TOO_MANY_REQUESTS, code, text).retry_after(secs)
        };
        let mut turn = None;
        if let Some(turns) = &ready.client.turns {
            turn = Arc::clone(turns).try_acquire_owned().ok();
            if turn.is_none() {
                let waited = tokio::time::timeout(self.times.turn, Arc::clone(turns).acquire_owned()).await;
                let most = service.at_once.unwrap_or_default();
                let waited = waited.ok().and_then(Result::ok);
                turn = Some(waited.ok_or_else(|| over("too_many_at_once", format!("{most} requests at once"), 5))?);
                // Its call may have ended meanwhile.
                self.open_call(&call.id, &call.worker_id).await?;
            }
        }
        ready.client.take(service.per_minute).map_err(|secs| {
            over("too_many", format!("{} requests a minute", service.per_minute.unwrap_or_default()), secs)
        })?;
        self.counts.take_today(&service.name, service.per_day, now_ms()).map_err(|secs| {
            let most = service.per_day.unwrap_or_default();
            over("too_many_today", format!("{most} requests a day (from midnight UTC)"), secs)
        })?;
        if service.per_day.is_some() {
            // Before it goes: a controller that is killed must not start the day again.
            self.counts.save(&self.store).await;
        }
        Ok(turn)
    }

    /// Sends a request and passes the answer back.
    async fn send(&self, ready: &Ready, method: Method, checked: Checked, flight: Flight) -> Result<Response, Refusal> {
        let name = ready.service.name.clone();
        let Checked { turn, url, key, headers, body, moved } = checked;
        let request = ready.client.http.request(method, url).headers(headers).body(body);
        let within = self.times.answer;
        // A task of its own: once a request is out it is waited for, also when its caller is gone,
        // because the place of the caller is only tidied up after it.
        let sent = tokio::spawn(async move {
            moved.note();
            let sent = moved.wait(request.send(), within).await;
            drop(flight);
            (sent, turn)
        });
        let failed = |status, code, text: String| {
            tracing::warn!(service = %name, problem = %text, "a service did not answer");
            Err(Refusal::new(status, code, format!("`{name}` did not answer: {text}")))
        };
        let (response, turn) = match sent.await {
            Ok((Some(Ok(response)), turn)) => (response, turn),
            Ok((Some(Err(e)), _)) => {
                let status = if e.is_timeout() { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
                return failed(status, "service_failed", key.mask.text(&why(&e)));
            }
            Ok((None, _)) => {
                let text = format!("nothing came within {} s", within.as_secs());
                return failed(StatusCode::GATEWAY_TIMEOUT, "service_timed_out", text);
            }
            Err(e) => return failed(StatusCode::BAD_GATEWAY, "service_failed", e.to_string()),
        };
        let packed = |v: &HeaderValue| !v.as_bytes().eq_ignore_ascii_case(b"identity");
        if response.headers().get_all(CONTENT_ENCODING).iter().any(packed) {
            let text = "its answer is compressed although it was asked not to, so it cannot be checked".to_owned();
            return failed(StatusCode::BAD_GATEWAY, "service_failed", text);
        }
        let status = response.status();
        let headers = headers::to_caller(response.headers(), &ready.service.answer_headers, &key.mask);
        let body = without_key(response.bytes_stream(), key.mask, self.times.idle).map(move |piece| {
            // Kept for as long as the answer is on its way.
            let _turn = &turn;
            piece
        });
        let mut out = Response::new(Body::from_stream(body));
        *out.status_mut() = status;
        *out.headers_mut() = headers;
        Ok(out)
    }

    /// `GET` or `DELETE` of [`PLACE_PATH`].
    async fn place(&self, ready: &Ready, call: &ExecRow, method: &Method) -> Result<Response, Refusal> {
        let service = &ready.service;
        if service.places.is_empty() {
            let text = format!("`{}` has no places: use it as it is", service.name);
            return Err(Refusal::new(StatusCode::NOT_FOUND, "no_places", text));
        }
        match *method {
            Method::GET if !service.workers.is_empty() && !service.workers.contains(&call.worker_id) => {
                let text = format!(
                    "what is made on `{}` cannot be reached from the worker this command runs on. The machine tries a \
                     test where it can: call `prove`, or `try_test` if you write one",
                    service.name
                );
                self.counts.add(&service.name, Fate::Refused, None);
                Err(Refusal::new(StatusCode::FORBIDDEN, "not_from_here", text))
            }
            Method::GET => {
                let place = ready.places.take(self, service, call).await?;
                Ok(answer(StatusCode::OK, &place))
            }
            Method::DELETE => {
                let given_back = ready.places.give_back(&self.store, &call.id).await?;
                self.flights.ended.notify_one();
                Ok(answer(StatusCode::OK, &json!({"given_back": given_back})))
            }
            _ => {
                let text = format!("{PLACE_PATH} takes GET, for a place, and DELETE, to give it back");
                let mut response = Refusal::new(StatusCode::METHOD_NOT_ALLOWED, "bad_method", text).into_response();
                response.headers_mut().insert(ALLOW, HeaderValue::from_static("GET, DELETE"));
                Ok(response)
            }
        }
    }
}

/// The file that does the usual with `service`, as it is now.
async fn helper(service: &Service) -> Result<Response, Refusal> {
    let Some(file) = &service.helper else {
        let text = format!("`{}` has no ready program: use it by its own interface", service.name);
        return Err(Refusal::new(StatusCode::NOT_FOUND, "no_helper", text));
    };
    let text = tokio::fs::read_to_string(file).await.map_err(|e| {
        tracing::warn!(service = %service.name, file = %file.display(), error = %e, "could not read a service's helper");
        Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "try_again", "the program could not be read").retry_after(30)
    })?;
    Ok(([(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

fn unknown_address() -> Refusal {
    Refusal::new(
        StatusCode::FORBIDDEN,
        "unknown_address",
        "this address was not made for a call that runs here; use the one in the variable, as it is now",
    )
}

/// `path` below the address of the service, if a URL keeps it as it was checked.
fn target(service: &url::Url, path: &Path, query: Option<&str>) -> Option<url::Url> {
    let whole = format!("{}{}", service.path().trim_end_matches('/'), path.sent());
    let mut url = service.clone();
    url.set_path(&whole);
    url.set_query(query);
    (url.path() == whole && url.host() == service.host()).then_some(url)
}

/// A service's answer, piece by piece, without the key. It ends in an error, which cuts the
/// caller's connection, if the service falls silent.
fn without_key(
    body: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    mask: Mask,
    idle: Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    futures::stream::unfold(Some((Box::pin(body), mask)), move |state| async move {
        let (mut body, mut mask) = state?;
        loop {
            match tokio::time::timeout(idle, body.next()).await {
                Ok(Some(Ok(piece))) => {
                    let piece = mask.push(&piece);
                    if !piece.is_empty() {
                        return Some((Ok(piece.into()), Some((body, mask))));
                    }
                }
                Ok(None) => {
                    let rest = mask.finish();
                    return (!rest.is_empty()).then(|| (Ok(rest.into()), None));
                }
                Ok(Some(Err(e))) => return Some((Err(std::io::Error::other(why(&e))), None)),
                Err(_) => {
                    let silent = std::io::Error::new(std::io::ErrorKind::TimedOut, "the service fell silent");
                    return Some((Err(silent), None));
                }
            }
        }
    })
}

/// An error with its causes: "error sending request" alone says nothing. Without the address.
fn why(error: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut next: Option<&dyn std::error::Error> = std::error::Error::source(error);
    while let Some(e) = next {
        let text = e.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        next = e.source();
    }
    if parts.is_empty() { "the request failed".to_owned() } else { parts.join(": ") }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn the_path_goes_below_the_address_of_the_service() {
        let target = |base: &str, path: &str, query: Option<&str>| {
            target(&base.parse().unwrap(), &Path::parse(path).unwrap(), query).map(|u| u.to_string())
        };
        assert_eq!(target("https://h:8006", "/a/b", Some("c=d")).unwrap(), "https://h:8006/a/b?c=d");
        assert_eq!(target("https://h/v2/", "/a%3Bb", None).unwrap(), "https://h/v2/a%3Bb");
        assert_eq!(target("https://h/v2", "", None).unwrap(), "https://h/v2/");
    }

    #[tokio::test(start_paused = true)]
    async fn the_rate_is_that_of_the_last_minute() {
        let client = Client { http: reqwest::Client::new(), recent: Mutex::default(), turns: None };
        assert!((0..1000).all(|_| client.take(None).is_ok()));
        assert!(client.take(Some(2)).is_ok());
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(client.take(Some(2)).is_ok());
        assert_eq!(client.take(Some(2)), Err(41));
        tokio::time::advance(Duration::from_secs(41)).await;
        assert!(client.take(Some(2)).is_ok());
        assert_eq!(client.take(Some(2)), Err(20), "a refused one does not count");
    }

    #[tokio::test]
    async fn a_flight_is_seen_until_it_ends() {
        let flights = Flights::default();
        let (one, two) = (flights.begin("a"), flights.begin("a"));
        drop(one);
        assert!(flights.any("a") && !flights.any("b"));
        drop(two);
        assert!(!flights.any("a"));
        flights.ended.notified().await;
    }
}
