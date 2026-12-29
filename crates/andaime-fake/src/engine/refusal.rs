//! The answers with an error, as a provider or a proxy before it gives them.

use crate::script::{Fault, FaultKind};
use crate::stats::Outcome;
use serde_json::json;
use std::time::Duration;

/// The `Retry-After` of a 429.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RetryAfter {
    pub(crate) secs: f64,
    /// As an HTTP date rather than seconds.
    pub(crate) date: bool,
}

/// An HTTP error answer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) retry_after: Option<RetryAfter>,
    pub(crate) html: bool,
    pub(crate) body: String,
    pub(crate) outcome: Outcome,
    pub(crate) rule: Option<String>,
    pub(crate) faults: Vec<FaultKind>,
}

/// The 429 a provider sends past its rate limit.
pub(super) fn rate_limited(
    secs: f64,
    date: bool,
    outcome: Outcome,
    rule: Option<String>,
    faults: Vec<FaultKind>,
) -> Refusal {
    let body = json!({"error": {
        "message": format!("Rate limit reached for requests. Please try again in {secs}s."),
        "type": "requests",
        "param": null,
        "code": "rate_limit_exceeded",
    }});
    Refusal {
        status: 429,
        retry_after: Some(RetryAfter { secs, date }),
        html: false,
        body: body.to_string(),
        outcome,
        rule,
        faults,
    }
}

/// The 429 for too many requests in flight.
pub(crate) fn busy() -> Refusal {
    let body = json!({"error": {
        "message": "Too many concurrent requests for this account. Please try again later.",
        "type": "requests",
        "param": null,
        "code": "concurrency_limit_exceeded",
    }});
    Refusal {
        status: 429,
        retry_after: Some(RetryAfter { secs: 1.0, date: false }),
        html: false,
        body: body.to_string(),
        outcome: Outcome::Busy,
        rule: None,
        faults: Vec::new(),
    }
}

pub(super) fn http_fault(fault: &Fault, rule: Option<String>, faults: Vec<FaultKind>) -> Refusal {
    let secs = fault.retry_after_secs.unwrap_or(1.0);
    match fault.kind {
        FaultKind::ModelLimit => {
            let body = json!({"error": {
                "message": "This model's shared usage limit is temporarily reached. This is short-lived: retry shortly or use another model.",
                "type": "rate_limit_error",
                "param": null,
                "code": "provider_usage_limit_exceeded",
            }});
            Refusal {
                status: 429,
                retry_after: Some(RetryAfter { secs, date: fault.retry_after_date }),
                html: false,
                body: body.to_string(),
                outcome: Outcome::ModelLimited,
                rule,
                faults,
            }
        }
        FaultKind::HttpError => {
            let status = fault.status.unwrap_or(500);
            let (default, kind) = match status {
                500 => ("The server had an error while processing your request. Sorry about that!", "server_error"),
                502 => ("Bad gateway.", "server_error"),
                503 => ("The engine is currently overloaded, please try again later.", "server_error"),
                504 => ("Gateway timeout.", "server_error"),
                _ => ("The request failed.", "invalid_request_error"),
            };
            let message = fault.message.clone().unwrap_or_else(|| default.to_owned());
            let body = if fault.html {
                error_page(status, &message)
            } else {
                json!({"error": {"message": message, "type": kind, "param": null, "code": null}}).to_string()
            };
            Refusal { status, retry_after: None, html: fault.html, body, outcome: Outcome::HttpError, rule, faults }
        }
        _ => rate_limited(secs, fault.retry_after_date, Outcome::RateLimited, rule, faults),
    }
}

/// A proxy's error page, like Cloudflare's: the client keeps only its title.
fn error_page(status: u16, message: &str) -> String {
    let reason = match status {
        500 => "Internal server error",
        502 => "Bad gateway",
        503 => "Service unavailable",
        504 => "Gateway time-out",
        _ => "Error",
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>fake.andaime.test | {status}: {reason}</title>\n</head>\n<body>\n\
         <h1>{reason}</h1>\n<p>Error code {status}</p>\n<p>{message}</p>\n\
         <p>andaime-fake imitates a proxy's error page here.</p>\n</body>\n</html>\n"
    )
}

/// `Retry-After` as the header carries it: whole seconds when whole.
pub(crate) fn retry_after_value(retry: RetryAfter, now: std::time::SystemTime) -> String {
    if retry.date {
        let at = now + Duration::try_from_secs_f64(retry.secs.ceil()).unwrap_or(Duration::ZERO);
        return httpdate::fmt_http_date(at);
    }
    if retry.secs.fract() == 0.0 { format!("{:.0}", retry.secs) } else { format!("{}", retry.secs) }
}
