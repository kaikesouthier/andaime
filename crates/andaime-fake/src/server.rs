//! The HTTP side: routes, the key check, the bounds, and the response bodies (an SSE stream
//! paced as the plan says, or one JSON object).

use crate::answer::Meta;
use crate::engine::{self, Compiled, Cut, Decision, Engine, Plan, Refusal};
use crate::request::View;
use crate::script::Script;
use crate::stats::{Outcome, Recorder, Served, Stats};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long a cut waits after the last bytes before it, so they reach the client: a connection
/// that breaks mid-answer has delivered what came before the break.
const CUT_DELAY: Duration = Duration::from_millis(50);

/// The state every handler shares.
pub(crate) struct Shared {
    pub(crate) key: String,
    pub(crate) max_request_bytes: usize,
    pub(crate) max_streams: u32,
    pub(crate) engine: Mutex<Engine>,
    pub(crate) recorder: Mutex<Recorder>,
    pub(crate) in_flight: AtomicU32,
    pub(crate) shutdown: CancellationToken,
}

impl Shared {
    pub(crate) fn engine(&self) -> MutexGuard<'_, Engine> {
        // Nothing panics while holding it; if something did, the counters are still usable.
        self.engine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn recorder(&self) -> MutexGuard<'_, Recorder> {
        self.recorder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn stats(&self) -> Stats {
        self.recorder().snapshot(self.in_flight.load(Ordering::SeqCst))
    }

    pub(crate) fn replace(&self, script: &Script) -> Result<(usize, usize), crate::ScriptError> {
        let compiled = Compiled::new(script)?;
        let counts = (compiled.rules(), compiled.faults());
        *self.engine() = Engine::new(compiled, Instant::now());
        tracing::info!(target: "andaime_fake", rules = counts.0, faults = counts.1, "script replaced");
        Ok(counts)
    }
}

/// A request in flight; it counts until the answer's last byte is handed out.
struct InFlight(Arc<Shared>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(models))
        .route("/fake/stats", get(stats))
        .route("/fake/script", post(set_script))
        .fallback(unknown)
        .with_state(shared)
}

/// An OpenAI-style error object.
fn error(status: StatusCode, message: &str, kind: &str, code: Option<&str>) -> Response {
    let body = json!({"error": {"message": message, "type": kind, "param": null, "code": code}});
    (status, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

/// Whether the request carries the key as a bearer token. The comparison takes the same time
/// wherever the first difference is.
fn authorized(shared: &Shared, headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some((scheme, token)) = value.trim().split_once(' ') else { return false };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let (a, b) = (token.trim().as_bytes(), shared.key.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn unauthorized(headers: &HeaderMap) -> Response {
    let message = if headers.contains_key(header::AUTHORIZATION) {
        "Incorrect API key provided."
    } else {
        "You didn't provide an API key. Send it in the Authorization header: Bearer <key>."
    };
    error(StatusCode::UNAUTHORIZED, message, "invalid_request_error", Some("invalid_api_key"))
}

/// The body, at most `limit` bytes; `None` past it.
async fn read_body(headers: &HeaderMap, body: Body, limit: usize) -> Option<Bytes> {
    let declared =
        headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > limit) {
        return None;
    }
    axum::body::to_bytes(body, limit).await.ok()
}

fn too_large(limit: usize) -> Response {
    error(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!("The request body is larger than {limit} bytes."),
        "invalid_request_error",
        Some("request_too_large"),
    )
}

/// What the lock decided about a parsed request.
enum Admission {
    UnknownModel,
    Busy(Refusal),
    Decided(Decision, InFlight),
}

async fn chat(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Body) -> Response {
    let n = shared.recorder().next_request();
    let served = |model: &str, outcome, stream| Served {
        request: n,
        model: model.to_owned(),
        rule: None,
        outcome,
        faults: Vec::new(),
        stream,
    };
    if !authorized(&shared, &headers) {
        shared.recorder().record(served("", Outcome::Unauthorized, false));
        return unauthorized(&headers);
    }
    let Some(bytes) = read_body(&headers, body, shared.max_request_bytes).await else {
        shared.recorder().record(served("", Outcome::TooLarge, false));
        return too_large(shared.max_request_bytes);
    };
    let view = match View::parse(&bytes) {
        Ok(view) => view,
        Err(message) => {
            shared.recorder().record(served("", Outcome::BadRequest, false));
            return error(StatusCode::BAD_REQUEST, &message, "invalid_request_error", None);
        }
    };
    let admission = {
        let mut engine = shared.engine();
        let limit = engine.script.concurrency_limit.unwrap_or(u32::MAX).min(shared.max_streams);
        if !engine.script.models.is_empty() && !engine.script.models.contains(&view.model) {
            Admission::UnknownModel
        } else if shared.in_flight.load(Ordering::SeqCst) >= limit {
            Admission::Busy(engine::busy())
        } else {
            // Increments happen only under this lock, so the limit holds.
            shared.in_flight.fetch_add(1, Ordering::SeqCst);
            let guard = InFlight(Arc::clone(&shared));
            Admission::Decided(engine.decide(&view, n, Instant::now()), guard)
        }
    };
    let (decision, guard) = match admission {
        Admission::UnknownModel => {
            shared.recorder().record(served(&view.model, Outcome::UnknownModel, view.stream));
            let message = format!("The model `{}` does not exist or you do not have access to it.", view.model);
            return error(StatusCode::NOT_FOUND, &message, "invalid_request_error", Some("model_not_found"));
        }
        Admission::Busy(refusal) => return refuse(&shared, &view, n, refusal),
        Admission::Decided(decision, guard) => (decision, guard),
    };
    let plan = match decision {
        Decision::Refuse(refusal) => {
            drop(guard);
            return refuse(&shared, &view, n, refusal);
        }
        Decision::Answer(plan) => plan,
    };
    shared.recorder().record(Served {
        request: n,
        model: view.model.clone(),
        rule: plan.rule.clone(),
        outcome: plan.outcome,
        faults: plan.faults.clone(),
        stream: view.stream,
    });
    let meta = Meta {
        id: format!("chatcmpl-fake-{n}"),
        created: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        model: view.model.clone(),
        prompt_tokens: view.prompt_tokens,
    };
    let request_id = HeaderValue::from_str(&format!("fake-{n}")).unwrap_or(HeaderValue::from_static("fake"));
    let (content_type, body) = if view.stream {
        ("text/event-stream", stream_body(&plan, &meta, view.include_usage, guard, shared.shutdown.clone()))
    } else {
        ("application/json", completion_body(&plan, &meta, guard, shared.shutdown.clone()))
    };
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-request-id", request_id);
    response
}

fn refuse(shared: &Shared, view: &View, n: u64, refusal: Refusal) -> Response {
    shared.recorder().record(Served {
        request: n,
        model: view.model.clone(),
        rule: refusal.rule.clone(),
        outcome: refusal.outcome,
        faults: refusal.faults.clone(),
        stream: view.stream,
    });
    let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let content_type = if refusal.html { "text/html; charset=utf-8" } else { "application/json" };
    let mut response = (status, [(header::CONTENT_TYPE, content_type)], refusal.body).into_response();
    if let Some(retry) = refusal.retry_after
        && let Ok(value) = HeaderValue::from_str(&engine::retry_after_value(retry, SystemTime::now()))
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// One step of a response body.
enum Item {
    Data(Bytes),
    /// The last bytes: the request stops counting as in flight first, so a client that read
    /// them and starts its next request is not refused as busy.
    Last(Bytes),
    /// The connection is cut.
    Cut,
}

/// A body that hands out its items at their times, relative to when the headers went out.
struct Pump {
    items: VecDeque<(Duration, Item)>,
    start: Instant,
    guard: Option<InFlight>,
    shutdown: CancellationToken,
}

fn body(items: VecDeque<(Duration, Item)>, guard: InFlight, shutdown: CancellationToken) -> Body {
    let pump = Pump { items, start: Instant::now(), guard: Some(guard), shutdown };
    let stream = futures::stream::unfold(pump, |mut pump| async move {
        let (due, item) = pump.items.pop_front()?;
        let at = pump.start + due;
        if at > Instant::now() {
            tokio::select! {
                biased;
                () = pump.shutdown.cancelled() => {
                    pump.items.clear();
                    return Some((Err(std::io::Error::other("andaime-fake is shutting down")), pump));
                }
                () = tokio::time::sleep_until(at) => {}
            }
        }
        let out = match item {
            Item::Data(bytes) => Ok(bytes),
            Item::Last(bytes) => {
                pump.guard = None;
                Ok(bytes)
            }
            Item::Cut => {
                pump.items.clear();
                pump.guard = None;
                Err(std::io::Error::other("andaime-fake cut the connection"))
            }
        };
        Some((out, pump))
    });
    Body::from_stream(stream)
}

/// The SSE body: the role chunk and the first piece after the first-token wait, then the
/// pieces at the token rate, then the finish reason, the usage and `[DONE]`.
fn stream_body(plan: &Plan, meta: &Meta, include_usage: bool, guard: InFlight, shutdown: CancellationToken) -> Body {
    let chunks = plan.answer.chunks(meta, plan.chunk_chars, include_usage);
    let content = chunks.iter().filter(|c| c.tokens > 0).count();
    let cut_after = plan.cut.map(|cut| match cut {
        Cut::After(k) => usize::try_from(k).unwrap_or(usize::MAX).min(content),
        Cut::Half => content.div_ceil(2),
    });
    let mut items = VecDeque::with_capacity(chunks.len() + 1);
    let mut at = plan.first_token;
    let mut sent = 0;
    let mut tokens_so_far = 0u64;
    for (i, chunk) in chunks.into_iter().enumerate() {
        // The cut comes before the next piece of the answer, or before the finish reason.
        if i > 0 && cut_after == Some(sent) {
            items.push_back((at + CUT_DELAY, Item::Cut));
            return body(items, guard, shutdown);
        }
        if chunk.tokens > 0 {
            if plan.tokens_per_sec > 0.0 {
                // `tokens_so_far` of the answer were due before this piece.
                at = plan.first_token
                    + Duration::try_from_secs_f64(tokens_so_far as f64 / plan.tokens_per_sec).unwrap_or(Duration::ZERO);
            }
            tokens_so_far += chunk.tokens;
            sent += 1;
        }
        items.push_back((at, Item::Data(Bytes::from(format!("data: {}\n\n", chunk.data)))));
    }
    items.push_back((at, Item::Last(Bytes::from_static(b"data: [DONE]\n\n"))));
    body(items, guard, shutdown)
}

/// The JSON body, after the time the whole answer would take to generate; a `drop` sends half
/// of it and cuts the connection.
fn completion_body(plan: &Plan, meta: &Meta, guard: InFlight, shutdown: CancellationToken) -> Body {
    let text = plan.answer.completion(meta).to_string();
    let generate = if plan.tokens_per_sec > 0.0 {
        Duration::try_from_secs_f64(plan.answer.output_tokens() as f64 / plan.tokens_per_sec).unwrap_or(Duration::ZERO)
    } else {
        Duration::ZERO
    };
    let at = plan.first_token + generate;
    let mut items = VecDeque::new();
    if plan.cut.is_some() {
        let half = text.len() / 2;
        items.push_back((at, Item::Data(Bytes::copy_from_slice(text.as_bytes().get(..half).unwrap_or_default()))));
        items.push_back((at + CUT_DELAY, Item::Cut));
    } else {
        items.push_back((at, Item::Last(Bytes::from(text))));
    }
    body(items, guard, shutdown)
}

async fn models(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    if !authorized(&shared, &headers) {
        return unauthorized(&headers);
    }
    let names = shared.engine().script.listed_models();
    let data: Vec<Value> =
        names.iter().map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "andaime-fake"})).collect();
    let body = json!({"object": "list", "data": data});
    ([(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

async fn stats(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    if !authorized(&shared, &headers) {
        return unauthorized(&headers);
    }
    match serde_json::to_string(&shared.stats()) {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string(), "server_error", None),
    }
}

/// Replaces the script: TOML, or JSON with `Content-Type: application/json`.
async fn set_script(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Body) -> Response {
    if !authorized(&shared, &headers) {
        return unauthorized(&headers);
    }
    let Some(bytes) = read_body(&headers, body, shared.max_request_bytes).await else {
        return too_large(shared.max_request_bytes);
    };
    let text = String::from_utf8_lossy(&bytes);
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("application/json"));
    let parsed = if json { Script::from_json(&text) } else { Script::from_toml(&text) };
    match parsed.and_then(|script| shared.replace(&script)) {
        Ok((rules, faults)) => {
            let body = json!({"ok": true, "rules": rules, "faults": faults});
            ([(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
        }
        Err(e) => error(StatusCode::BAD_REQUEST, &e.to_string(), "invalid_script", None),
    }
}

async fn unknown(method: Method, uri: Uri) -> Response {
    let message = format!("Unknown request URL: {method} {}.", uri.path());
    error(StatusCode::NOT_FOUND, &message, "invalid_request_error", Some("unknown_url"))
}
