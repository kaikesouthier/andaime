//! What can go wrong talking to a provider, and which failures deserve another attempt.

use crate::redact::scrub_remote_text;
use crate::wire;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Longest server-supplied message kept in an error, in characters.
pub(crate) const MAX_MESSAGE_CHARS: usize = 500;

/// `Retry-After` values saturate here (one day), so adding one to an `Instant` can never
/// overflow. The limiter waits out far less than this; see `limiter::MAX_PAUSE`.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(86_400);

/// The wait suggested after a model-scoped limit that names none: the model's shared capacity
/// ran out, which usually takes tens of seconds to come back.
pub(crate) const MODEL_LIMIT_WAIT: Duration = Duration::from_secs(20);

/// Error codes that mean one model's shared capacity is used up, not the account's rate.
const MODEL_LIMIT_CODES: &[&str] = &["provider_usage_limit_exceeded"];

/// A failed request or stream.
///
/// Every message that came from the server is scrubbed before it reaches a caller: the API key
/// is masked, control characters are escaped, and the text is cut to a few hundred characters.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// The server answered with a non-success HTTP status.
    #[error("HTTP {status}: {message}")]
    Status {
        status: u16,
        /// The server's explanation: the JSON `error.message`, the body, or the reason phrase.
        message: String,
        /// How long the server asked us to wait (`retry-after-ms` or `Retry-After`).
        retry_after: Option<Duration>,
    },
    /// The server reported an error inside a successful stream (`data: {"error": ...}`). Some
    /// gateways put the HTTP status they mean in the error's numeric `code`.
    #[error("the provider reported an error mid-stream: {message}")]
    Api { status: Option<u16>, message: String },
    /// One model's shared usage limit is reached for now (`provider_usage_limit_exceeded`). It
    /// is scoped to the model, not the account: the account's request rate is not cut, and
    /// another model may work at once. `retry_after` is what the server named, else 20 seconds.
    #[error("the model is over its shared usage limit for now: {message}")]
    ModelLimited { status: Option<u16>, message: String, retry_after: Duration },
    /// The model finished without writing text or calling a tool (an empty `stop`).
    #[error("the model finished without text or tool calls")]
    EmptyReply,
    /// No connection could be made (refused, DNS, the TLS handshake): nothing was sent.
    #[error("could not connect: {0}")]
    Connect(String),
    /// The connection broke after it was made: reset, a body cut short. The request may have
    /// reached the server.
    #[error("transport error: {0}")]
    Transport(String),
    /// The TCP (and TLS) connection was not established in time.
    #[error("could not connect within {0:?}")]
    ConnectTimeout(Duration),
    /// The server sent nothing for this long: no response headers, or no next chunk.
    #[error("no data from the provider for {0:?}")]
    IdleTimeout(Duration),
    /// The response is not a well-formed event stream of chat-completion chunks.
    #[error("could not decode the response: {0}")]
    Decode(String),
    /// The request body could not be serialized.
    #[error("could not encode the request: {0}")]
    Encode(String),
    /// The stream ended before the model finished: no finish reason and no `[DONE]` with output.
    #[error("the stream ended before the model finished")]
    Incomplete,
    /// The caller's cancellation token fired.
    #[error("cancelled")]
    Cancelled,
    /// The client configuration is unusable (bad `base_url`, a key that cannot be a header).
    #[error("invalid provider configuration: {0}")]
    Config(String),
    /// The model may not be used now, and no wait will change that soon: its paid account's
    /// daily budget is spent. Refused before anything is sent, so nothing is billed. A caller
    /// moves to another model or stops.
    #[error("the model is unavailable: {0}")]
    Unavailable(String),
    /// The model cannot take this request at all (for example, images for a text-only model).
    /// Refused before anything is sent, so nothing is billed.
    #[error("the model cannot handle this request: {0}")]
    Capability(String),
    /// The request does not fit any eligible route's context window, with room for its answer.
    /// Refused before anything is sent, so nothing is billed.
    #[error("the request does not fit the model's context window: {0}")]
    ContextWindow(String),
}

impl ProviderError {
    /// The HTTP status: the response's, or the one a mid-stream error names.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Api { status, .. } | Self::ModelLimited { status, .. } => *status,
            _ => None,
        }
    }

    /// Whether the same request, sent again, could succeed. Only meaningful before the stream
    /// produced output; after that, repeating the turn is the agent loop's decision.
    ///
    /// Retryable: 408 (request timeout), 429 (rate limited), every 5xx but 501 (not implemented)
    /// and 505 (HTTP version), 529 (overloaded) included; a model-scoped limit (after its longer
    /// wait); transport failures, connect timeouts, a stream that ended early and an empty
    /// reply (a few times: see [`LimitedProvider`](crate::LimitedProvider)). Not retryable: other 4xx (the request or the key is
    /// wrong), idle timeouts (the server may still be generating, and a repeat would pay twice),
    /// decode errors (the server speaks another protocol), cancellation, configuration errors
    /// and an unavailable model. 409 is not retried: in the OpenAI dialect it is not a load
    /// signal.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Status { status, .. } => status_is_retryable(*status),
            Self::Api { status, .. } => status.is_some_and(status_is_retryable),
            Self::ModelLimited { .. }
            | Self::EmptyReply
            | Self::Connect(_)
            | Self::Transport(_)
            | Self::ConnectTimeout(_)
            | Self::Incomplete => true,
            Self::IdleTimeout(_)
            | Self::Decode(_)
            | Self::Encode(_)
            | Self::Cancelled
            | Self::Config(_)
            | Self::Unavailable(_)
            | Self::Capability(_)
            | Self::ContextWindow(_) => false,
        }
    }

    /// Whether another route may answer where this one failed, although repeating the request on
    /// this route is not worth it: what [`is_retryable`](Self::is_retryable) covers, a route that
    /// cannot serve ([`is_route_unavailable`](Self::is_route_unavailable)), and failures that are
    /// the server's and not the request's: silence ([`IdleTimeout`](Self::IdleTimeout)), an error
    /// inside the stream that names no status ("please retry"), an answer that does not decode.
    #[must_use]
    pub fn may_fail_over(&self) -> bool {
        self.is_retryable()
            || self.is_route_unavailable()
            || matches!(self, Self::IdleTimeout(_) | Self::Decode(_) | Self::Api { status: None, .. })
    }

    /// Whether a request that failed with this before any output cannot have been billed: it
    /// never reached the server (no connection, an encoding or configuration error, a budget
    /// refusal), or the server refused it (an error status in place of the stream; a client
    /// error, a rate limit or a model limit as the stream's first event). Anything else may have
    /// run on the server, and is booked at its [`Ceiling`](crate::Ceiling).
    #[must_use]
    pub fn never_billed(&self) -> bool {
        match self {
            Self::Status { .. }
            | Self::ModelLimited { .. }
            | Self::Connect(_)
            | Self::ConnectTimeout(_)
            | Self::Encode(_)
            | Self::Config(_)
            | Self::Unavailable(_)
            | Self::Capability(_)
            | Self::ContextWindow(_) => true,
            Self::Api { status, .. } => status.is_some_and(|s| (400..500).contains(&s)),
            Self::EmptyReply
            | Self::Transport(_)
            | Self::IdleTimeout(_)
            | Self::Decode(_)
            | Self::Incomplete
            | Self::Cancelled => false,
        }
    }

    /// The account is sending too fast: 429 (too many requests) or 529 (overloaded), except a
    /// model-scoped limit. The limiter cuts the account's start rate for these.
    #[must_use]
    pub fn is_rate_limited(&self) -> bool {
        !self.is_model_limited() && matches!(self.status(), Some(429 | 529))
    }

    /// A rate limit about requests already in flight at the provider (for example "one request
    /// at a time" or `concurrency_limit_exceeded`, or an `account_concurrency` code), not
    /// the start rate. The limiter settles briefly, lowers the account's effective concurrency
    /// and keeps strict serialization instead of cutting the account's start rate.
    #[must_use]
    pub fn is_concurrency_limited(&self) -> bool {
        if !self.is_rate_limited() {
            return false;
        }
        let (Self::Status { message, .. } | Self::Api { message, .. } | Self::ModelLimited { message, .. }) = self
        else {
            return false;
        };
        let text = message.to_ascii_lowercase();
        text.contains("account_concurrency")
            || text.contains("concurrency_limit_exceeded")
            || text.contains("request at a time")
            || text.contains("concurrent request")
            || text.contains("concurrency limit")
            || text.contains("too many streams")
            || parse_concurrency_limit(&text).is_some()
    }

    /// The numeric concurrency cap the provider's message names, if it states one: "1 request at
    /// a time", "2 concurrent requests", "already has 15 requests running", "concurrency limit is 3".
    /// `None` when the message is a
    /// concurrency limit without a number, or any other error.
    #[must_use]
    pub fn concurrency_limit(&self) -> Option<u32> {
        if !self.is_rate_limited() {
            return None;
        }
        let (Self::Status { message, .. } | Self::Api { message, .. } | Self::ModelLimited { message, .. }) = self
        else {
            return None;
        };
        parse_concurrency_limit(message)
    }

    /// One model's shared capacity is used up: wait [`retry_after`](Self::retry_after), or
    /// switch to another model now.
    #[must_use]
    pub fn is_model_limited(&self) -> bool {
        matches!(self, Self::ModelLimited { .. })
    }

    /// Whether this route itself cannot serve: its budget is spent, or the provider refused
    /// the credential, balance or model (401, 402, 403, 404). Another route may still answer.
    #[must_use]
    pub fn is_route_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_)) || matches!(self.status(), Some(401..=404))
    }

    /// How long to wait before trying again: what the server asked for, or for a model-scoped
    /// limit that named no wait, 20 seconds.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Status { retry_after, .. } => *retry_after,
            Self::ModelLimited { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    /// The error for a non-success response: the JSON `error.message` when the body has one,
    /// else an HTML page's title (a proxy's error page), else the body's text, else the status's
    /// reason phrase. Not scrubbed yet.
    pub(crate) fn from_response(status: u16, body: &[u8], retry_after: Option<Duration>) -> Self {
        let text = String::from_utf8_lossy(body);
        let text = text.trim();
        let json = serde_json::from_str::<serde_json::Value>(text).ok();
        let reason = || {
            reqwest::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("request failed")
        };
        let message = json.as_ref().and_then(wire::error_message).unwrap_or_else(|| {
            if text.starts_with('<') {
                html_title(text).unwrap_or_else(|| reason().to_owned())
            } else if text.is_empty() {
                reason().to_owned()
            } else {
                text.to_owned()
            }
        });
        if json.as_ref().is_some_and(|value| is_model_limit(value, Some(status))) {
            return Self::ModelLimited {
                status: Some(status),
                message,
                retry_after: retry_after.unwrap_or(MODEL_LIMIT_WAIT),
            };
        }
        Self::Status { status, message, retry_after }
    }

    /// The error for an `{"error": ...}` object inside a stream. Not scrubbed yet.
    pub(crate) fn from_stream_error(error: &serde_json::Value, fallback: impl FnOnce() -> String) -> Self {
        let message = wire::error_message(error).unwrap_or_else(fallback);
        let status = wire::error_status(error);
        if is_model_limit(error, status) {
            return Self::ModelLimited { status, message, retry_after: MODEL_LIMIT_WAIT };
        }
        // Some gateways answer first and refuse then, with a word for a code: it is the same 429.
        let status = status.or_else(|| names_rate_limit(error).then_some(429));
        Self::Api { status, message }
    }

    /// The same error with its text made safe to show: `secret` masked, control characters
    /// escaped, cut to [`MAX_MESSAGE_CHARS`].
    #[must_use]
    pub(crate) fn scrubbed(self, secret: Option<&str>) -> Self {
        let scrub = |text: &str| scrub_remote_text(text, secret, MAX_MESSAGE_CHARS);
        match self {
            Self::Status { status, message, retry_after } => {
                Self::Status { status, message: scrub(&message), retry_after }
            }
            Self::Api { status, message } => Self::Api { status, message: scrub(&message) },
            Self::ModelLimited { status, message, retry_after } => {
                Self::ModelLimited { status, message: scrub(&message), retry_after }
            }
            Self::Connect(m) => Self::Connect(scrub(&m)),
            Self::Transport(m) => Self::Transport(scrub(&m)),
            Self::Decode(m) => Self::Decode(scrub(&m)),
            other => other,
        }
    }
}

fn status_is_retryable(status: u16) -> bool {
    matches!(status, 408 | 429) || ((500..600).contains(&status) && !matches!(status, 501 | 505))
}

/// Whether an error object says by its `code` or `type` that requests come too fast
/// (`rate_limit_exceeded`, `rate_limit_error`).
fn names_rate_limit(error: &serde_json::Value) -> bool {
    let inner = error.get("error").unwrap_or(error);
    ["code", "type"]
        .iter()
        .any(|key| inner.get(*key).and_then(serde_json::Value::as_str).is_some_and(|word| word.contains("rate_limit")))
}

/// Whether a 429 is about one model's limit (shared capacity, a daily budget or a per-model
/// quota) rather than the account's request rate. A gateway's own words count too: a 429 that
/// names the model or a daily/per-model quota (code, type, message or `detail`) must cool that
/// route and fail over without cutting the account's rate or starving other models on the key.
fn is_model_limit(error: &serde_json::Value, status: Option<u16>) -> bool {
    if status.is_some_and(|code| code != 429) {
        return false;
    }
    let inner = error.get("error").unwrap_or(error);
    let mut labels = String::new();
    for key in ["code", "type"] {
        for value in [inner.get(key), error.get(key)].into_iter().flatten() {
            if let Some(text) = value.as_str() {
                labels.push_str(&text.to_ascii_lowercase());
                labels.push(' ');
            }
        }
    }
    if labels.split_whitespace().any(|code| MODEL_LIMIT_CODES.contains(&code)) {
        return true;
    }
    let code_names_model = (labels.contains("model") || labels.contains("daily") || labels.contains("quota"))
        && ["limit", "quota", "usage", "exceeded", "budget", "allowance", "daily"]
            .iter()
            .any(|word| labels.contains(word));
    if code_names_model {
        return true;
    }
    let message = ["message", "detail", "error_description"]
        .iter()
        .find_map(|key| inner.get(*key).and_then(serde_json::Value::as_str))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let names_model = message.contains("deepseek") || message.contains("model") || message.contains("per-model");
    let daily = message.contains("daily")
        || message.contains("per day")
        || message.contains("per-day")
        || message.contains("today")
        || message.contains("24-hour budget");
    let limited = ["limit", "quota", "exceeded", "budget", "allowance", "out of", "used up", "spent", "ran out"]
        .iter()
        .any(|word| message.contains(word));
    (names_model && (daily || limited)) || (daily && limited)
}

/// The numeric concurrency cap a provider message names, if any: "1 request at a time",
/// "2 concurrent requests", "already has 15 requests running", "concurrency limit is 3". Numbers are looked for within a few words
/// of the phrase, so a trailing usage count ("due to high 24-hour usage") is never taken.
fn parse_concurrency_limit(message: &str) -> Option<u32> {
    let text = message.to_ascii_lowercase();
    let words: Vec<&str> =
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
    let before = |at: usize| -> Option<u32> {
        let lo = at.saturating_sub(4);
        words.get(lo..at).into_iter().flatten().rev().find_map(|w| w.parse::<u32>().ok()).filter(|n| *n > 0)
    };
    let after = |at: usize| -> Option<u32> {
        words.get(at..).into_iter().flatten().take(4).find_map(|w| w.parse::<u32>().ok()).filter(|n| *n > 0)
    };
    for (i, word) in words.iter().enumerate() {
        let rest = words.get(i + 1..).unwrap_or_default();
        if matches!(*word, "request" | "requests") {
            let one_at_a_time = rest.starts_with(&["at", "a", "time"]) || rest.starts_with(&["at", "once"]);
            let running = rest.first() == Some(&"running")
                || rest.starts_with(&["in", "flight"])
                || rest.starts_with(&["in", "progress"]);
            if (one_at_a_time || running)
                && let Some(n) = before(i)
            {
                return Some(n);
            }
            let concurrent = i.checked_sub(1).and_then(|p| words.get(p)).is_some_and(|p| *p == "concurrent");
            if concurrent && let Some(n) = before(i - 1) {
                return Some(n);
            }
        }
        if word.contains("concurrency")
            && rest.first().is_some_and(|p| p.starts_with("limit") || matches!(*p, "cap" | "of" | "is"))
            && let Some(n) = after(i + 1).or_else(|| before(i))
        {
            return Some(n);
        }
    }
    None
}

/// The `<title>` of an HTML page, whitespace collapsed: proxies (Cloudflare's 502 page) answer
/// with whole pages, and their title is the only part worth a log line.
fn html_title(html: &str) -> Option<String> {
    // ASCII lowercasing keeps every byte offset, so offsets found in `lower` hold in `html`.
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower.get(open..)?.find('>')? + 1;
    let end = start + lower.get(start..)?.find("</title")?;
    let title = html.get(start..end)?.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

/// Parses `retry-after-ms` (OpenAI's) or `Retry-After` (delta-seconds or an HTTP date). Absurd
/// values saturate at [`MAX_RETRY_AFTER`]; negative or unreadable ones are ignored.
pub(crate) fn parse_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    if let Some(ms) =
        header("retry-after-ms").and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0)
    {
        return Some(saturating_secs(ms / 1000.0));
    }
    let value = header(RETRY_AFTER.as_str())?;
    if let Ok(secs) = value.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then(|| saturating_secs(secs));
    }
    let at = parse_http_date(value)?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(at.saturating_sub(now)).min(MAX_RETRY_AFTER))
}

/// Finite, non-negative seconds as a `Duration`, capped at [`MAX_RETRY_AFTER`].
fn saturating_secs(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs).map_or(MAX_RETRY_AFTER, |d| d.min(MAX_RETRY_AFTER))
}

/// Seconds since the epoch of an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`), the only date
/// format servers send today. The year must have four digits, so nothing can overflow.
fn parse_http_date(s: &str) -> Option<u64> {
    let rest = s.split_once(", ").map_or(s, |(_, rest)| rest);
    let mut parts = rest.split_ascii_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts.next()?;
    if year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i64 = year.parse().ok()?;
    let mut hms = parts.next()?.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400)?.checked_add(hour * 3600 + minute * 60 + second)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm); `None`
/// before the epoch.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<u64> {
    let y = if month <= 2 { year.checked_sub(1)? } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era.checked_mul(146_097)?.checked_add(doe)?.checked_sub(719_468)?;
    u64::try_from(days).ok()
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
