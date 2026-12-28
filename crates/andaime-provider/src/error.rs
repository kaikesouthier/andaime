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
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn status(status: u16) -> ProviderError {
        ProviderError::Status { status, message: "m".into(), retry_after: None }
    }

    #[test]
    fn retryable_statuses() {
        for s in [408, 429, 500, 502, 503, 504, 520, 524, 529] {
            assert!(status(s).is_retryable(), "{s}");
        }
        for s in [400, 401, 402, 403, 404, 409, 413, 422, 501, 505] {
            assert!(!status(s).is_retryable(), "{s}");
        }
    }

    #[test]
    fn retryable_variants() {
        assert!(ProviderError::Transport("reset".into()).is_retryable());
        assert!(ProviderError::ConnectTimeout(Duration::from_secs(1)).is_retryable());
        assert!(ProviderError::Incomplete.is_retryable());
        assert!(ProviderError::EmptyReply.is_retryable());
        assert!(ProviderError::Api { status: Some(503), message: "m".into() }.is_retryable());
        assert!(!ProviderError::Api { status: None, message: "m".into() }.is_retryable());
        assert!(!ProviderError::Api { status: Some(400), message: "m".into() }.is_retryable());
        for e in [
            ProviderError::IdleTimeout(Duration::from_secs(1)),
            ProviderError::Decode("x".into()),
            ProviderError::Encode("x".into()),
            ProviderError::Cancelled,
            ProviderError::Config("x".into()),
            ProviderError::Unavailable("the budget is spent".into()),
        ] {
            assert!(!e.is_retryable(), "{e}");
        }
    }

    #[test]
    fn the_servers_own_failures_are_worth_another_route() {
        for e in [
            ProviderError::IdleTimeout(Duration::from_secs(120)),
            ProviderError::from_stream_error(&serde_json::json!({"message": "Please retry"}), String::new),
            ProviderError::Decode("x".into()),
            ProviderError::Transport("reset".into()),
            ProviderError::Unavailable("the budget is spent".into()),
            status(401),
            status(503),
        ] {
            assert!(e.may_fail_over(), "{e}");
        }
        for e in [
            status(400),
            status(422),
            ProviderError::Api { status: Some(400), message: "m".into() },
            ProviderError::Encode("x".into()),
            ProviderError::Cancelled,
            ProviderError::Capability("no images".into()),
        ] {
            assert!(!e.may_fail_over(), "{e}: the request is at fault, or nobody wants it any more");
        }
    }

    #[test]
    fn only_requests_that_never_ran_are_never_billed() {
        let api = |status| ProviderError::Api { status, message: "m".into() };
        for e in [
            status(429),
            status(502),
            ProviderError::ModelLimited { status: Some(429), message: "m".into(), retry_after: Duration::ZERO },
            ProviderError::Connect("refused".into()),
            ProviderError::ConnectTimeout(Duration::from_secs(1)),
            ProviderError::Encode("x".into()),
            ProviderError::Config("x".into()),
            ProviderError::Unavailable("the budget is spent".into()),
            api(Some(400)),
            api(Some(429)),
        ] {
            assert!(e.never_billed(), "{e}");
        }
        for e in [
            ProviderError::Transport("reset".into()),
            ProviderError::IdleTimeout(Duration::from_secs(1)),
            ProviderError::Decode("x".into()),
            ProviderError::Incomplete,
            ProviderError::EmptyReply,
            ProviderError::Cancelled,
            api(Some(500)),
            api(None),
        ] {
            assert!(!e.never_billed(), "{e} may have run on the server");
        }
        assert!(ProviderError::Connect("refused".into()).is_retryable());
    }

    #[test]
    fn rate_limits_are_429_and_529_wherever_they_come_from() {
        assert!(status(429).is_rate_limited() && status(529).is_rate_limited());
        assert!(!status(503).is_rate_limited());
        assert!(ProviderError::Api { status: Some(429), message: "m".into() }.is_rate_limited());
        assert!(!ProviderError::Transport("x".into()).is_rate_limited());
        let e = ProviderError::Status { status: 429, message: "m".into(), retry_after: Some(Duration::from_secs(3)) };
        assert_eq!(e.retry_after(), Some(Duration::from_secs(3)));
        assert_eq!(e.status(), Some(429));
        assert_eq!(ProviderError::Cancelled.retry_after(), None);
        assert_eq!(ProviderError::Cancelled.status(), None);
    }

    #[test]
    fn a_concurrency_limit_is_told_apart_from_a_start_rate_limit() {
        let concurrency = ProviderError::Status {
            status: 429,
            message: "Too many concurrent requests for this account (concurrency_limit_exceeded)".into(),
            retry_after: Some(Duration::from_secs(1)),
        };
        assert!(concurrency.is_rate_limited() && concurrency.is_concurrency_limited());
        let code = ProviderError::Status {
            status: 429,
            message: "Temporarily limited to 1 request at a time".into(),
            retry_after: None,
        };
        assert!(code.is_concurrency_limited());
        let rate = ProviderError::Status {
            status: 429,
            message: "Rate limit reached for requests (rate_limit_exceeded)".into(),
            retry_after: Some(Duration::from_secs(2)),
        };
        assert!(rate.is_rate_limited() && !rate.is_concurrency_limited());
        assert!(!status(503).is_concurrency_limited());
        let model = ProviderError::ModelLimited {
            status: Some(429),
            message: "shared usage limit".into(),
            retry_after: Duration::from_secs(20),
        };
        assert!(!model.is_concurrency_limited(), "a model limit is not a concurrency limit");
    }

    #[test]
    fn a_concurrency_limit_states_its_cap_when_the_provider_names_one() {
        let status = |message: &str| ProviderError::Status { status: 429, message: message.into(), retry_after: None };
        let gateway = status(
            "Temporarily limited to 1 request at a time (Chat and API) due to high 24-hour usage (account_concurrency)",
        );
        assert!(gateway.is_concurrency_limited());
        assert_eq!(gateway.concurrency_limit(), Some(1));
        let two = status("Too many concurrent requests for this account: max 2 concurrent requests");
        assert!(two.is_concurrency_limited());
        assert_eq!(two.concurrency_limit(), Some(2));
        assert_eq!(status("concurrency limit is 3 (concurrency_limit_exceeded)").concurrency_limit(), Some(3));
        assert_eq!(status("concurrency_limit_exceeded").concurrency_limit(), None, "no number is stated");
        assert_eq!(status("rate_limit_exceeded: slow down").concurrency_limit(), None);
        assert_eq!(status("Temporarily limited to 1 request at a time").concurrency_limit(), Some(1));
        // Seen live: it ends in the code of a rate limit.
        let running = status(
            "This account already has 15 requests running, the most it can have at once. A request you cancelled \
             counts until its answer stops being generated. Retry when one finishes. (rate_limit_exceeded)",
        );
        assert!(running.is_concurrency_limited());
        assert_eq!(running.concurrency_limit(), Some(15));
        assert_eq!(status("Your key made 60 requests in 1 minute").concurrency_limit(), None);
        let api = ProviderError::Api { status: Some(429), message: "2 requests at a time".into() };
        assert_eq!(api.concurrency_limit(), Some(2));
        let server = status("HTTP 503 overloaded");
        assert_eq!(server.concurrency_limit(), None);
        let model = ProviderError::ModelLimited {
            status: Some(429),
            message: "1 request at a time".into(),
            retry_after: Duration::from_secs(20),
        };
        assert_eq!(model.concurrency_limit(), None, "a model limit is not an account concurrency cap");
    }

    #[test]
    fn a_model_scoped_limit_is_its_own_kind_with_the_wait_it_names() {
        let body = br#"{"error":{"message":"This model's shared usage limit is temporarily reached","code":"provider_usage_limit_exceeded"}}"#;
        let e = ProviderError::from_response(429, body, None);
        assert!(matches!(e, ProviderError::ModelLimited { status: Some(429), .. }), "{e:?}");
        assert!(e.is_model_limited() && e.is_retryable());
        assert!(!e.is_rate_limited(), "a model's limit must not cut the account's rate");
        assert_eq!(e.retry_after(), Some(MODEL_LIMIT_WAIT), "no Retry-After: the usual wait");
        assert_eq!(e.status(), Some(429));
        for secs in [5, 45] {
            let e = ProviderError::from_response(429, body, Some(Duration::from_secs(secs)));
            assert_eq!(e.retry_after(), Some(Duration::from_secs(secs)), "the server knows how long it takes");
        }
        assert!(e.to_string().contains("shared usage limit"));

        let account = br#"{"error":{"message":"Rate limit exceeded","code":"rate_limit_exceeded"}}"#;
        let e = ProviderError::from_response(429, account, Some(Duration::from_secs(1)));
        assert!(e.is_rate_limited() && !e.is_model_limited());
        assert_eq!(e.retry_after(), Some(Duration::from_secs(1)));

        // A provider's model/daily-quota 429 (as gateways to several models send it) is a
        // model limit, so the account rate is untouched and the route fails over.
        for body in [
            br#"{"error":{"message":"Daily usage limit reached for deepseek-v4.1-flash","type":"model_limit_exceeded"}}"#.as_slice(),
            br#"{"detail":"You have used up today's DeepSeek budget for this key"}"#.as_slice(),
            br#"{"error":{"message":"DeepSeek daily quota exceeded","code":"daily_limit_exceeded"}}"#.as_slice(),
        ] {
            let e = ProviderError::from_response(429, body, None);
            assert!(matches!(e, ProviderError::ModelLimited { status: Some(429), .. }), "{e:?}");
            assert!(e.is_model_limited() && !e.is_rate_limited());
        }
        let concurrency = br#"{"error":{"message":"Temporarily limited to 1 request at a time (Chat and API) due to high 24-hour usage. Your limit recovers as usage drops. Retry when a request finishes. (account_concurrency)"}}"#;
        let e = ProviderError::from_response(429, concurrency, None);
        assert!(!e.is_model_limited() && e.is_rate_limited(), "{e:?}");
        let other = br#"{"error":{"message":"Daily usage limit reached for deepseek-v4.1-flash"}}"#;
        let e = ProviderError::from_response(503, other, None);
        assert!(!e.is_model_limited(), "only a 429 is a model quota limit");
    }

    #[test]
    fn errors_inside_a_stream_are_api_errors_or_model_limits() {
        let e =
            ProviderError::from_stream_error(&serde_json::json!({"message": "slow down", "code": 429}), String::new);
        assert_eq!(e, ProviderError::Api { status: Some(429), message: "slow down".into() });
        // Seen live, in a stream that had begun half a minute before.
        let late = serde_json::json!({"error": {
            "message": "Request rate limit exceeded for this API key. Slow down and retry shortly.",
            "code": "provider_rate_limit_exceeded",
        }});
        let e = ProviderError::from_stream_error(&late, String::new);
        assert!(e.is_rate_limited() && e.is_retryable() && e.never_billed() && !e.is_model_limited(), "{e:?}");
        assert!(e.is_rate_limited());
        let e = ProviderError::from_stream_error(&serde_json::json!({"code": "provider_usage_limit_exceeded"}), || {
            "raw".into()
        });
        assert_eq!(
            e,
            ProviderError::ModelLimited { status: None, message: "raw".into(), retry_after: MODEL_LIMIT_WAIT }
        );
        let scrubbed = ProviderError::ModelLimited {
            status: None,
            message: "k sk-live-0123456789".into(),
            retry_after: MODEL_LIMIT_WAIT,
        }
        .scrubbed(Some("sk-live-0123456789"));
        assert_eq!(scrubbed.to_string(), "the model is over its shared usage limit for now: k <redacted>");
    }

    #[test]
    fn a_proxy_error_page_is_reduced_to_its_title() {
        let page = b"<!DOCTYPE html>\n<html><head><TITLE>example.com | 502:\n  Bad gateway</TITLE></head><body>...</body></html>";
        assert_eq!(
            ProviderError::from_response(502, page, None).to_string(),
            "HTTP 502: example.com | 502: Bad gateway"
        );
        let untitled = b"<html><body>Bad gateway</body></html>";
        assert_eq!(ProviderError::from_response(502, untitled, None).to_string(), "HTTP 502: Bad Gateway");
        assert_eq!(html_title("<title>  </title>"), None);
        assert_eq!(html_title("<title>never closed"), None);
        assert_eq!(html_title("<titl"), None);
    }

    #[test]
    fn response_bodies_become_messages() {
        let body = br#"{"error":{"message":"Invalid max_tokens","type":"invalid_request_error","code":"bad_max"}}"#;
        let e = ProviderError::from_response(400, body, None);
        assert_eq!(e.to_string(), "HTTP 400: Invalid max_tokens (bad_max)");
        let e = ProviderError::from_response(401, b"  Authentication Fails  ", None);
        assert_eq!(e.to_string(), "HTTP 401: Authentication Fails");
        let e = ProviderError::from_response(404, b"", None);
        assert_eq!(e.to_string(), "HTTP 404: Not Found");
        let e = ProviderError::from_response(599, b"", None);
        assert_eq!(e.to_string(), "HTTP 599: request failed");
        let e = ProviderError::from_response(503, br#"{"error":"overloaded"}"#, Some(Duration::from_secs(2)));
        assert_eq!(
            e,
            ProviderError::Status {
                status: 503,
                message: "overloaded".into(),
                retry_after: Some(Duration::from_secs(2))
            }
        );
    }

    #[test]
    fn scrubbing_masks_escapes_and_cuts_server_text_only() {
        let key = "sk-live-0123456789";
        let e =
            ProviderError::from_response(401, format!("bad key {key}\u{1b}[2J").as_bytes(), None).scrubbed(Some(key));
        assert_eq!(e.to_string(), "HTTP 401: bad key <redacted>\\x1b[2J");
        let long = ProviderError::Decode("x".repeat(10_000)).scrubbed(None);
        assert_eq!(long.to_string().chars().count(), "could not decode the response: ".len() + MAX_MESSAGE_CHARS + 1);
        let api = ProviderError::Api { status: None, message: format!("echo {key}") }.scrubbed(Some(key));
        assert_eq!(api, ProviderError::Api { status: None, message: "echo <redacted>".into() });
        assert_eq!(ProviderError::Cancelled.scrubbed(Some(key)), ProviderError::Cancelled);
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    /// Sun, 06 Nov 1994 08:49:37 GMT
    const NOW: Duration = Duration::from_secs(784_111_777);

    fn retry_after(pairs: &[(&'static str, &str)]) -> Option<Duration> {
        parse_retry_after(&headers(pairs), UNIX_EPOCH + NOW)
    }

    #[test]
    fn retry_after_seconds_milliseconds_and_dates() {
        assert_eq!(retry_after(&[("retry-after", "7")]), Some(Duration::from_secs(7)));
        assert_eq!(retry_after(&[("retry-after", " 1.5 ")]), Some(Duration::from_millis(1500)));
        assert_eq!(retry_after(&[("retry-after", "3"), ("retry-after-ms", "250")]), Some(Duration::from_millis(250)));
        assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 1994 08:49:47 GMT")]), Some(Duration::from_secs(10)));
        assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 1994 08:49:00 GMT")]), Some(Duration::ZERO));
        assert_eq!(retry_after(&[("retry-after", "Mon, 07 Nov 1994 08:49:37 GMT")]), Some(Duration::from_secs(86_400)));
        assert_eq!(retry_after(&[]), None);
    }

    #[test]
    fn unreadable_retry_after_values_are_ignored() {
        for v in ["-1", "garbage", "inf", "NaN", "Sun, 06 Nov 94 08:49:37 GMT", "Sun, 32 Nov 1994 08:49:37 GMT"] {
            assert_eq!(retry_after(&[("retry-after", v)]), None, "{v}");
        }
        // A broken retry-after-ms falls back to Retry-After.
        assert_eq!(retry_after(&[("retry-after-ms", "soon"), ("retry-after", "2")]), Some(Duration::from_secs(2)));
        assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 1960 08:49:37 GMT")]), None, "before the epoch");
    }

    #[test]
    fn absurd_retry_after_values_saturate_instead_of_panicking() {
        for v in ["99999999999999999999", "1e300", "1.7976931348623157e308"] {
            assert_eq!(retry_after(&[("retry-after", v)]), Some(MAX_RETRY_AFTER), "{v}");
        }
        assert_eq!(retry_after(&[("retry-after-ms", "1e30")]), Some(MAX_RETRY_AFTER));
        assert_eq!(retry_after(&[("retry-after", "Fri, 31 Dec 9999 23:59:59 GMT")]), Some(MAX_RETRY_AFTER));
        assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 99999999999 08:49:37 GMT")]), None);
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(1969, 12, 31), None);
        assert_eq!(days_from_civil(2000, 3, 1), Some(11_017));
        assert_eq!(days_from_civil(2026, 12, 18), Some(20_805));
    }
}
