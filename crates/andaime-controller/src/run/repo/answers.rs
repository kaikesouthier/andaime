//! What a worker's answer says.

use andaime_core::ToolOutput;
use serde_json::Value;

/// The absolute path a `pwd` answer names, if any: POSIX (`/work/...`) or Windows
/// (`C:\...`, `C:/...`). A relative path is never accepted.
#[must_use]
pub fn pwd_path(content: &str) -> Option<String> {
    content.lines().map(str::trim).find(|l| is_absolute_worker_path(l)).map(str::to_owned)
}

fn is_absolute_worker_path(path: &str) -> bool {
    let mut chars = path.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some('/'), _, _) => true,
        (Some(drive), Some(':'), Some(sep)) => drive.is_ascii_alphabetic() && matches!(sep, '/' | '\\'),
        _ => false,
    }
}

/// The first non-empty line of `text`, cut to 300 characters.
#[must_use]
pub fn first_line(text: &str) -> String {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().chars().take(300).collect()
}

/// What `reason` says, in one line of at most 300 characters: its first line, and what follows a
/// line that only leads up to it ("The audit sent it back:").
#[must_use]
pub fn gist(reason: &str) -> String {
    let mut gist = String::new();
    for line in reason.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !gist.is_empty() {
            gist.push(' ');
        }
        gist.push_str(line.strip_prefix("- ").unwrap_or(line));
        if !line.ends_with(':') {
            break;
        }
    }
    gist.chars().take(300).collect()
}

/// A repo action's JSON answer, or the error message the gate reports.
///
/// # Errors
/// The worker answered with an error, or its answer is not JSON.
pub fn repo_answer(action: &str, out: &ToolOutput) -> Result<Value, String> {
    if out.is_error {
        return Err(format!("repo {action}: {}", first_line(&out.content)));
    }
    serde_json::from_str(&out.content).map_err(|e| format!("repo {action} answered with bad JSON: {e}"))
}

/// The conflict files in a sync answer. An answer that is not JSON, has no `conflicts` array or
/// names a conflict that is not a string is an error, never "no conflicts".
///
/// # Errors
/// The answer is malformed; the message says how.
pub fn try_sync_conflicts(content: &str) -> Result<Vec<String>, String> {
    let v: Value = serde_json::from_str(content).map_err(|e| format!("sync answered with bad JSON: {e}"))?;
    let array = v
        .get("conflicts")
        .ok_or_else(|| "sync answer has no `conflicts`".to_owned())?
        .as_array()
        .ok_or_else(|| "sync answer's `conflicts` is not an array".to_owned())?;
    array
        .iter()
        .enumerate()
        .map(|(i, x)| {
            x.as_str().map(str::to_owned).ok_or_else(|| format!("sync answer's conflict #{i} is not a string"))
        })
        .collect()
}

/// The conflict files in a sync answer. A malformed answer is logged and reported as one
/// unreadable-conflict marker, so no caller mistakes it for a clean merge.
#[must_use]
pub fn sync_conflicts(content: &str) -> Vec<String> {
    match try_sync_conflicts(content) {
        Ok(conflicts) => conflicts,
        Err(e) => {
            tracing::warn!(error = %e, "could not read a sync answer");
            vec![format!("<unreadable sync answer: {e}>")]
        }
    }
}
