//! Shared worker repository and workspace operations: branch and exec-id names, repo
//! action inputs and timeouts, and the checkout, sync and `pwd` calls the supervisor, the
//! masters' read tools and the merge gate all send to a worker.

use super::host::{LinkError, WorkerLink};
use crate::hub::{Fault, typed_fault};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_store::{GateRow, NewExec, TaskRow};
use serde_json::{Value, json};
use std::fmt;
use std::fmt::Write as _;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long a checkout, sync or other workspace setup may take on the worker, in seconds.
pub const CHECKOUT_TIMEOUT_SECS: u32 = 600;
/// How long a `pwd` probe may take, in seconds.
pub const PWD_TIMEOUT_SECS: u32 = 60;
/// A repo action (clone, fetch, merge, push, diff) gets this long.
pub const REPO_TIMEOUT: Duration = Duration::from_secs(1800);
/// The task's and the project's done-tests get this long, in seconds.
pub const DONE_TEST_TIMEOUT_SECS: u32 = 1800;
/// The worker's shell stops a command after at most this long.
pub const MAX_SHELL_SECS: u32 = 3600;
/// An exec's own timeout is the command's plus this, so the shell reports the timeout itself.
const EXEC_SLACK: Duration = Duration::from_secs(30);

/// The task's branch: its own when set, else `task/<id>`.
#[must_use]
pub fn task_branch(task: &TaskRow) -> String {
    if task.data.branch.is_empty() { format!("task/{}", task.id) } else { task.data.branch.clone() }
}

/// The first 12 characters of a commit id, for exec ids.
#[must_use]
pub fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The gate's legacy checkout, relative to a worker's workspace. Kept only for the guarded legacy
/// cleanup: no new attempt or settle check uses it.
#[must_use]
pub fn gate_dir(project: &str) -> String {
    format!("gate/{project}")
}

/// One gate attempt's checkout, relative to a worker's workspace. Unique per attempt and never
/// reused: `gate-attempts/<project>/<gate_id>.<attempt_no>.<ulid>`.
#[must_use]
pub fn attempt_dir(project: &str, gate_id: i64, attempt_no: u32, ulid: &str) -> String {
    format!("gate-attempts/{project}/{gate_id}.{attempt_no}.{ulid}")
}

/// One settle check's checkout, relative to a worker's workspace. Never under `gate/<project>`:
/// `gate-main/<project>/<run_id>.<round>.<ulid>`.
#[must_use]
pub fn settle_dir(project: &str, run_id: i64, round: u32, ulid: &str) -> String {
    format!("{}{round}.{ulid}", settle_dirs(project, run_id))
}

/// What the paths of all checkouts of main of one run begin with ([`settle_dir`]).
#[must_use]
pub fn settle_dirs(project: &str, run_id: i64) -> String {
    format!("gate-main/{project}/{run_id}.")
}

/// One Phase 2 batch's checkout: `gate-batches/<project>/<batch_id>.<ulid>`.
#[must_use]
pub fn batch_dir(project: &str, batch_id: i64, ulid: &str) -> String {
    format!("gate-batches/{project}/{batch_id}.{ulid}")
}

/// A fresh lowercase ULID, for unique checkout directories and gate branches.
#[must_use]
pub fn new_ulid() -> String {
    ulid::Ulid::new().to_string().to_ascii_lowercase()
}

/// The gate branch one attempt's merge is pushed as: `gate/<task>.<entry>.<attempt_no>.<ulid>`.
/// The same shape and length as before (valid under the worker and repository branch rules).
#[must_use]
pub fn gate_branch(task: &TaskRow, entry: &GateRow, attempt_no: u32) -> String {
    format!("gate/{}.{}.{attempt_no}.{}", task.id, entry.id, new_ulid())
}

/// One batch's step branch: `gate/b.<batch_id>.<step>.<ulid>`. Batch ids are global, so the
/// prefix names every step branch of exactly one batch; the shortened id stays well under the
/// worker repository's 96-character limit after `gate/`.
#[must_use]
pub fn batch_step_branch(batch_id: i64, step: usize) -> String {
    format!("gate/b.{batch_id}.{step}.{}", new_ulid())
}

/// The prefix of every step branch of one batch.
#[must_use]
pub fn batch_branch_prefix(batch_id: i64) -> String {
    format!("gate/b.{batch_id}.")
}

/// The exec-id prefix of one batch's calls: `batch.<batch_id>`.
#[must_use]
pub fn batch_exec_prefix(batch_id: i64) -> String {
    format!("batch.{batch_id}")
}

/// One step's exec id in a batch.
#[must_use]
pub fn batch_exec_id(batch_id: i64, step: &str) -> String {
    format!("{}.{step}", batch_exec_prefix(batch_id))
}

/// A fingerprint of everything in the gate check plan that changes a round's execs or verdicts:
/// each configured check (name, command, timeout) in order, the task's done-test and the
/// project's done-test. Changing any of them supersedes a running attempt (a new attempt number,
/// checkout, branch and exec ids). Audit model/provider settings are excluded: audits restart
/// from their start with their own attempt-scoped ids.
#[must_use]
pub fn plan_fingerprint(settings: &crate::run::RunSettings, task: &TaskRow) -> String {
    let mut text = String::new();
    for c in &settings.checks {
        let _ = writeln!(text, "check\t{}\t{}\t{}", c.name, c.command, c.timeout_secs);
    }
    let _ = writeln!(text, "task_done_test\t{}", task.data.done_test);
    let _ = writeln!(text, "project_done_test\t{}", settings.done_test.as_deref().unwrap_or(""));
    fingerprint(&text)
}

/// A fingerprint of a batch's integration plan: the configured checks and the project's
/// done-test (task done-tests stay on each member attempt's own `plan_fp`).
#[must_use]
pub fn batch_plan_fingerprint(settings: &crate::run::RunSettings) -> String {
    let mut text = String::new();
    for c in &settings.checks {
        let _ = writeln!(text, "check\t{}\t{}\t{}", c.name, c.command, c.timeout_secs);
    }
    let _ = writeln!(text, "project_done_test\t{}", settings.done_test.as_deref().unwrap_or(""));
    fingerprint(&text)
}

/// The guarded `clean_gate` repo action input.
#[must_use]
pub fn clean_gate_input(dir: &str, min_age_secs: u32) -> Value {
    json!({"action": "clean_gate", "dir": dir, "min_age_secs": min_age_secs})
}

/// The gate's dedicated clean audit checkout for one attempt, relative to a worker's workspace.
/// Attempt numbers only grow for an entry, so this is unique per attempt.
#[must_use]
pub fn audit_dir(project: &str, entry: i64, attempt_no: u32) -> String {
    format!("gate-audit/{project}/{entry}.{attempt_no}")
}

/// The project done-test's dedicated checkout for one round (used when checks run in lanes).
#[must_use]
pub fn project_test_dir(project: &str, entry: i64, round: u32) -> String {
    format!("gate-test/{project}/{entry}.{round}")
}

/// A preflight checkout of one task's pushed head, relative to a worker's workspace. The ULID
/// makes it unique per finish call, so a timed-out preflight is never raced by the next one.
#[must_use]
pub fn preflight_dir(project: &str, task: &str, head: &str, ulid: &str) -> String {
    format!("preflight/{project}/{task}/{}-{ulid}", short_commit(head))
}

/// The controller-owned read-only checkout of a project's main on a worker, relative to the
/// workspace. Per project, so two projects never share a mutable checkout.
#[must_use]
pub fn master_read_dir(project: &str) -> String {
    format!("masters/{project}/main")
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

/// The exec-id prefix of one attempt of a gate entry: `gate.<task>.<entry>.<attempt_no>`.
#[must_use]
pub fn gate_exec_prefix(task: &str, entry: i64, attempt_no: u32) -> String {
    format!("gate.{task}.{entry}.{attempt_no}")
}

/// One step's exec id in an attempt of a gate entry.
#[must_use]
pub fn gate_exec_id(task: &str, entry: i64, attempt_no: u32, step: &str) -> String {
    format!("{}.{step}", gate_exec_prefix(task, entry, attempt_no))
}

/// The exec-id prefix of one audit of a gate entry attempt.
#[must_use]
pub fn gate_audit_prefix(task: &str, entry: i64, attempt_no: u32, audit: u32) -> String {
    format!("{}.audit{audit}", gate_exec_prefix(task, entry, attempt_no))
}

/// The exec-id prefix of one round checking main while settling.
#[must_use]
pub fn settle_exec_prefix(run_id: i64, main: &str, round: u32) -> String {
    format!("settle.{run_id}.{}.{round}", short_commit(main))
}

/// One step's exec id of a master's read checkout: a fresh `attempt` suffix (a ULID) makes
/// every preparation attempt a new exec, so a failed result in the worker's journal is never
/// replayed for the same worker/project/commit.
#[must_use]
pub fn read_exec_id(agent: &str, worker: &str, project: &str, commit: &str, step: &str, attempt: &str) -> String {
    format!("{agent}.read.{}.{step}.{attempt}", fingerprint(&format!("{worker}:{project}:{commit}")))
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

/// The suffix an environment tag adds to check and done-test exec ids: empty for a legacy worker
/// (no boot id), `.e<tag>` otherwise.
#[must_use]
pub fn env_suffix(tag: &str) -> String {
    if tag.is_empty() { String::new() } else { format!(".e{tag}") }
}

/// One configured check's or task done-test's step name in a round's exec ids.
#[must_use]
pub fn check_step(index: usize, command: &str, env_tag: &str) -> String {
    format!("check{index}-{}{}", fingerprint(command), env_suffix(env_tag))
}

/// The project done-test's step name, in a round's or settle's exec ids.
#[must_use]
pub fn project_test_step(command: &str, env_tag: &str) -> String {
    format!("project-test-{}{}", fingerprint(command), env_suffix(env_tag))
}

/// A short, stable fingerprint of `text` (64-bit FNV-1a), for exec ids: a changed command is
/// a new exec, never one the worker's journal answers with the old command's result.
#[must_use]
pub fn fingerprint(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{hash:016x}")
}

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

/// Why a workspace or repo call could not finish on the worker.
#[derive(Debug)]
pub enum RepoRunError {
    /// The call was cancelled: the controller or the session is stopping.
    Cancelled,
    /// The worker link failed before it answered.
    Link(LinkError),
    /// The worker answered with an error output, with the typed fault metadata when the worker
    /// sent it (older workers send none: see [`fault`](Self::fault)).
    Output { content: String, code: Option<String>, worker_fault: Option<bool> },
}

impl RepoRunError {
    /// The worker's error text, for an error answer.
    #[must_use]
    pub fn content(&self) -> Option<&str> {
        match self {
            Self::Output { content, .. } => Some(content),
            _ => None,
        }
    }

    /// The typed fault of an error answer: the worker's metadata, or the compatibility text
    /// classifier for what it left out.
    #[must_use]
    pub fn fault(&self) -> Option<Fault> {
        match self {
            Self::Output { content, code, worker_fault } => Some(typed_fault(content, code.as_deref(), *worker_fault)),
            _ => None,
        }
    }

    /// The typed code of [`fault`](Self::fault).
    #[must_use]
    pub fn fault_code(&self) -> Option<String> {
        self.fault().map(|f| f.code.to_owned())
    }

    /// Whether the fault points at the worker (corruption, unreadable git data, disk,
    /// permissions) rather than at the network, the task or the model.
    #[must_use]
    pub fn is_worker_fault(&self) -> bool {
        self.fault().is_some_and(|f| f.worker_fault)
    }
}

impl fmt::Display for RepoRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Link(e) => write!(f, "{e}"),
            Self::Output { content, .. } => f.write_str(content),
        }
    }
}

impl std::error::Error for RepoRunError {}

/// Runs one workspace exec on `link`, mapping cancellation, link failures and error outputs.
///
/// # Errors
/// The call was cancelled, the link failed, or the worker answered with an error.
pub async fn run(
    link: &dyn WorkerLink,
    exec: NewExec,
    sandbox: Option<Sandbox>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, RepoRunError> {
    match link.run(exec, sandbox, cancel).await {
        Ok(out) if out.is_error => {
            let code = out.metadata.get("code").and_then(Value::as_str).map(str::to_owned);
            let worker_fault = out.metadata.get("worker_fault").and_then(Value::as_bool);
            Err(RepoRunError::Output { content: out.content, code, worker_fault })
        }
        Ok(out) => Ok(out),
        Err(LinkError::Cancelled) => Err(RepoRunError::Cancelled),
        Err(e) => Err(RepoRunError::Link(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gist_goes_on_after_a_line_that_only_leads_up_to_it() {
        assert_eq!(
            gist("The audit sent it back:\n- The price is wrong.\n- And more"),
            "The audit sent it back: The price is wrong."
        );
        let check =
            "The check `ci` failed (exit code 1):\nThe lines that name the failure:\n\nFAIL: tests/a.py\n  1 != 0";
        assert_eq!(
            gist(check),
            "The check `ci` failed (exit code 1): The lines that name the failure: FAIL: tests/a.py"
        );
        assert_eq!(gist("Merge conflict in a.rs\nb.rs"), "Merge conflict in a.rs");
        assert_eq!((gist("Only this:"), gist("")), ("Only this:".into(), String::new()));
        assert_eq!(gist(&"é".repeat(400)).chars().count(), 300);
    }

    #[test]
    fn sync_conflicts_reads_valid_answers_and_refuses_malformed_ones() {
        assert!(
            try_sync_conflicts(r#"{"merged":true,"base":"main","commit":"abc","conflicts":[]}"#).unwrap().is_empty()
        );
        assert_eq!(
            try_sync_conflicts(r#"{"merged":false,"conflicts":["src/a.rs","src/b.rs"]}"#).unwrap(),
            vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]
        );
        for bad in ["not json", "{}", r#"{"conflicts":null}"#, r#"{"conflicts":[1]}"#] {
            assert!(try_sync_conflicts(bad).is_err(), "{bad}");
            let conflicts = sync_conflicts(bad);
            assert_eq!(conflicts.len(), 1, "{bad}");
            assert!(conflicts[0].starts_with("<unreadable sync answer"), "{bad}: {conflicts:?}");
        }
    }

    #[test]
    fn env_suffix_and_check_step_are_empty_for_a_legacy_worker() {
        let fp = fingerprint("cargo build");
        assert_eq!(env_suffix(""), "");
        assert_eq!(check_step(0, "cargo build", ""), format!("check0-{fp}"));
        assert_eq!(project_test_step("cargo test", ""), format!("project-test-{}", fingerprint("cargo test")));
    }

    #[test]
    fn check_step_and_project_test_step_carry_short_env_tags() {
        let tag = "0123456789ab";
        let fp = fingerprint("cargo build");
        assert_eq!(env_suffix(tag), format!(".e{tag}"));
        assert_eq!(check_step(2, "cargo build", tag), format!("check2-{fp}.e{tag}"));
        assert_eq!(project_test_step("cargo test", tag), format!("project-test-{}.e{tag}", fingerprint("cargo test")));
        let id = format!("gate.T-001.12.3.{}", check_step(0, "cargo build", tag));
        assert!(andaime_store::valid_exec_id(&id) && id.len() <= 128, "{id}");
    }

    #[test]
    fn pwd_path_accepts_absolute_posix_and_windows_paths() {
        assert_eq!(pwd_path("/work/gate/demo\n"), Some("/work/gate/demo".to_owned()));
        assert_eq!(pwd_path("noise\nC:\\work\\gate\\demo\r\n"), Some("C:\\work\\gate\\demo".to_owned()));
        assert_eq!(pwd_path("D:/work/gate/demo"), Some("D:/work/gate/demo".to_owned()));
        assert_eq!(pwd_path("gate/demo\n/work/gate/demo\n"), Some("/work/gate/demo".to_owned()));
        assert_eq!(pwd_path("gate/demo\n.\n"), None);
    }
}

#[cfg(test)]
mod gate_naming_tests {
    use super::*;
    use crate::run::{Check, RunSettings};
    use andaime_agent::LadderConfig;
    use andaime_store::{GateRow, GateState, LeasePolicy, TaskData};

    fn task() -> TaskRow {
        TaskRow {
            id: "T-001".into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: "t".into(),
            kind: "build".into(),
            priority: "normal".into(),
            state: andaime_store::TaskState::Gate,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
        }
    }

    fn entry() -> GateRow {
        GateRow {
            id: 12,
            run_id: 1,
            task_id: "T-001".into(),
            entered_at: 0,
            started_at: None,
            done_at: None,
            state: GateState::Checking,
            checks: Vec::new(),
            reason: String::new(),
            commit_sha: None,
            checks_commit_sha: None,
            checks_tree_sha: None,
        }
    }

    fn settings(checks: Vec<Check>, done_test: Option<&str>) -> RunSettings {
        RunSettings {
            project: "demo".into(),
            goal: "g".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: done_test.map(str::to_owned),
            checks,
            clusters: Vec::new(),
            exclude_workers: Vec::new(),
            max_send_backs: 3,
            lease_policy: LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate: crate::run::GateSettings::default(),
            review_every: Duration::from_secs(900),
            max_turns: 50,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            pool: crate::run::scale::PoolSettings::default(),
            helpers: andaime_store::HelperLimits::default(),
            flow: crate::run::FlowSettings::default(),
        }
    }

    #[test]
    fn attempt_settle_batch_and_branch_names_are_unique_valid_and_under_their_roots() {
        let ulid = new_ulid();
        assert_eq!(ulid.len(), 26);
        let dir = attempt_dir("demo", 12, 0, &ulid);
        assert!(dir.starts_with("gate-attempts/demo/") && dir.contains("/12.0."), "{dir}");
        assert_ne!(attempt_dir("demo", 12, 0, &new_ulid()), dir);
        assert!(settle_dir("demo", 3, 1, &ulid).starts_with("gate-main/demo/3.1."));
        assert!(batch_dir("demo", 4, &ulid).starts_with("gate-batches/demo/4."));
        assert_eq!(audit_dir("demo", 12, 0), "gate-audit/demo/12.0");
        assert!(clean_gate_input("gate-attempts/demo/12.0.x", 60)["action"] == "clean_gate");

        let (task, entry) = (task(), entry());
        let a = gate_branch(&task, &entry, 0);
        let b = gate_branch(&task, &entry, 0);
        assert!(a.starts_with("gate/T-001.12.0.") && crate::git::valid_branch(&a), "{a}");
        assert_ne!(a, b);
        assert!(gate_branch(&task, &entry, 7).starts_with("gate/T-001.12.7."));
        let head = "0123456789abcdef0123456789abcdef01234567";
        let dir = preflight_dir("demo", "T-001", head, &ulid);
        assert_eq!(dir, format!("preflight/demo/T-001/0123456789ab-{ulid}"));
        assert_ne!(preflight_dir("demo", "T-001", head, &new_ulid()), dir);
        assert_eq!(normalized_timeout(0), 1);
        assert_eq!(normalized_timeout(MAX_SHELL_SECS + 5), MAX_SHELL_SECS);
        assert_eq!(normalized_timeout(600), 600);

        assert_eq!(gate_exec_prefix("T-001", 12, 0), "gate.T-001.12.0");
        assert_eq!(gate_exec_id("T-001", 12, 0, "merge"), "gate.T-001.12.0.merge");
        assert_eq!(gate_audit_prefix("T-001", 12, 0, 2), "gate.T-001.12.0.audit2");
        let audit = format!("{}.{}", gate_audit_prefix("T-001", 12, 0, 2), "call.12.34.5");
        assert!(andaime_store::valid_exec_id(&audit) && audit.len() <= 128, "{audit}");
    }

    #[test]
    fn plan_fingerprint_tracks_checks_and_done_tests() {
        let task = task();
        let check = |name: &str, command: &str, timeout_secs: u32| Check {
            name: name.into(),
            command: command.into(),
            timeout_secs,
            ..Check::default()
        };
        let base = settings(vec![check("build", "cargo build", 600)], Some("pytest -q"));
        let fp = plan_fingerprint(&base, &task);
        assert_eq!(fp.len(), 16);
        assert_eq!(fp, plan_fingerprint(&base, &task), "stable");
        assert_ne!(fp, plan_fingerprint(&settings(vec![check("lint", "cargo build", 600)], Some("pytest -q")), &task));
        assert_ne!(
            fp,
            plan_fingerprint(&settings(vec![check("build", "cargo build --locked", 600)], Some("pytest -q")), &task)
        );
        assert_ne!(fp, plan_fingerprint(&settings(vec![check("build", "cargo build", 900)], Some("pytest -q")), &task));
        assert_ne!(fp, plan_fingerprint(&settings(vec![check("build", "cargo build", 600)], Some("pytest")), &task));
        assert_ne!(fp, plan_fingerprint(&settings(vec![check("build", "cargo build", 600)], None), &task));
        let mut other_task = task.clone();
        other_task.data.done_test = "cargo test --all".into();
        assert_ne!(fp, plan_fingerprint(&base, &other_task));
        // Order of checks matters (it is the order they run in).
        let two =
            settings(vec![check("build", "cargo build", 600), check("lint", "cargo clippy", 600)], Some("pytest -q"));
        let swapped =
            settings(vec![check("lint", "cargo clippy", 600), check("build", "cargo build", 600)], Some("pytest -q"));
        assert_ne!(plan_fingerprint(&two, &task), plan_fingerprint(&swapped, &task));
    }
}
