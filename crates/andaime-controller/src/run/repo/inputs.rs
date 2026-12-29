//! What a worker is asked: the inputs of its repo actions and of its shell, and the execs that carry them.

use super::{CHECKOUT_TIMEOUT_SECS, MAX_SHELL_SECS, PWD_TIMEOUT_SECS};
use andaime_store::NewExec;
use serde_json::{Value, json};
use std::time::Duration;

/// An exec's own timeout is the command's plus this, so the shell reports the timeout itself.
const EXEC_SLACK: Duration = Duration::from_secs(30);

/// The guarded `clean_gate` repo action input.
#[must_use]
pub fn clean_gate_input(dir: &str, min_age_secs: u32) -> Value {
    json!({"action": "clean_gate", "dir": dir, "min_age_secs": min_age_secs})
}

/// The `repo sync_readonly` input: materialize `commit` in a controller-owned read-only path.
#[must_use]
pub fn sync_readonly_input(project: &str, dir: &str, commit: &str) -> Value {
    json!({"action": "sync_readonly", "project": project, "dir": dir, "commit": commit})
}

/// The `repo checkout` input.
#[must_use]
pub fn checkout_input(project: &str, dir: &str, branch: &str, base: &str) -> Value {
    json!({"action": "checkout", "project": project, "dir": dir, "branch": branch, "base": base})
}

/// The `repo checkout_commit` input.
#[must_use]
pub fn checkout_commit_input(project: &str, dir: &str, commit: &str) -> Value {
    json!({"action": "checkout_commit", "project": project, "dir": dir, "commit": commit})
}

/// The `repo verify_checkout` input.
#[must_use]
pub fn verify_checkout_input(dir: &str, commit: &str, tree: &str) -> Value {
    json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree})
}

/// The `repo checkout_status` input: reports whether a checkout exists and is held, never
/// creating it.
#[must_use]
pub fn checkout_status_input(dir: &str) -> Value {
    json!({"action": "checkout_status", "dir": dir})
}

/// The `repo recover_checkout` input: moves stranded held checkouts back, then reports `dir`.
#[must_use]
pub fn recover_checkout_input(dir: &str) -> Value {
    json!({"action": "recover_checkout", "dir": dir})
}

/// The `repo task_checkouts` input: the tasks' checkouts a worker keeps, unchanged for that long.
#[must_use]
pub fn task_checkouts_input(min_age_secs: u32) -> Value {
    json!({"action": "task_checkouts", "min_age_secs": min_age_secs})
}

/// The guarded `repo tidy_checkouts` input for checkouts whose tasks are over.
#[must_use]
pub fn tidy_checkouts_input(dirs: &[String], min_age_secs: u32) -> Value {
    json!({"action": "tidy_checkouts", "dirs": dirs, "min_age_secs": min_age_secs})
}

/// The operator `doctor` repo action input.
#[must_use]
pub fn doctor_input() -> Value {
    json!({"action": "doctor"})
}

/// The `repair_workspace` repo action input: quarantines corrupt agent checkouts and removes
/// unusable controller-owned read-only checkouts, without deleting agent work.
#[must_use]
pub fn repair_workspace_input() -> Value {
    json!({"action": "repair_workspace"})
}

/// The `repo sync` input.
#[must_use]
pub fn sync_input(dir: &str, base: &str) -> Value {
    json!({"action": "sync", "dir": dir, "base": base})
}

/// The `repo commit` input: commits everything in `dir` on `branch` and pushes it.
#[must_use]
pub fn commit_input(dir: &str, branch: &str, message: &str, author: &str) -> Value {
    json!({"action": "commit", "dir": dir, "branch": branch, "message": message, "author": author})
}

/// The `repo merge` input.
#[must_use]
pub fn merge_input(project: &str, dir: &str, branch: &str, into: &str, gate_branch: &str, message: &str) -> Value {
    json!({
        "action": "merge", "project": project, "dir": dir, "branch": branch, "into": into,
        "gate_branch": gate_branch, "message": message,
    })
}

/// The `repo diff` input.
#[must_use]
pub fn diff_input(dir: &str, base: &str, head: &str, max_bytes: usize) -> Value {
    json!({"action": "diff", "dir": dir, "base": base, "head": head, "max_bytes": max_bytes})
}

/// The shell `pwd` input, with the command's own timeout when the exec asks for one.
#[must_use]
pub fn pwd_input(timeout_secs: Option<u32>) -> Value {
    match timeout_secs {
        Some(secs) => json!({"command": "pwd", "timeout_secs": secs}),
        None => json!({"command": "pwd"}),
    }
}

/// A `repo` exec on a worker.
#[must_use]
pub fn repo_exec(id: String, worker: &str, input: Value, timeout_secs: u32, requested_by: &str) -> NewExec {
    NewExec {
        id: Some(id),
        worker_id: worker.to_owned(),
        tool: "repo".into(),
        input,
        cwd: None,
        timeout_secs,
        requested_by: requested_by.to_owned(),
    }
}

/// A checkout of `branch` on a worker, which starts from `base` if nobody pushed it yet.
#[must_use]
pub fn checkout_exec(
    id: String,
    (project, worker, dir): (&str, &str, &str),
    (branch, base): (&str, &str),
    requested_by: &str,
) -> NewExec {
    repo_exec(id, worker, checkout_input(project, dir, branch, base), CHECKOUT_TIMEOUT_SECS, requested_by)
}

/// A merge of `base` into the checkout on a worker.
#[must_use]
pub fn sync_exec(id: String, worker: &str, dir: &str, base: &str, requested_by: &str) -> NewExec {
    repo_exec(id, worker, sync_input(dir, base), CHECKOUT_TIMEOUT_SECS, requested_by)
}

/// A guarded read-only sync of `commit` into the controller-owned `dir` on a worker.
#[must_use]
pub fn readonly_sync_exec(
    id: String,
    project: &str,
    worker: &str,
    dir: &str,
    commit: &str,
    requested_by: &str,
) -> NewExec {
    repo_exec(id, worker, sync_readonly_input(project, dir, commit), CHECKOUT_TIMEOUT_SECS, requested_by)
}

/// A checkpoint commit and push of `dir` on `branch` (worker evacuation).
#[must_use]
pub fn commit_exec(
    id: String,
    worker: &str,
    dir: &str,
    branch: &str,
    message: &str,
    author: &str,
    requested_by: &str,
) -> NewExec {
    repo_exec(id, worker, commit_input(dir, branch, message, author), CHECKOUT_TIMEOUT_SECS, requested_by)
}

/// A `pwd` probe of the checkout on a worker.
#[must_use]
pub fn pwd_exec(id: String, worker: &str, dir: &str, requested_by: &str) -> NewExec {
    NewExec {
        id: Some(id),
        worker_id: worker.to_owned(),
        tool: "shell".into(),
        input: pwd_input(None),
        cwd: Some(dir.to_owned()),
        timeout_secs: PWD_TIMEOUT_SECS,
        requested_by: requested_by.to_owned(),
    }
}

/// The shell input for a command, and the exec's timeout.
#[must_use]
pub fn shell_input(command: &str, secs: u32) -> (Value, Duration) {
    let secs = secs.clamp(1, MAX_SHELL_SECS);
    (json!({"command": command, "timeout_secs": secs}), Duration::from_secs(u64::from(secs)).saturating_add(EXEC_SLACK))
}

/// The timeout a configured check's cache key uses: the configured seconds clamped to the worker
/// shell's maximum, never a per-call remaining budget.
#[must_use]
pub fn normalized_timeout(secs: u32) -> u32 {
    secs.clamp(1, MAX_SHELL_SECS)
}
