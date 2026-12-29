//! Names that no two pieces of work share: branches, checkouts, exec ids, and the fingerprints in them.

use andaime_store::{GateRow, TaskRow};
use std::fmt::Write as _;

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
