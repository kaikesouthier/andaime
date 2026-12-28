//! The OpenAI-compatible streaming client: `POST {base_url}/chat/completions` with
//! `stream: true`, decoded as server-sent events.
//!
//! The returned stream runs inside the caller's task (no spawned task, no channel), so dropping
//! it drops the connection. Every wait on the server is bounded: the connect by
//! `connect_timeout`, the response headers and each body chunk by `idle_timeout`, and an answer
//! that has begun by [`KEPT_ALIVE`] times that when only keep-alives come.

use crate::assemble::Assembler;
use crate::error::parse_retry_after;
use crate::redact::{Secret, redact_url};
use crate::sse::{Frame, SseDecoder};
use crate::wire::ChatBody;
use crate::{EventStream, Provider, ProviderError};
use andaime_core::{ChatRequest, StreamEvent};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Largest server-sent event accepted. Chunks are small, but some servers send a tool call's
/// whole arguments (a file to write) in one event.
const MAX_EVENT_BYTES: usize = 16 << 20;
/// Most bytes of an error body read for its message.
const MAX_ERROR_BODY: usize = 64 << 10;
/// A connection on which nothing came for this long is asked whether the other side is still there, then this
/// often and this many times: the operating system does it, and the server's own does the answering, so a model
/// that thinks for minutes is not disturbed.
const KEEPALIVE: Duration = Duration::from_secs(15);
const KEEPALIVE_AGAIN: Duration = Duration::from_secs(5);
const KEEPALIVE_TRIES: u32 = 3;
/// How long a finished response may take to deliver its last bytes so the connection can be
/// reused. After that it is closed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// An answer that has begun fails after this many `idle_timeout`s without data, though comments
/// keep the connection alive: gateways go on sending those for a model that has died. Before its
/// first data a model may think, or wait for its turn, for as long as they come.
const KEPT_ALIVE: u32 = 3;

/// How to reach one OpenAI-compatible endpoint.
#[derive(Clone, Debug)]
pub struct OpenAiConfig {
    /// The provider's configured id, used in logs and errors in place of the URL.
    pub id: String,
    /// The API root, e.g. `https://api.example.com/v1`; `/chat/completions` is appended. It
    /// must not carry credentials, a query or a fragment.
    pub base_url: String,
    /// Sent as `Authorization: Bearer <key>`. `None` for servers without auth.
    pub api_key: Option<Secret>,
    /// Bound on establishing the connection.
    pub connect_timeout: Duration,
    /// Bound on waiting for the response headers, and for each next chunk of the body. An answer that
    /// has begun may go without data for three times as long while keep-alives come.
    pub idle_timeout: Duration,
    /// Send assistant reasoning back as `reasoning_content` (DeepSeek's thinking mode within a
    /// tool loop needs it; most other providers reject the field).
    pub send_reasoning: bool,
}

impl OpenAiConfig {
    /// A configuration with no key, a 10 s connect timeout, a 120 s idle timeout, and reasoning
    /// not sent back.
    #[must_use]
    pub fn new(id: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            base_url: base_url.into(),
            api_key: None,
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(120),
            send_reasoning: false,
        }
    }
}

/// A [`Provider`] for any server that speaks the OpenAI chat-completions streaming format.
///
/// It does not retry: see [`LimitedProvider`](crate::LimitedProvider).
pub struct OpenAiClient {
    id: String,
    url: String,
    http: reqwest::Client,
    /// Authorization (marked sensitive), content type and accept.
    headers: HeaderMap,
    api_key: Option<Secret>,
    connect_timeout: Duration,
    idle_timeout: Duration,
    send_reasoning: bool,
    /// The models that refused `max_tokens` and asked for `max_completion_tokens`.
    renamed: Mutex<BTreeSet<String>>,
}

impl fmt::Debug for OpenAiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiClient")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("api_key", &self.api_key)
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("send_reasoning", &self.send_reasoning)
            .finish_non_exhaustive()
    }
}

impl OpenAiClient {
    /// Checks the configuration and builds the HTTP client. Errors name what is wrong without
    /// echoing a credential.
    pub fn new(config: OpenAiConfig) -> Result<Self, ProviderError> {
        let OpenAiConfig { id, base_url, api_key, connect_timeout, idle_timeout, send_reasoning } = config;
        if id.trim().is_empty() {
            return Err(ProviderError::Config("id: must not be empty".into()));
        }
        if connect_timeout.is_zero() {
            return Err(ProviderError::Config(format!("provider {id}: connect_timeout must be greater than 0")));
        }
        if idle_timeout.is_zero() {
            return Err(ProviderError::Config(format!("provider {id}: idle_timeout must be greater than 0")));
        }
        let base = base_url.trim().trim_end_matches('/');
        let parsed = reqwest::Url::parse(base)
            .map_err(|e| ProviderError::Config(format!("provider {id}: invalid base_url {}: {e}", redact_url(base))))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ProviderError::Config(format!(
                "provider {id}: base_url must be http or https, not {:?}",
                parsed.scheme()
            )));
        }
        // A credential in the URL would be sent with every request and copied into logs and
        // errors. Keys belong in api_key.
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(ProviderError::Config(format!(
                "provider {id}: base_url must not contain a user name, a password, a query or a fragment"
            )));
        }
        if parsed.scheme() == "http" && !is_loopback(&parsed) {
            tracing::warn!(provider = %id, base_url = %base, "base_url is plain http to another host: the key and the prompts travel unencrypted");
        }

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        if let Some(key) = &api_key {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose().trim())).map_err(|_| {
                ProviderError::Config(format!("provider {id}: api_key contains characters a header cannot carry"))
            })?;
            // Kept out of Debug output and of HTTP/2 header compression tables.
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .tcp_nodelay(true)
            // A machine that lost its power closes nothing: without these questions an answer from it is
            // waited for until `idle_timeout`.
            .tcp_keepalive(KEEPALIVE)
            .tcp_keepalive_interval(KEEPALIVE_AGAIN)
            .tcp_keepalive_retries(KEEPALIVE_TRIES)
            .user_agent(concat!("andaime/", env!("CARGO_PKG_VERSION")))
            // An API endpoint has no reason to redirect, and following would send the prompt
            // (and, on some redirects, the key) to a host the server picks.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| {
                ProviderError::Config(format!("provider {id}: cannot build the HTTP client: {}", describe(e)))
            })?;
        Ok(Self {
            url: format!("{base}/chat/completions"),
            id,
            http,
            headers,
            api_key,
            connect_timeout,
            idle_timeout,
            send_reasoning,
            renamed: Mutex::default(),
        })
    }

    fn secret(&self) -> Option<&str> {
        self.api_key.as_ref().map(Secret::expose)
    }

    fn send_error(&self, e: reqwest::Error) -> ProviderError {
        if e.is_connect() && e.is_timeout() {
            ProviderError::ConnectTimeout(self.connect_timeout)
        } else if e.is_connect() {
            // No connection: the request was never sent, so it cannot have been billed.
            ProviderError::Connect(describe(e))
        } else {
            ProviderError::Transport(describe(e))
        }
    }

    /// Sends `body` and waits for the headers. A refusal is an error with the server's reason.
    async fn post(&self, body: Vec<u8>, cancel: &CancellationToken) -> Result<reqwest::Response, ProviderError> {
        let send = self.http.post(&self.url).headers(self.headers.clone()).body(body).send();
        let mut response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            sent = tokio::time::timeout(self.idle_timeout, send) => match sent {
                Err(_) => return Err(ProviderError::IdleTimeout(self.idle_timeout)),
                Ok(Err(e)) => return Err(self.send_error(e).scrubbed(self.secret())),
                Ok(Ok(response)) => response,
            },
        };
        let status = response.status();
        tracing::debug!(provider = %self.id, status = status.as_u16(), "response headers received");
        if status.is_success() {
            return Ok(response);
        }
        let retry_after = parse_retry_after(response.headers(), SystemTime::now());
        let body = read_error_body(&mut response, self.idle_timeout, cancel).await?;
        let error = ProviderError::from_response(status.as_u16(), &body, retry_after).scrubbed(self.secret());
        tracing::debug!(provider = %self.id, %error, "request failed");
        Err(error)
    }
}

/// Whether the server refused `max_tokens` because this model wants it by its newer name.
fn wants_the_newer_name(e: &ProviderError) -> bool {
    matches!(e, ProviderError::Status { status: 400 | 422, message, .. } if message.contains("max_completion_tokens"))
}

#[async_trait]
impl Provider for OpenAiClient {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let encoded = |renamed: bool| {
            serde_json::to_vec(&ChatBody::new(&req, self.send_reasoning).renamed(renamed))
                .map_err(|e| ProviderError::Encode(e.to_string()))
        };
        let renamed = self.renamed.lock().unwrap_or_else(PoisonError::into_inner).contains(&req.model);
        let body = encoded(renamed)?;
        tracing::debug!(
            provider = %self.id,
            model = %req.model,
            messages = req.messages.len(),
            tools = req.tools.len(),
            bytes = body.len(),
            "starting a completion"
        );
        let response = match self.post(body, &cancel).await {
            // Nothing was written for a request that was refused, so it is asked again at once, and
            // from now on this model's requests say it the way it wants.
            Err(e) if !renamed && req.max_tokens.is_some() && wants_the_newer_name(&e) => {
                tracing::info!(provider = %self.id, model = %req.model, "this model wants max_completion_tokens");
                self.renamed.lock().unwrap_or_else(PoisonError::into_inner).insert(req.model.clone());
                self.post(encoded(true)?, &cancel).await?
            }
            answered => answered?,
        };
        let pump = Pump {
            provider: self.id.clone(),
            response: Some(response),
            cancel,
            idle_timeout: self.idle_timeout,
            data_at: None,
            api_key: self.api_key.clone(),
            decoder: SseDecoder::new(MAX_EVENT_BYTES),
            assembler: Assembler::new(),
            frames: Vec::new(),
            queue: VecDeque::new(),
            failed: None,
        };
        // Fused: a caller may poll an ended stream again and get `None`, not a panic.
        let events = futures::stream::unfold(pump, |mut pump| async move {
            let item = pump.next().await?;
            Some((item, pump))
        });
        Ok(Box::pin(events.fuse()))
    }
}

/// Reads at most [`MAX_ERROR_BODY`] bytes of an error response. A body that breaks or stalls
/// still leaves the status to report, so only cancellation is an error here.
async fn read_error_body(
    response: &mut reqwest::Response,
    idle_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            chunk = tokio::time::timeout(idle_timeout, response.chunk()) => chunk,
        };
        let Ok(Ok(Some(bytes))) = chunk else { break };
        let room = MAX_ERROR_BODY.saturating_sub(body.len());
        body.extend_from_slice(bytes.get(..room).unwrap_or(bytes.as_ref()));
        if body.len() >= MAX_ERROR_BODY {
            break;
        }
    }
    Ok(body)
}

/// The state behind one response stream.
struct Pump {
    provider: String,
    /// `None` once the body is done with: finished, failed or cancelled.
    response: Option<reqwest::Response>,
    cancel: CancellationToken,
    idle_timeout: Duration,
    /// When data last came; `None` before the first.
    data_at: Option<Instant>,
    api_key: Option<Secret>,
    decoder: SseDecoder,
    assembler: Assembler,
    /// Reused buffer for the frames of one chunk.
    frames: Vec<Frame>,
    /// Events decoded but not handed out yet.
    queue: VecDeque<StreamEvent>,
    /// The error that ends the stream, handed out after the events decoded before it.
    failed: Option<ProviderError>,
}

/// What one read of the body brought.
enum Read {
    Bytes(bytes::Bytes),
    End,
    Cancelled,
    Failed(ProviderError),
}

impl Pump {
    async fn next(&mut self) -> Option<Result<StreamEvent, ProviderError>> {
        loop {
            if self.response.is_some() && self.cancel.is_cancelled() {
                self.end();
                return Some(Err(ProviderError::Cancelled));
            }
            if let Some(event) = self.queue.pop_front() {
                return Some(Ok(event));
            }
            if let Some(error) = self.failed.take() {
                return Some(Err(error));
            }
            let response = self.response.as_mut()?;
            let kept_alive = self.idle_timeout.saturating_mul(KEPT_ALIVE);
            let data_due = self.data_at.map_or(kept_alive, |at| kept_alive.saturating_sub(at.elapsed()));
            let (wait, silence) = if data_due < self.idle_timeout {
                (data_due, kept_alive)
            } else {
                (self.idle_timeout, self.idle_timeout)
            };
            let read = tokio::select! {
                biased;
                () = self.cancel.cancelled() => Read::Cancelled,
                chunk = tokio::time::timeout(wait, response.chunk()) => match chunk {
                    Err(_) => Read::Failed(ProviderError::IdleTimeout(silence)),
                    Ok(Err(e)) => Read::Failed(ProviderError::Transport(describe(e))),
                    Ok(Ok(None)) => Read::End,
                    Ok(Ok(Some(bytes))) => Read::Bytes(bytes),
                },
            };
            match read {
                Read::Cancelled => {
                    self.end();
                    return Some(Err(ProviderError::Cancelled));
                }
                Read::Bytes(bytes) => {
                    if let Err(e) = self.on_bytes(&bytes) {
                        self.fail(e);
                    }
                }
                Read::End => self.on_end(),
                Read::Failed(e) => self.fail(e),
            }
        }
    }

    fn on_bytes(&mut self, bytes: &[u8]) -> Result<(), ProviderError> {
        let mut frames = std::mem::take(&mut self.frames);
        let decoded = self.decoder.feed(bytes, &mut frames);
        let mut result = decoded.map_err(|e| ProviderError::Decode(e.to_string()));
        if !frames.is_empty() {
            self.data_at = Some(Instant::now());
        }
        for frame in frames.drain(..) {
            if result.is_err() || self.response.is_none() {
                break;
            }
            result = match frame {
                Frame::Data(data) => self.assembler.push(&data, &mut self.queue),
                Frame::Done => {
                    self.conclude(true);
                    Ok(())
                }
            };
        }
        self.frames = frames;
        result
    }

    /// The body ended: a last event without its blank line still counts.
    fn on_end(&mut self) {
        let mut frames = Vec::new();
        let mut result = self.decoder.finish(&mut frames).map_err(|e| ProviderError::Decode(e.to_string()));
        let mut saw_done = false;
        for frame in frames {
            if result.is_err() {
                break;
            }
            match frame {
                Frame::Data(data) => result = self.assembler.push(&data, &mut self.queue),
                Frame::Done => saw_done = true,
            }
        }
        match result {
            Ok(()) => self.conclude(saw_done),
            Err(e) => self.fail(e),
        }
    }

    /// The response is over: queue `Usage` and `Finish`, or the error saying it is incomplete.
    fn conclude(&mut self, saw_done: bool) {
        match self.assembler.finish(saw_done, &mut self.queue) {
            Ok(reason) => tracing::debug!(provider = %self.provider, ?reason, "completion finished"),
            Err(e) => {
                tracing::debug!(provider = %self.provider, error = %e, "the response ended without an answer");
                self.failed = Some(e);
            }
        }
        match self.response.take() {
            // After `[DONE]` the body normally has nothing left but its terminator: read it so
            // the connection goes back to the pool.
            Some(response) if saw_done => drain_in_background(response),
            _ => {}
        }
    }

    /// Ends the stream with `error`, after the events decoded before it. Once the finish reason
    /// has arrived the answer is complete, and a failure only loses what came after it (the
    /// usage, `[DONE]`): the stream then ends normally.
    fn fail(&mut self, error: ProviderError) {
        if self.assembler.saw_finish() {
            tracing::debug!(provider = %self.provider, %error, "the stream failed after its finish reason; answer kept");
            self.conclude(false);
            return;
        }
        self.response = None;
        self.failed = Some(error.scrubbed(self.api_key.as_ref().map(Secret::expose)));
        tracing::debug!(provider = %self.provider, error = ?self.failed, "stream failed");
    }

    /// Cancelled: nothing more is handed out.
    fn end(&mut self) {
        self.response = None;
        self.queue.clear();
        self.failed = None;
    }
}

/// Reads what is left of a finished response, for at most [`DRAIN_TIMEOUT`], so its HTTP/1.1
/// connection can be reused. Chunks are dropped as they come, so memory stays flat.
fn drain_in_background(mut response: reqwest::Response) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async move {
        let drain = async { while let Ok(Some(_)) = response.chunk().await {} };
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, drain).await;
    });
}

/// A reqwest error with its causes, without the URL (reqwest puts it in its message).
fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut message = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// `localhost`, `*.localhost` or a loopback address.
fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base_url: &str) -> OpenAiConfig {
        OpenAiConfig { api_key: Some(Secret::new("sk-test-0123456789")), ..OpenAiConfig::new("main", base_url) }
    }

    fn config_error(config: OpenAiConfig) -> String {
        match OpenAiClient::new(config) {
            Err(ProviderError::Config(message)) => message,
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn the_url_is_the_base_plus_chat_completions() {
        let client = OpenAiClient::new(config(" https://api.example.com/v1/ ")).unwrap();
        assert_eq!(client.url, "https://api.example.com/v1/chat/completions");
        assert_eq!(client.id(), "main");
        let client = OpenAiClient::new(config("http://127.0.0.1:8080")).unwrap();
        assert_eq!(client.url, "http://127.0.0.1:8080/chat/completions");
    }

    #[test]
    fn credentials_in_the_base_url_are_refused_without_being_echoed() {
        for url in [
            "https://alice:pw-secret@api.example.com/v1",
            "https://tok-secret@api.example.com/v1",
            "https://api.example.com/v1?key=query-secret",
            "https://api.example.com/v1#frag-secret",
        ] {
            let message = config_error(config(url));
            assert!(message.contains("must not contain"), "{url}: {message}");
            assert!(!message.contains("secret"), "{url}: {message}");
        }
    }

    #[test]
    fn unusable_configurations_are_refused() {
        let message = config_error(config("http://user:pw-secret@host:notaport/v1"));
        assert!(message.contains("invalid base_url") && !message.contains("pw-secret"), "{message}");
        assert!(config_error(config("ftp://host/v1")).contains("http or https"));
        assert!(config_error(config("not a url")).contains("invalid base_url"));
        assert!(config_error(OpenAiConfig::new(" ", "https://h/v1")).contains("id"));
        let zero = OpenAiConfig { idle_timeout: Duration::ZERO, ..config("https://h/v1") };
        assert!(config_error(zero).contains("idle_timeout"));
        let zero = OpenAiConfig { connect_timeout: Duration::ZERO, ..config("https://h/v1") };
        assert!(config_error(zero).contains("connect_timeout"));
        let bad_key = OpenAiConfig { api_key: Some(Secret::new("sk-\nsecret-key")), ..config("https://h/v1") };
        let message = config_error(bad_key);
        assert!(message.contains("api_key") && !message.contains("secret-key"), "{message}");
    }

    #[test]
    fn debug_output_never_shows_the_key() {
        let config = config("https://api.example.com/v1");
        assert!(!format!("{config:?}").contains("0123456789"));
        let client = OpenAiClient::new(config).unwrap();
        let shown = format!("{client:?}");
        assert!(!shown.contains("0123456789") && shown.contains("<redacted>"), "{shown}");
        assert!(client.headers.get(AUTHORIZATION).unwrap().is_sensitive());
    }

    #[test]
    fn loopback_hosts_are_told_from_remote_ones() {
        let loopback = |u: &str| is_loopback(&reqwest::Url::parse(u).unwrap());
        assert!(
            loopback("http://localhost:1/v1") && loopback("http://LOCALHOST/v1") && loopback("http://api.localhost/v1")
        );
        assert!(loopback("http://127.0.0.1/v1") && loopback("http://127.1.2.3/v1") && loopback("http://[::1]/v1"));
        assert!(!loopback("http://192.168.1.10/v1") && !loopback("http://example.com/v1"));
        assert!(!loopback("http://localhost.example.com/v1"));
    }
}
