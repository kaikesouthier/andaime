//! Whose fault a failed call is, and what the controller reads of it.

use andaime_core::ToolOutput;
use serde_json::json;

/// Whether a repo error is a worker/repository fault the controller should record against the
/// worker (instead of blaming the task or the model). Kept in step with the controller's
/// compatibility classifier.
fn is_worker_fault(code: &str) -> bool {
    matches!(code, "git_unreadable" | "git_config_refused" | "fs_full" | "permission_denied" | "io_error")
}

/// The typed code for a repo error message. Text classification is used for workers that do not
/// send the structured metadata the controller prefers.
fn classify_repo_error(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("no space left")
        || lower.contains("disk full")
        || lower.contains("enospc")
        || lower.contains("not enough space")
    {
        return "fs_full";
    }
    if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("operation not permitted")
    {
        return "permission_denied";
    }
    if lower.contains("which the worker never writes") || lower.contains("is a link") {
        return "git_config_refused";
    }
    if lower.contains("git directory")
        || lower.contains("broken reflog")
        || lower.contains("corrupt `head`")
        || lower.contains("unreadable")
        || lower.contains("is not a directory")
        || lower.contains("cannot read")
        || lower.contains("cannot list")
    {
        return "git_unreadable";
    }
    if lower.contains("not a checkout on this worker") || lower.contains("has no git directory") {
        return "checkout_missing";
    }
    if lower.contains("bad repo input")
        || lower.contains("is not a project name")
        || lower.contains("must be a relative folder")
        || lower.contains("is not a read-only checkout")
        || lower.contains("is not a commit")
        || lower.contains("not a commit")
    {
        return "bad_input";
    }
    if lower.contains("conflict marker") {
        return "conflict_marker";
    }
    if lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || lower.contains("rejected")
        || lower.contains("push failed")
    {
        return "push_rejected";
    }
    if lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("publickey")
    {
        return "push_auth";
    }
    if lower.contains("not contained in its pushed branch") {
        return "unpushed";
    }
    // The way to the controller failed, not this worker: never a worker fault.
    if [
        "connection reset",
        "connection refused",
        "timed out",
        "unable to access",
        "failed to connect",
        "couldn't connect",
        "could not resolve host",
        "cannot resolve",
    ]
    .iter()
    .any(|text| lower.contains(text))
    {
        return "network_error";
    }
    if lower.contains("cannot create")
        || lower.contains("cannot write")
        || lower.contains("cannot remove")
        || lower.contains("cannot move")
        || lower.contains("io error")
    {
        return "io_error";
    }
    "repo_failed"
}

/// A repo error as the controller sees it: the human message plus typed metadata when the worker
/// knows the cause.
pub(super) fn repo_error(message: &str) -> ToolOutput {
    let code = classify_repo_error(message);
    ToolOutput::error(format!("Error: {message}"))
        .with_metadata(json!({"code": code, "worker_fault": is_worker_fault(code)}))
}

#[cfg(test)]
#[path = "fault_tests.rs"]
mod tests;
