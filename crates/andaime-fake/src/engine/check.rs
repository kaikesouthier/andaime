//! What a script may not say: its replies, their calls and its faults.

use crate::script::{Call, Fault, FaultKind, Reply, ScriptError};
use crate::template;

/// Finish reasons a reply may name.
const FINISH_REASONS: &[&str] = &["stop", "tool_calls", "length", "content_filter", "function_call"];
/// The longest `Retry-After` a fault may ask for: one day.
const MAX_RETRY_AFTER_SECS: f64 = 86_400.0;

pub(super) fn check_reply(at: &str, reply: &Reply, known: &[String]) -> Result<(), ScriptError> {
    let bad = |field: &str, problem: String| ScriptError::invalid(format!("{at}.{field}"), problem);
    for (field, value) in [("reasoning", &reply.reasoning), ("text", &reply.text)] {
        if let Some(v) = value {
            template::check(v, known).map_err(|e| bad(field, e))?;
        }
    }
    if let Some(reason) = &reply.finish_reason
        && !FINISH_REASONS.contains(&reason.as_str())
    {
        return Err(bad("finish_reason", format!("must be one of {}", FINISH_REASONS.join(", "))));
    }
    for (i, call) in reply.calls.iter().enumerate() {
        check_call(&format!("{at}.call[{i}]"), call, known)?;
    }
    Ok(())
}

fn check_call(at: &str, call: &Call, known: &[String]) -> Result<(), ScriptError> {
    let bad = |field: &str, problem: String| ScriptError::invalid(format!("{at}.{field}"), problem);
    if call.name.trim().is_empty() {
        return Err(bad("name", "must not be empty".into()));
    }
    match (&call.arguments, &call.arguments_json) {
        (Some(_), Some(_)) => Err(bad("arguments", "set arguments or arguments_json, not both".into())),
        (Some(value), None) => {
            if !value.is_object() {
                return Err(bad("arguments", "must be a table (a JSON object)".into()));
            }
            template::check_value(value, known).map_err(|e| bad("arguments", e))
        }
        (None, Some(raw)) => template::check(raw, known).map_err(|e| bad("arguments_json", e)),
        (None, None) => Ok(()),
    }
}

pub(super) fn check_retry_after(at: &str, secs: f64) -> Result<(), ScriptError> {
    if secs.is_finite() && (0.0..=MAX_RETRY_AFTER_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ScriptError::invalid(at, format!("must be between 0 and {MAX_RETRY_AFTER_SECS} seconds")))
    }
}

pub(super) fn check_fault(at: &str, f: &Fault) -> Result<(), ScriptError> {
    use FaultKind as K;
    let bad = |field: &str, problem: &str| ScriptError::invalid(format!("{at}.{field}"), problem);
    let triggers =
        usize::from(f.probability.is_some()) + usize::from(f.every.is_some()) + usize::from(!f.on.is_empty());
    if triggers != 1 {
        return Err(ScriptError::invalid(at, "set exactly one of probability, every and on"));
    }
    if let Some(p) = f.probability
        && !(0.0..=1.0).contains(&p)
    {
        return Err(bad("probability", "must be between 0 and 1"));
    }
    if f.every == Some(0) {
        return Err(bad("every", "must be at least 1"));
    }
    if f.on.contains(&0) {
        return Err(bad("on", "counts from 1: the first request is 1"));
    }
    let params: [(&str, bool, &[FaultKind]); 10] = [
        ("retry_after_secs", f.retry_after_secs.is_some(), &[K::RateLimit, K::ModelLimit]),
        ("retry_after_date", f.retry_after_date, &[K::RateLimit, K::ModelLimit]),
        ("status", f.status.is_some(), &[K::HttpError]),
        ("html", f.html, &[K::HttpError]),
        ("message", f.message.is_some(), &[K::HttpError]),
        ("text", f.text.is_some(), &[K::Lazy]),
        ("after_chunks", f.after_chunks.is_some(), &[K::Drop]),
        ("delay_ms", f.delay_ms.is_some(), &[K::SlowFirstToken]),
        ("tokens_per_sec", f.tokens_per_sec.is_some(), &[K::TokenRate]),
        ("prefix", f.prefix.is_some(), &[K::AbsolutePath]),
    ];
    for (field, set, kinds) in params {
        if set && !kinds.contains(&f.kind) {
            return Err(ScriptError::invalid(
                format!("{at}.{field}"),
                format!("is not a parameter of kind = {:?}", f.kind.name()),
            ));
        }
    }
    if let Some(secs) = f.retry_after_secs {
        check_retry_after(&format!("{at}.retry_after_secs"), secs)?;
    }
    match f.kind {
        K::HttpError if !f.status.is_some_and(|s| (400..600).contains(&s)) => {
            Err(bad("status", "kind = \"http_error\" needs a status from 400 to 599"))
        }
        K::SlowFirstToken if f.delay_ms.is_none() => Err(bad("delay_ms", "kind = \"slow_first_token\" needs delay_ms")),
        K::TokenRate if !f.tokens_per_sec.is_some_and(|r| r.is_finite() && r > 0.0) => {
            Err(bad("tokens_per_sec", "kind = \"token_rate\" needs tokens_per_sec greater than 0"))
        }
        K::AbsolutePath if f.prefix.as_ref().is_some_and(|p| !p.starts_with('/')) => {
            Err(bad("prefix", "must be an absolute path, starting with /"))
        }
        _ => Ok(()),
    }
}
