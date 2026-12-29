//! What is asked of the words and ids that a tool's caller gives, and how a call that does not keep to it is
//! refused.

use andaime_agent::HostResult;
use serde_json::Value;

pub(super) fn err(text: impl Into<String>) -> HostResult {
    HostResult::error(format!("Error: {}", text.into()))
}

/// A required string of one line, trimmed, at most `max_chars` characters and `max_words` words.
pub(crate) fn line(args: &Value, key: &str, max_chars: usize, max_words: usize) -> Result<String, HostResult> {
    let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if text.is_empty() {
        return Err(err(format!("`{key}` is missing; it must be a non-empty string.")));
    }
    check_line(key, text, max_chars, max_words)?;
    Ok(text.to_owned())
}

/// An optional string of one line: empty when absent.
pub(crate) fn optional_line(args: &Value, key: &str, max_chars: usize) -> Result<String, HostResult> {
    let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if !text.is_empty() {
        check_line(key, text, max_chars, usize::MAX)?;
    }
    Ok(text.to_owned())
}

fn check_line(key: &str, text: &str, max_chars: usize, max_words: usize) -> Result<(), HostResult> {
    if text.chars().any(char::is_control) {
        return Err(err(format!("`{key}` must be one line.")));
    }
    if text.chars().count() > max_chars || text.split_whitespace().count() > max_words {
        let words = if max_words == usize::MAX { String::new() } else { format!(" and {max_words} words") };
        return Err(err(format!("`{key}` is too long: at most {max_chars} characters{words}. Say it shorter.")));
    }
    Ok(())
}

/// Folded text: several lines are fine, at most `max_chars`.
pub(crate) fn optional_text(args: &Value, key: &str, max_chars: usize) -> Result<String, HostResult> {
    let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if text.chars().count() > max_chars {
        return Err(err(format!("`{key}` is too long: at most {max_chars} characters.")));
    }
    Ok(text.chars().filter(|c| *c == '\n' || !c.is_control()).collect())
}

/// Ids like `D-12` or `12`.
fn card_id(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().trim_start_matches("D-").trim_start_matches('#').parse().ok(),
        _ => None,
    }
}

pub(super) fn id_list(args: &Value, key: &str) -> Result<Vec<i64>, HostResult> {
    let Some(list) = args.get(key) else { return Ok(Vec::new()) };
    let Some(items) = list.as_array() else { return Err(err(format!("`{key}` must be a list of ids."))) };
    let mut ids = Vec::with_capacity(items.len());
    for v in items {
        let id = card_id(v).ok_or_else(|| err(format!("`{key}` holds {v}, which is not an id.")))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}
