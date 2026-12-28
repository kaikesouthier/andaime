//! One gate attempt's runner: merge, checks, task done-test, project done-test and audit. Never
//! writes terminal gate/task state, never moves main and never deletes branches: that is the
//! committer's job.

#![allow(clippy::result_large_err, clippy::too_many_arguments)]

use super::audit::{self, Audit, Review};
use super::baseline::{self, BaselineCheck, BaselineVerdict, Doubt};
use super::below::{self, Ground, Start};
use super::chance::{self, OnMain, Second};
use super::commit::GateCommitter;
use super::env::{self, env_from_worker};
use super::failure::{self, EnvFault};
use super::metrics::GateMetrics;
use super::{AUDIT_TRIES, ExecCall, GateError, GateExec, GateWorker, counts, groups, lately, rounds};
use crate::git::{MAIN, full_sha};
use crate::run::repo::{self, DONE_TEST_TIMEOUT_SECS, REPO_TIMEOUT, first_line, short_commit, task_branch};
use crate::run::{CacheMode, RunEvent, pace};
use andaime_core::ToolOutput;
use andaime_store::{
    AttemptState, AttemptTimings, EnvIdentity, GateAttemptRow, GateCheck, GateRow, Level, MainTest, NewEvent, TaskRow,
    TestCounts, now_ms,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The size of the diff the audit gets.
const DIFF_BYTES: usize = 32 * 1024;
/// Whether the task's own done-test runs before the configured project checks and the audit: it is
/// cheap. One that is a project check too is not, so it runs beside the audit, before the others.
/// Order is a scheduling choice only: every check still runs on the same exact merge tree for a
/// passing attempt. Integration request: expose `[project.gate] done_test_first` (recommended true,
/// compatibility default false per the hardening plan).
const DONE_TEST_FIRST: bool = true;

/// Everything the runner fixes about one attempt's driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptPlan {
    pub attempt_id: i64,
    pub gate_id: i64,
    pub task_id: String,
    pub attempt_no: u32,
    pub worker: String,
    pub dir: String,
    pub gate_branch: String,
    pub plan_fp: String,
}

impl AttemptPlan {
    #[must_use]
    pub fn of(attempt: &GateAttemptRow) -> Self {
        Self {
            attempt_id: attempt.id,
            gate_id: attempt.gate_id,
            task_id: attempt.task_id.clone(),
            attempt_no: attempt.attempt_no,
            worker: attempt.worker_id.clone().unwrap_or_default(),
            dir: attempt.checkout_dir.clone(),
            gate_branch: attempt.gate_branch.clone(),
            plan_fp: attempt.plan_fp.clone(),
        }
    }
}

/// How one attempt ended before the committer's decision.
pub enum AttemptOutcome {
    Ready {
        checks: Vec<GateCheck>,
        tests: Option<TestCounts>,
        sample: Option<TestCounts>,
        main_test: Option<MainTest>,
        timings: AttemptTimings,
    },
    /// The merge into the branch `onto` conflicted; conclusive only if that is still at `base`.
    Conflict {
        base: String,
        onto: String,
        files: Vec<String>,
    },
    /// Main moved away from `base` at a checkpoint, and what was checked on it does not count any
    /// more.
    Stale {
        base: String,
        merged: String,
    },
    SentBack {
        checks: Vec<GateCheck>,
        reason: String,
        cause: &'static str,
    },
    Held {
        checks: Vec<GateCheck>,
        reason: String,
        cause: &'static str,
    },
    /// No worker now; the attempt stays active.
    Wait(String),
    WorkerGone(String),
    /// A failure that is not the task's: failures + 1, a new attempt later.
    Infra(GateError),
    /// An audit sent the work back while its checks ran, and the task went back with that at once.
    /// What the checks found since, if one failed.
    Told {
        late: Option<String>,
    },
    /// The attempt row is no longer running or its plan/branch/env moved.
    Superseded {
        cause: &'static str,
        reason: String,
    },
    Paused,
    Stopped,
}

/// How a check ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ran {
    Passed,
    /// What its output says of the failure ([`failure::failure_report`]).
    Failed(String),
    /// Not the command's doing: the worker could not run it.
    Broken(String),
}

/// One job of the attempt's check/audit run: a configured check or the task's done-test.
/// `check_index`/`step_index` keep the legacy check order, positions and exec-id step numbers:
/// running the task done-test first changes only execution order, never what is verified.
struct GateStep {
    name: String,
    command: String,
    /// The configured timeout clamped to the worker shell's maximum (also the cache key's).
    timeout_secs: u32,
    /// The cache slot: `check:<name>` or `done-test`.
    slot: String,
    cacheable: bool,
    /// This step is a configured project check.
    is_check: bool,
    /// This step's result is the task's done-test result.
    is_done_test: bool,
    /// This step runs the project's done-test command, so its output is main's verdict too: the
    /// same command never runs twice on the same tree.
    is_project_test: bool,
    /// Index into the checks vector that displays this step.
    check_index: usize,
    /// The matching `done-test` display entry when a configured check doubles as the task
    /// done-test (deduplicated command).
    done_check_index: Option<usize>,
    /// Exec-id step index (`check<step_index>-...`): configured index or `checks.len()`.
    step_index: usize,
    /// Only what failed lately of a check that the group runs in full ([`lately`]). Nothing but the change's own
    /// fault ends the attempt here. The command of the whole check, for a second run takes the files that failed.
    sieve: Option<String>,
}

/// The completed phase of `run_attempt` after checks and project done-test.
struct ChecksDone {
    checks: Vec<GateCheck>,
    tests: Option<TestCounts>,
    sample: Option<TestCounts>,
    main_test: Option<MainTest>,
    timings: AttemptTimings,
}

/// The completed audit loop, kept separate from the concurrent check state so neither clobbers
/// the other's persisted progress.
struct AuditRun {
    result: Result<AuditEnd, AttemptOutcome>,
    audits: u32,
    no_verdicts: u32,
    audit_ms: u64,
    check: Option<GateCheck>,
}

/// How the audit loop ended an attempt.
enum AuditEnd {
    Approved,
    SendBack(String),
    Held(String),
}

/// Records a gate event (best effort, like the gate always did).
pub(super) async fn record_gate_event(
    ctx: &crate::run::RunCtx,
    level: Level,
    task: &str,
    title: String,
    detail: String,
) {
    let event = NewEvent { level, kind: "gate", subject: task.to_owned(), title, detail, link: "tasks" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "could not record a gate event");
    }
}

fn superseded_not_running() -> AttemptOutcome {
    AttemptOutcome::Superseded { cause: "attempt_not_running", reason: "the attempt is no longer running".to_owned() }
}

pub(super) fn map_call_error(e: GateError) -> AttemptOutcome {
    match e {
        GateError::Stopped => AttemptOutcome::Stopped,
        GateError::Paused => AttemptOutcome::Paused,
        GateError::WorkerGone(why) => AttemptOutcome::WorkerGone(why),
        GateError::NoWorker => AttemptOutcome::Wait(GateError::NoWorker.to_string()),
        GateError::NoAnswer(secs) => {
            AttemptOutcome::WorkerGone(format!("the gate worker did not answer within {secs} s"))
        }
        GateError::Hub(
            crate::hub::HubError::NoSuchWorker(worker)
            | crate::hub::HubError::Revoked(worker)
            | crate::hub::HubError::NotConnected(worker),
        ) => AttemptOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")),
        e => AttemptOutcome::Infra(e),
    }
}

/// A merge candidate the controller's own repository bears out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CheckedMerge {
    pub base: String,
    /// The task-branch head the worker merged (the recorded `task_head_sha`).
    pub head: String,
    /// The merge commit: `base` itself for a verified no-op.
    pub commit: String,
    pub tree: String,
    pub no_op: bool,
}

/// What the controller made of a worker's merge answer.
pub(super) enum MergeVerdict {
    Accepted(CheckedMerge),
    /// The task branch moved while the merge ran: a clean supersession, not a failure.
    BranchMoved(String),
    /// The answer does not describe a valid merge of the controller's repository: a worker fault.
    Invalid(String),
}

/// What a merge answer is expected to say: the batch step's base and recorded head, the gate
/// branch it is pushed to, the task branch and its head read before the merge call.
pub(super) struct MergeExpect<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub gate_branch: &'a str,
    pub branch: &'a str,
    pub branch_before: Option<&'a str>,
}

/// Whether a check that could not run failed because its worker lost the checkout (as opposed
/// to a missing toolchain or another infrastructure fault): a worker fault, not the task's.
pub(super) fn broken_check_is_lost_checkout(why: &str) -> bool {
    let lower = why.to_ascii_lowercase();
    (lower.contains("working directory") && lower.contains("does not exist"))
        || lower.contains("not a checkout")
        || lower.contains("no git directory")
}

/// Whether `base` is on main's history (main itself or an ancestor of main).
pub(super) async fn base_on_main(
    repos: &crate::git::Repos,
    project: &str,
    main: Option<&str>,
    base: &str,
) -> Result<bool, GateError> {
    let Some(main) = main else { return Ok(false) };
    if base == main {
        return Ok(true);
    }
    if !full_sha(base) || !repos.has_commit(project, base).await? {
        return Ok(false);
    }
    Ok(repos.is_ancestor(project, base, main).await?)
}

/// Assesses a worker's `repo merge` answer against the controller's own repository. A no-op
/// (the task head is already contained in the base) is accepted without a gate branch; a real
/// merge must be a fresh two-parent commit `[base, head]` pushed to the gate branch; a task
/// branch that moved while the merge ran is a clean supersession; anything else is invalid.
pub(super) async fn assess_merge(
    ctx: &crate::run::RunCtx,
    expect: &MergeExpect<'_>,
    merged: &Value,
) -> Result<MergeVerdict, GateError> {
    let (repos, project) = (&ctx.repos, &ctx.settings.project);
    let (Some(base), Some(commit)) = (text(merged, "base"), text(merged, "commit")) else {
        return Ok(MergeVerdict::Invalid(format!("the merge answered without its commits: {merged}")));
    };
    if !full_sha(&base) || !full_sha(&commit) {
        return Ok(MergeVerdict::Invalid(format!("the merge answered {base:?} and {commit:?}, not commit ids")));
    }
    if let Some(want) = expect.base
        && base != want
    {
        return Ok(MergeVerdict::Invalid(format!("the merge merged onto {base}, not the expected {want}")));
    }
    let answer_head = text(merged, "head").filter(|h| full_sha(h));
    let no_op_flag = merged.get("no_op").and_then(Value::as_bool) == Some(true);
    let branch_now = repos.rev(project, expect.branch).await?;
    let main_now = repos.rev(project, MAIN).await?;
    let base_ok = base_on_main(repos, project, main_now.as_deref(), &base).await?;

    if no_op_flag || commit == base {
        if no_op_flag && commit != base {
            return Ok(MergeVerdict::Invalid(format!(
                "the merge reported a no-op but answered commit {commit} instead of its base {base}"
            )));
        }
        // The merged task head: from the worker when it says, else the recorded head, else the
        // head read before the merge call (an older worker's no-op answer is only `commit == base`).
        let head = match (answer_head, expect.head.map(str::to_owned), expect.branch_before.map(str::to_owned)) {
            (Some(h), _, _) => h,
            (None, Some(want), _) => want,
            (None, None, Some(before)) => before,
            (None, None, None) => {
                return Ok(MergeVerdict::Invalid(format!(
                    "the merge reported a no-op for {base} without the task head of {}",
                    expect.branch
                )));
            }
        };
        if let Some(want) = expect.head
            && head != want
        {
            return Ok(if branch_now.as_deref() == Some(want) {
                MergeVerdict::Invalid(format!("the merge reported a no-op at {head}, not the recorded head {want}"))
            } else {
                MergeVerdict::BranchMoved(format!("the task branch {} moved while the merge ran", expect.branch))
            });
        }
        if !repos.has_commit(project, &head).await? {
            return Ok(MergeVerdict::Invalid(format!(
                "the merge reported a no-op with head {head}, which is not a commit in the repository"
            )));
        }
        // The no-op is only sound while the branch still points at that head: a later commit
        // would otherwise be dropped when the attempt marks the task merged.
        match branch_now.as_deref() {
            Some(now) if now == head => {}
            Some(now) => {
                return Ok(MergeVerdict::BranchMoved(format!(
                    "the task branch {} moved from {} to {now} while the merge ran",
                    expect.branch,
                    short_commit(&head)
                )));
            }
            None => {
                return Ok(MergeVerdict::BranchMoved(format!(
                    "the task branch {} was deleted while the merge ran",
                    expect.branch
                )));
            }
        }
        if expect.base.is_none() && !base_ok {
            return Ok(MergeVerdict::Invalid(format!(
                "the merge answered base {base}, which is not on main's history (its parents are {base})"
            )));
        }
        if !repos.is_ancestor(project, &head, &base).await? {
            return Ok(MergeVerdict::Invalid(format!(
                "the merge reported a no-op, but {head} is not contained in {base}"
            )));
        }
        let tree = repos.tree(project, &base).await?;
        return Ok(MergeVerdict::Accepted(CheckedMerge { commit: base.clone(), base, head, tree, no_op: true }));
    }

    // A real merge: the pushed gate branch must be the answered commit.
    if !expect.gate_branch.is_empty() {
        let pushed = repos.rev(project, expect.gate_branch).await?;
        if pushed.as_deref() != Some(commit.as_str()) {
            let at = pushed.as_deref().unwrap_or("nothing");
            return Ok(MergeVerdict::Invalid(format!(
                "the merge answered {commit}, but {} is at {at}",
                expect.gate_branch
            )));
        }
    }
    let parents = repos.parents(project, &commit).await?;
    let head = if let Some(h) = answer_head {
        h
    } else if parents.len() == 2 && parents.first().map(String::as_str) == Some(base.as_str()) {
        // Older worker: the merged task head is the merge commit's second parent.
        parents.get(1).cloned().unwrap_or_default()
    } else {
        return Ok(MergeVerdict::Invalid(format!(
            "{commit} is not {base} merged with {}: its parents are {}",
            expect.branch,
            parents.join(" ")
        )));
    };
    if parents != [base.clone(), head.clone()] {
        return Ok(MergeVerdict::Invalid(format!(
            "{commit} is not {base} merged with {} at {head}: its parents are {}",
            expect.branch,
            parents.join(" ")
        )));
    }
    if let Some(want) = expect.head
        && head != want
    {
        if branch_now.as_deref() != Some(want) {
            return Ok(MergeVerdict::BranchMoved(format!(
                "the task branch {} moved while the merge ran",
                expect.branch
            )));
        }
        return Ok(MergeVerdict::Invalid(format!("the merge merged {head}, not the recorded task head {want}")));
    }
    // A branch-head race is a clean supersession, never a worker fault.
    match branch_now.as_deref() {
        Some(now) if now == head => {}
        Some(now) => {
            return Ok(MergeVerdict::BranchMoved(format!(
                "the task branch {} moved from {} to {now} while the merge ran",
                expect.branch,
                short_commit(&head)
            )));
        }
        None => {
            return Ok(MergeVerdict::BranchMoved(format!(
                "the task branch {} was deleted while the merge ran",
                expect.branch
            )));
        }
    }
    if expect.base.is_none() && !base_ok {
        return Ok(MergeVerdict::Invalid(format!(
            "the merge answered base {base}, which is not on main's history (the merge {commit} has parents {})",
            parents.join(" ")
        )));
    }
    let tree = repos.tree(project, &commit).await?;
    Ok(MergeVerdict::Accepted(CheckedMerge { base, head, commit, tree, no_op: false }))
}

/// Whether `worker` can go on with this attempt. One that only went silent a moment ago is waited
/// for: what it runs goes on meanwhile.
async fn still_worker(ctx: &crate::run::RunCtx, exec: &Arc<dyn GateExec>, worker: &str) -> Result<(), AttemptOutcome> {
    if super::exec::goes_on(ctx, exec, worker).await.map_err(map_call_error)? {
        Ok(())
    } else {
        Err(AttemptOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")))
    }
}

/// Goes on while what is found out on `base` helps the task to land. Main itself always does. With
/// a landing lane ([`super::pooled`]) so does a main of before, and the work this one builds on (see
/// [`below`]): the lane checks what passed once more, together, on the main of that moment.
async fn base_counts(ctx: &crate::run::RunCtx, task: &TaskRow, base: &str, merged: &str) -> Result<(), AttemptOutcome> {
    let stale = || AttemptOutcome::Stale { base: base.to_owned(), merged: merged.to_owned() };
    let main = ctx.repos.rev(&ctx.settings.project, MAIN).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
    if main.as_deref() == Some(base) {
        return Ok(());
    }
    if !super::pooled(ctx).await {
        return Err(stale());
    }
    match below::ground(ctx, task, base).await.map_err(AttemptOutcome::Infra)? {
        Ground::Main | Ground::Lower(_) => Ok(()),
        Ground::Gone => {
            Err(below::moved(task).map_or_else(stale, |(cause, reason)| AttemptOutcome::Superseded { cause, reason }))
        }
    }
}

/// Verifies a recorded candidate is still the repository's: the gate branch and commit exist,
/// the parents are `[base, task_head]` and the tree matches. A verified no-op candidate
/// (`commit == base`) has no merge commit: its head must be contained in `base`, the tree must
/// be `base`'s tree, and the task branch must still be at its head.
async fn verify_candidate(
    ctx: &crate::run::RunCtx,
    base: &str,
    head: &str,
    commit: &str,
    tree: &str,
    gate_branch: &str,
    branch: &str,
) -> Result<(), AttemptOutcome> {
    let project = &ctx.settings.project;
    let repos = &ctx.repos;
    let has = repos.has_commit(project, commit).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
    if !has {
        return Err(AttemptOutcome::Infra(GateError::Worker(format!(
            "the attempt's merge commit {commit} is no longer in the repository"
        ))));
    }
    if commit == base {
        let contained = full_sha(head)
            && repos.has_commit(project, head).await.map_err(|e| AttemptOutcome::Infra(e.into()))?
            && repos.is_ancestor(project, head, base).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
        if !contained {
            return Err(AttemptOutcome::Infra(GateError::Worker(format!(
                "the attempt's no-op merge of {base} with {branch} at {head} is not a no-op"
            ))));
        }
        let actual_tree = repos.tree(project, base).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
        if actual_tree != tree {
            return Err(AttemptOutcome::Infra(GateError::Worker(format!("{base} has tree {actual_tree}, not {tree}"))));
        }
        let branch_now = repos.rev(project, branch).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
        if branch_now.as_deref() != Some(head) {
            return Err(AttemptOutcome::Superseded {
                cause: "task_branch_changed",
                reason: format!("the task branch {branch} moved while the attempt ran"),
            });
        }
        return Ok(());
    }
    let parents = repos.parents(project, commit).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
    if parents != [base, head] {
        return Err(AttemptOutcome::Infra(GateError::Worker(format!(
            "{commit} is not {base} merged with {branch} at {head}: its parents are {}",
            parents.join(" ")
        ))));
    }
    let actual_tree = repos.tree(project, commit).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
    if actual_tree != tree {
        return Err(AttemptOutcome::Infra(GateError::Worker(format!("{commit} has tree {actual_tree}, not {tree}"))));
    }
    let pushed = repos.rev(project, gate_branch).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
    if pushed.as_deref() != Some(commit) {
        let at = pushed.as_deref().unwrap_or("nothing");
        return Err(AttemptOutcome::Infra(GateError::Worker(format!(
            "the attempt's gate branch {gate_branch} is at {at}, not {commit}"
        ))));
    }
    Ok(())
}

/// Runs one attempt to its boundary. Never writes terminal gate/task state or moves main.
#[allow(clippy::too_many_arguments)]
pub async fn run_attempt(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    committer: &GateCommitter,
    attempt: GateAttemptRow,
    entry: GateRow,
    task: TaskRow,
) -> AttemptOutcome {
    let project = ctx.settings.project.clone();
    let fresh = match ctx.store.gate_attempt(attempt.id).await {
        Ok(Some(row)) if row.state == AttemptState::Running => row,
        Ok(_) => return superseded_not_running(),
        Err(e) => return AttemptOutcome::Infra(e.into()),
    };
    let plan_fp = repo::plan_fingerprint(&ctx.settings, &task);
    if fresh.plan_fp != plan_fp {
        return AttemptOutcome::Superseded {
            cause: "plan_changed",
            reason: "the check plan changed while the attempt ran".to_owned(),
        };
    }
    if crate::run::run_paused(ctx).await {
        return AttemptOutcome::Paused;
    }
    let worker = fresh.worker_id.clone().unwrap_or_default();
    if worker.is_empty() {
        return AttemptOutcome::WorkerGone("the attempt has no worker".to_owned());
    }
    if let Err(outcome) = still_worker(ctx, exec, &worker).await {
        return outcome;
    }
    let info = exec.worker_info(&worker);
    let base_env = info.as_ref().map_or_else(EnvIdentity::default, |w| env_from_worker(&project, w));
    if base_env.tag() != fresh.env_tag {
        return AttemptOutcome::Superseded {
            cause: "env_changed",
            reason: "the gate worker's environment changed while the attempt ran".to_owned(),
        };
    }
    let base_env_tag = base_env.tag();
    let dir = fresh.checkout_dir.clone();
    let gate_branch = fresh.gate_branch.clone();
    let attempt_no = fresh.attempt_no;
    let id_for = |step: &str| repo::gate_exec_id(&task.id, entry.id, attempt_no, step);
    let call = |step: &str, tool: &str, input: Value, cwd: Option<&str>, timeout: Duration| ExecCall {
        worker: worker.clone(),
        id: id_for(step),
        tool: tool.into(),
        input,
        cwd: cwd.map(str::to_owned),
        timeout,
    };
    let mut timings = fresh.timings;
    let branch = task_branch(&task);

    // ---- 1. Merge (only when the candidate is not recorded yet) -------------------------------
    let (base, head, commit, tree) = if let (Some(base), Some(head), Some(commit), Some(tree)) =
        (fresh.base_sha.clone(), fresh.task_head_sha.clone(), fresh.merged_sha.clone(), fresh.tree_sha.clone())
    {
        match ctx.repos.rev(&project, &branch).await {
            Ok(head_now) if head_now.as_deref() == Some(head.as_str()) => {}
            Ok(_) => {
                return AttemptOutcome::Superseded {
                    cause: "task_branch_changed",
                    reason: format!("the task branch {branch} moved while the attempt ran"),
                };
            }
            Err(e) => return AttemptOutcome::Infra(e.into()),
        }
        if let Err(outcome) = verify_candidate(ctx, &base, &head, &commit, &tree, &gate_branch, &branch).await {
            return outcome;
        }
        (base, head, commit, tree)
    } else {
        if crate::run::run_paused(ctx).await {
            return AttemptOutcome::Paused;
        }
        if let Err(outcome) = still_worker(ctx, exec, &worker).await {
            return outcome;
        }
        let branch_before = match ctx.repos.rev(&project, &branch).await {
            Ok(head) => head,
            Err(e) => return AttemptOutcome::Infra(e.into()),
        };
        let onto = match below::start(ctx, &task).await {
            Ok(Start::Main) => MAIN.to_owned(),
            Ok(Start::Lower(lower)) => lower.branch,
            Ok(Start::Not) => {
                let (cause, reason) = below::moved(&task).unwrap_or((below::MOVED, String::new()));
                return AttemptOutcome::Superseded { cause, reason };
            }
            Err(e) => return AttemptOutcome::Infra(e),
        };
        let message = format!("Merge {branch}: {}", task.title);
        let input = repo::merge_input(&project, &dir, &branch, &onto, &gate_branch, &message);
        let started = Instant::now();
        let out = match exec.exec(call("merge", "repo", input, None, REPO_TIMEOUT), &ctx.shutdown).await {
            Ok(out) => out,
            Err(e) => return map_call_error(e),
        };
        let merged = match repo::repo_answer("merge", &out) {
            Ok(v) => v,
            Err(why) if why.contains("is not in the repository") && why.contains("branch") => {
                return AttemptOutcome::Superseded {
                    cause: "task_branch_changed",
                    reason: format!("the task branch {branch} is not in the repository: {why}"),
                };
            }
            Err(why) => return AttemptOutcome::Infra(GateError::Worker(format!("repo merge: {why}"))),
        };
        if merged.get("merged").and_then(Value::as_bool) != Some(true) {
            let files = strings(merged.get("conflicts"));
            return match text(&merged, "base") {
                Some(base) if full_sha(&base) => AttemptOutcome::Conflict { base, onto, files },
                _ => AttemptOutcome::Infra(GateError::Worker(format!(
                    "the merge conflict answered without a base commit: {merged}"
                ))),
            };
        }
        // The base of a merge onto main has to be main's. One onto other work has to be that work.
        let lower = if onto == MAIN { None } else { text(&merged, "base") };
        if let Some(base) = &lower
            && let Err(outcome) = base_counts(ctx, &task, base, "").await
        {
            return outcome;
        }
        let expect = MergeExpect {
            base: lower.as_deref(),
            head: None,
            gate_branch: &gate_branch,
            branch: &branch,
            branch_before: branch_before.as_deref(),
        };
        let checked = match assess_merge(ctx, &expect, &merged).await {
            Ok(MergeVerdict::Accepted(found)) => found,
            Ok(MergeVerdict::BranchMoved(reason)) => {
                return AttemptOutcome::Superseded { cause: "task_branch_changed", reason };
            }
            Ok(MergeVerdict::Invalid(reason)) => {
                return AttemptOutcome::Superseded { cause: "worker_fault", reason };
            }
            Err(e) => return AttemptOutcome::Infra(e),
        };
        let (base, head, commit, tree) = (checked.base, checked.head, checked.commit, checked.tree);
        match ctx.store.attempt_record_candidate(fresh.id, &base, &head, &commit, &tree).await {
            Ok(true) => {}
            Ok(false) => return superseded_not_running(),
            Err(e) => return AttemptOutcome::Infra(e.into()),
        }
        if let Err(outcome) = base_counts(ctx, &task, &base, &commit).await {
            return outcome;
        }
        timings.merge_ms =
            timings.merge_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        match ctx.store.attempt_progress(fresh.id, &fresh.checks, fresh.audits, fresh.no_verdicts, &timings).await {
            Ok(true) => {}
            Ok(false) => return superseded_not_running(),
            Err(e) => return AttemptOutcome::Infra(e.into()),
        }
        (base, head, commit, tree)
    };
    // What belongs to the owner is not looked at any further: no check could make it right.
    let changed = match ctx.repos.changed_files(&project, &base, &commit).await {
        Ok(changed) => changed,
        Err(e) => return AttemptOutcome::Infra(e.into()),
    };
    if let Some(reason) = crate::run::reads::more_than_answers(&ctx.settings, &changed) {
        return AttemptOutcome::SentBack { checks: fresh.checks, reason, cause: "owners_file" };
    }
    match crate::brief::keeps_out(&ctx.store, &project, &ctx.settings.gate.owned, &changed).await {
        Ok(None) => {}
        Ok(Some(reason)) => return AttemptOutcome::SentBack { checks: fresh.checks, reason, cause: "owners_file" },
        Err(e) => return AttemptOutcome::Infra(e.into()),
    }

    // Prove the checkout the checks will run in is the merge commit's tree and is clean. The
    // verify exec id carries the env tag so a rebooted worker cannot replay an old proof.
    if info.as_ref().is_some_and(|w| w.verify_checkout) && !crate::run::run_paused(ctx).await {
        if let Err(outcome) = still_worker(ctx, exec, &worker).await {
            return outcome;
        }
        let verify_step = format!("verify{}", repo::env_suffix(&base_env_tag));
        let ask = repo::verify_checkout_input(&dir, &commit, &tree);
        let out = match exec.exec(call(&verify_step, "repo", ask, None, REPO_TIMEOUT), &ctx.shutdown).await {
            Ok(out) => out,
            Err(e) => return map_call_error(e),
        };
        let answer = match repo::repo_answer("verify_checkout", &out) {
            Ok(v) => v,
            Err(why) => return AttemptOutcome::Infra(GateError::Worker(format!("repo verify_checkout: {why}"))),
        };
        if !checkout_matches(&answer, &commit, &tree) {
            return AttemptOutcome::Infra(GateError::Worker(format!(
                "the gate checkout is not the verified merge tree: {answer}"
            )));
        }
    }

    // ---- 2. Probe, then the cheap task done-test, then checks and audit concurrently ----------
    let mut env = base_env;
    let cache_requested = ctx.settings.gate.cache == CacheMode::Run && info.as_ref().is_some_and(|w| w.verify_checkout);
    if cache_requested
        && let Some(probe) = ctx.settings.gate.toolchain_probe.as_deref().map(str::trim).filter(|p| !p.is_empty())
    {
        if crate::run::run_paused(ctx).await {
            return AttemptOutcome::Paused;
        }
        if let Err(outcome) = still_worker(ctx, exec, &worker).await {
            return outcome;
        }
        let step = env::probe_step(probe);
        let (ask, secs_dur) = shell(probe, env::PROBE_TIMEOUT_SECS);
        let probed = match exec.exec(call(&step, "shell", ask, Some(&dir), secs_dur), &ctx.shutdown).await {
            Ok(out) => Some(out),
            Err(GateError::Stopped) => return AttemptOutcome::Stopped,
            Err(GateError::Paused) => return AttemptOutcome::Paused,
            Err(e @ GateError::WorkerGone(_)) => return map_call_error(e),
            Err(e) => {
                tracing::warn!(
                    task = %task.id, entry = entry.id, error = %e,
                    "the toolchain probe failed; the cache is off for this attempt"
                );
                None
            }
        };
        if let Some(out) = probed
            && let Some(digest) = env::toolchain_digest(probe, &out)
        {
            env.toolchain_digest = digest;
        }
    }
    let cache_on = cache_requested && env.complete();
    let env_tag = env.tag();
    let verdict_env = if cache_on { env.digest() } else { String::new() };

    // Build the checks in their configured display order (checks..., done-test) and the steps
    // in execution order. A done-test identical to a configured check is deduplicated: the
    // configured check runs once and its result also answers the task's done-test. Either one
    // identical to the project's done-test answers that as well (`is_project_test`).
    let task_test_cmd = task.data.done_test.trim();
    let task_test = !task_test_cmd.is_empty();
    let project_cmd = ctx.settings.done_test.clone().filter(|c| !c.trim().is_empty());
    let is_project_test = |cmd: &str| project_cmd.as_deref().is_some_and(|project| project.trim() == cmd.trim());
    let matching_check =
        task_test.then(|| ctx.settings.checks.iter().position(|c| c.command.trim() == task_test_cmd)).flatten();
    let n_checks = ctx.settings.checks.len();
    let mut checks: Vec<GateCheck> = ctx
        .settings
        .checks
        .iter()
        .map(|c| GateCheck { name: c.name.clone(), state: "queued".into(), ..GateCheck::default() })
        .collect();
    if task_test {
        checks.push(GateCheck { name: "done-test".into(), state: "queued".into(), ..GateCheck::default() });
    }
    let done_index = task_test.then(|| checks.len().saturating_sub(1));
    let mut steps: Vec<GateStep> = ctx
        .settings
        .checks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let serves_done = matching_check == Some(i);
            GateStep {
                name: c.name.clone(),
                command: c.command.clone(),
                timeout_secs: repo::normalized_timeout(c.timeout_secs),
                slot: format!("check:{}", c.name),
                cacheable: cache_on && c.cache != Some(CacheMode::Off),
                is_check: true,
                is_done_test: serves_done,
                is_project_test: is_project_test(&c.command),
                check_index: i,
                done_check_index: if serves_done { done_index } else { None },
                step_index: i,
                sieve: None,
            }
        })
        .collect();
    if task_test && matching_check.is_none() {
        steps.push(GateStep {
            name: "done-test".into(),
            command: task_test_cmd.to_owned(),
            timeout_secs: repo::normalized_timeout(DONE_TEST_TIMEOUT_SECS),
            slot: "done-test".into(),
            cacheable: cache_on,
            is_check: false,
            is_done_test: true,
            is_project_test: is_project_test(task_test_cmd),
            check_index: done_index.unwrap_or(n_checks),
            done_check_index: None,
            step_index: n_checks,
            sieve: None,
        });
    }
    let mut timings = fresh.timings;
    let mut tests: Option<TestCounts> = None;
    let mut main_test: Option<MainTest> = None;
    let audits = fresh.audits;
    let no_verdicts = fresh.no_verdicts;

    // Reject a placeholder/no-op task done-test before any expensive project check runs. It is
    // a packet fault, never charged to the task's send-back budget.
    if task_test
        && matching_check.is_none()
        && let Some(why) = failure::noop_done_test(task_test_cmd)
    {
        let reason = format!("The task's done-test is not a real test: {why}. Command: `{task_test_cmd}`");
        if let Some(i) = done_index {
            set(&mut checks, i, "fail", reason.clone(), false, Some(0));
        }
        if let Err(outcome) = persist_checks(ctx, fresh.id, &checks).await {
            return outcome;
        }
        return AttemptOutcome::SentBack { checks, reason, cause: "packet_noop_done_test" };
    }

    let mut order: Vec<usize> = (0..steps.len()).collect();
    if DONE_TEST_FIRST && task_test {
        let done_pos = matching_check.unwrap_or(steps.len().saturating_sub(1));
        order.retain(|i| *i != done_pos);
        order.insert(0, done_pos);
    }
    // Whether something is left to the group, which then runs the project's done-test too.
    let mut leaves = false;
    if groups::check_long(ctx).await {
        let long = |i: &usize| ctx.settings.checks.get(*i).is_some_and(crate::run::Check::long);
        for i in order.extract_if(.., |i| long(i)).collect::<Vec<_>>() {
            leaves = true;
            let done = steps.get(i).and_then(|step| step.done_check_index);
            for i in [Some(i), done].into_iter().flatten() {
                set(&mut checks, i, "queued", groups::LEFT.to_owned(), false, None);
            }
            let Some(check) = ctx.settings.checks.get(i) else { continue };
            let Some(command) = lately::first(ctx, check, &commit).await else { continue };
            order.push(steps.len());
            steps.push(GateStep {
                name: check.name.clone(),
                command,
                timeout_secs: repo::normalized_timeout(check.timeout_secs),
                slot: format!("check:{}", check.name),
                cacheable: cache_on && check.cache != Some(CacheMode::Off),
                is_check: true,
                is_done_test: false,
                is_project_test: false,
                check_index: i,
                done_check_index: None,
                step_index: n_checks.saturating_add(1).saturating_add(i),
                sieve: Some(check.command.clone()),
            });
        }
    }
    let mut order = order.into_iter();
    // Phase A: run the task's own done-test alone, so an invalid command or failing cheap test
    // costs milliseconds instead of the full CI.
    if DONE_TEST_FIRST
        && task_test
        && matching_check.is_none()
        && let Some(first) = order.next()
        && let Some(step) = steps.get(first)
    {
        let outcome = run_gate_step(
            ctx,
            exec,
            metrics,
            &fresh,
            &entry,
            &task,
            &worker,
            info.as_ref(),
            &dir,
            &base,
            &commit,
            &tree,
            &env,
            &env_tag,
            &verdict_env,
            cache_on,
            step,
            &mut checks,
            &mut tests,
            &mut main_test,
            &mut timings,
        )
        .await;
        if let Some(outcome) = outcome {
            return outcome;
        }
        if let Err(outcome) = persist_progress(ctx, fresh.id, &checks, audits, no_verdicts, &timings).await {
            return outcome;
        }
    }

    // ---- 3. Diff, then checks + project done-test overlap the audit ---------------------------
    if crate::run::run_paused(ctx).await {
        return AttemptOutcome::Paused;
    }
    if ctx.shutdown.is_cancelled() {
        return AttemptOutcome::Stopped;
    }
    if let Err(outcome) = still_worker(ctx, exec, &worker).await {
        return outcome;
    }
    if let Err(outcome) = base_counts(ctx, &task, &base, &commit).await {
        return outcome;
    }
    let ask = repo::diff_input(&dir, &base, &commit, DIFF_BYTES);
    let out = match exec.exec(call("diff", "repo", ask, None, REPO_TIMEOUT), &ctx.shutdown).await {
        Ok(out) => out,
        Err(e) => return map_call_error(e),
    };
    let diff = match repo::repo_answer("diff", &out) {
        Ok(v) => v,
        Err(why) => return AttemptOutcome::Infra(GateError::Worker(format!("repo diff: {why}"))),
    };
    let dedicated = info.as_ref().is_some_and(|w| w.checkout_commit && w.verify_checkout);
    let audit_dir = if dedicated { repo::audit_dir(&project, entry.id, attempt_no) } else { dir.clone() };
    let audit_checkout: Option<(String, String)> = if dedicated { Some((commit.clone(), tree.clone())) } else { None };
    let check_names: Vec<String> = steps.iter().filter(|s| s.sieve.is_none()).map(|s| s.name.clone()).collect();
    let audit_cancel = ctx.shutdown.child_token();
    let audit_cancel_for_checks = audit_cancel.clone();
    let mut remaining: Vec<usize> = order.collect();
    // What takes minutes waits for the auditor: half of the work comes back, and a worker did nothing else for it.
    let slow = pace::slow(ctx).await;
    let takes_minutes = |i: &usize| steps.get(*i).is_some_and(|step| step.is_check && slow.contains(&step.name));
    remaining.sort_by_key(takes_minutes);
    let (answered, mut answer) = watch::channel(None);
    let audit_ms_before = timings.audit_ms;

    let over = AtomicBool::new(false);
    let told = AtomicBool::new(false);
    let checks_future = async {
        let mut checks = checks;
        let mut tests = tests;
        let mut main_test = main_test;
        let mut timings = timings;
        for idx in &remaining {
            if ctx.shutdown.is_cancelled() {
                audit_cancel_for_checks.cancel();
                return Err(AttemptOutcome::Stopped);
            }
            let Some(step) = steps.get(*idx) else { continue };
            if takes_minutes(idx) {
                let approved = answer.wait_for(Option::is_some).await.is_ok_and(|answer| *answer == Some(true));
                if !approved {
                    return Ok(ChecksDone { checks, tests, sample: None, main_test, timings });
                }
            }
            let outcome = run_gate_step(
                ctx,
                exec,
                metrics,
                &fresh,
                &entry,
                &task,
                &worker,
                info.as_ref(),
                &dir,
                &base,
                &commit,
                &tree,
                &env,
                &env_tag,
                &verdict_env,
                cache_on,
                step,
                &mut checks,
                &mut tests,
                &mut main_test,
                &mut timings,
            )
            .await;
            let outcome = if step.sieve.is_some() {
                let says = if outcome.is_none() { groups::SIEVED } else { groups::LEFT };
                let goes_on = matches!(outcome, None | Some(AttemptOutcome::Superseded { .. }));
                if goes_on {
                    set(&mut checks, step.check_index, "queued", says.to_owned(), false, None);
                    persist_checks(ctx, fresh.id, &checks).await.err()
                } else {
                    outcome
                }
            } else {
                outcome
            };
            if let Some(outcome) = outcome {
                audit_cancel_for_checks.cancel();
                return Err(outcome);
            }
        }
        let mut sample = main_test.as_ref().and_then(|test| test.tests);
        // One that was let through is no verdict on main, and would only fail again.
        let passed = |s: &GateStep| checks.get(s.check_index).is_some_and(|check| check.state == "pass");
        let answered = main_test.is_some() || steps.iter().any(|step| step.is_project_test && passed(step));
        if let Some(cmd) = project_cmd.as_deref().filter(|_| !answered && !leaves) {
            if crate::run::run_paused(ctx).await {
                audit_cancel_for_checks.cancel();
                return Err(AttemptOutcome::Paused);
            }
            if let Err(outcome) = still_worker(ctx, exec, &worker).await {
                audit_cancel_for_checks.cancel();
                return Err(outcome);
            }
            let mut cached_hit = None;
            if cache_on {
                let key = env::check_key(
                    ctx.run_id,
                    &project,
                    "project-test".into(),
                    &tree,
                    &base,
                    cmd,
                    repo::normalized_timeout(DONE_TEST_TIMEOUT_SECS),
                    &env,
                );
                match ctx.store.gate_cache_get(&key.key()).await {
                    Ok(Some(entry)) => {
                        let judged = Some(MainTest {
                            commit: commit.clone(),
                            passed: true,
                            tests: entry.tests,
                            detail: entry.detail,
                            at: now_ms(),
                            env: verdict_env.clone(),
                        });
                        tracing::info!(
                            task = %task.id, entry = fresh.id, check = "project-test", shard = "", cached = true,
                            duration_ms = 0, worker = %worker, env = %env_tag, "gate check"
                        );
                        metrics.record_check(true);
                        cached_hit = Some((entry.tests, judged));
                    }
                    Ok(None) => {
                        tracing::debug!(task = %task.id, entry = fresh.id, check = "project-test", "gate cache miss");
                    }
                    Err(e) => {
                        tracing::warn!(
                            task = %task.id, entry = fresh.id, slot = "project-test", error = %e,
                            "could not read the gate cache"
                        );
                    }
                }
            }
            if let Some((found, judged)) = cached_hit {
                sample = found;
                main_test = judged;
            } else {
                let (ask, secs_dur) = shell(cmd, DONE_TEST_TIMEOUT_SECS);
                let step = repo::project_test_step(cmd, &env_tag);
                let started = Instant::now();
                let out = match exec.exec(call(&step, "shell", ask, Some(&dir), secs_dur), &ctx.shutdown).await {
                    Ok(out) => Some(out),
                    Err(e) => match map_call_error(e) {
                        AttemptOutcome::Stopped => {
                            audit_cancel_for_checks.cancel();
                            return Err(AttemptOutcome::Stopped);
                        }
                        AttemptOutcome::Paused => {
                            audit_cancel_for_checks.cancel();
                            return Err(AttemptOutcome::Paused);
                        }
                        AttemptOutcome::WorkerGone(why) => {
                            audit_cancel_for_checks.cancel();
                            return Err(AttemptOutcome::WorkerGone(why));
                        }
                        other => {
                            if let AttemptOutcome::Infra(e) = other {
                                tracing::info!(error = %e, "the project's done-test could not run in the gate");
                            }
                            None
                        }
                    },
                };
                if let Some(out) = out {
                    if ctx.shutdown.is_cancelled() {
                        audit_cancel_for_checks.cancel();
                        return Err(AttemptOutcome::Stopped);
                    }
                    if let Err(outcome) = still_worker(ctx, exec, &worker).await {
                        audit_cancel_for_checks.cancel();
                        return Err(outcome);
                    }
                    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let found = counts::parse(&out.content);
                    let judged = verdict(&commit, &verdict_env, &out, found);
                    tracing::info!(
                        task = %task.id, entry = fresh.id, check = "project-test", shard = "", cached = false,
                        duration_ms = elapsed, worker = %worker, env = %env_tag, "gate check"
                    );
                    metrics.record_check(false);
                    if cache_on
                        && let Some(test) = &judged
                        && test.passed
                    {
                        let key = env::check_key(
                            ctx.run_id,
                            &project,
                            "project-test".into(),
                            &tree,
                            &base,
                            cmd,
                            repo::normalized_timeout(DONE_TEST_TIMEOUT_SECS),
                            &env,
                        );
                        let entry = env::cache_entry(&key, found, test.detail.clone(), now_ms());
                        if let Err(e) = ctx.store.gate_cache_put(&entry).await {
                            tracing::warn!(
                                task = %task.id, slot = "project-test", error = %e, "could not store a gate cache entry"
                            );
                        } else {
                            tracing::debug!(task = %task.id, slot = "project-test", "gate cache put");
                        }
                    }
                    sample = found;
                    main_test = judged;
                    timings.done_test_ms = timings.done_test_ms.saturating_add(elapsed);
                }
            }
        }
        Ok(ChecksDone { checks, tests, sample, main_test, timings })
    };

    let checks_future = async {
        let result = checks_future.await;
        over.store(true, Ordering::Relaxed);
        result
    };
    let audit_future = async {
        let run = audit_loop(
            ctx,
            exec,
            metrics,
            &fresh,
            &entry,
            &task,
            &head,
            (&base, &commit),
            &diff,
            &worker,
            &audit_dir,
            audit_checkout.as_ref().map(|(c, t)| (c.as_str(), t.as_str())),
            audits,
            no_verdicts,
            audit_ms_before,
            &env_tag,
            check_names,
            &audit_cancel,
        )
        .await;
        if !over.load(Ordering::Relaxed)
            && let Ok(AuditEnd::SendBack(reason)) = &run.result
        {
            told.store(tell_now(ctx, committer, &fresh, &entry, &task, &run, reason).await, Ordering::Relaxed);
        }
        answered.send_replace(Some(matches!(run.result, Ok(AuditEnd::Approved))));
        run
    };
    let (checks_result, audit_run) = tokio::join!(checks_future, audit_future);
    if told.load(Ordering::Relaxed) {
        let (mut checks, late) = match checks_result {
            Ok(done) => (done.checks, None),
            Err(AttemptOutcome::SentBack { checks, reason, .. }) => (checks, Some(reason)),
            Err(_) => return AttemptOutcome::Told { late: None },
        };
        checks.extend(audit_run.check);
        if let Err(e) = ctx.store.attempt_checks(fresh.id, &checks).await {
            tracing::warn!(task = %task.id, error = %e, "could not store what the checks of a task that is back found");
        }
        return AttemptOutcome::Told { late };
    }
    let mut done = match checks_result {
        Ok(done) => done,
        Err(outcome) => {
            // Told one at a time, they would cost the agent and the gate a round each.
            let outcome = match (outcome, &audit_run.result) {
                (AttemptOutcome::SentBack { checks, reason, cause }, Ok(AuditEnd::SendBack(audit))) => {
                    AttemptOutcome::SentBack { checks, reason: format!("{reason}\n\n{audit}"), cause }
                }
                (AttemptOutcome::SentBack { checks, reason, cause }, Ok(AuditEnd::Approved)) => {
                    let remarks = rounds::remarks(audit_run.check.as_slice());
                    AttemptOutcome::SentBack { checks, reason: reason + &remarks, cause }
                }
                (outcome, _) => outcome,
            };
            if !matches!(outcome, AttemptOutcome::Stopped | AttemptOutcome::Paused) {
                let _ = ctx.store.attempt_audit_counters(fresh.id, audit_run.audits, audit_run.no_verdicts).await;
            }
            // The attempt ends for a reason that is not the task's (a sibling landed first, its
            // worker went away): keep the approval it has, for the entry's next attempt.
            if !matches!(outcome, AttemptOutcome::SentBack { .. } | AttemptOutcome::Held { .. })
                && let Some(check) = audit_run.check.filter(|check| check.state == "pass")
            {
                keep_audit(ctx, fresh.id, check).await;
            }
            return outcome;
        }
    };
    let mut timings = done.timings;
    timings.audit_ms = audit_run.audit_ms;
    let audits = audit_run.audits;
    let no_verdicts = audit_run.no_verdicts;
    if let Some(check) = audit_run.check {
        done.checks.push(check);
    }
    match audit_run.result {
        // Stored before the last look at main: when a sibling landed meanwhile, the entry's next
        // attempt finds the approval here.
        Ok(AuditEnd::Approved) => {
            if let Err(outcome) = persist_progress(ctx, fresh.id, &done.checks, audits, no_verdicts, &timings).await {
                return outcome;
            }
        }
        Ok(AuditEnd::SendBack(reason)) => {
            match persist_progress(ctx, fresh.id, &done.checks, audits, no_verdicts, &timings).await {
                Ok(()) => {}
                Err(outcome) => return outcome,
            }
            return AttemptOutcome::SentBack { checks: done.checks, reason, cause: "audit" };
        }
        Ok(AuditEnd::Held(reason)) => {
            match persist_progress(ctx, fresh.id, &done.checks, audits, no_verdicts, &timings).await {
                Ok(()) => {}
                Err(outcome) => return outcome,
            }
            return AttemptOutcome::Held { checks: done.checks, reason, cause: "audit_no_verdict" };
        }
        Err(outcome) => return outcome,
    }

    // ---- 4. Final staleness checkpoint and ready ---------------------------------------------
    if crate::run::run_paused(ctx).await {
        return AttemptOutcome::Paused;
    }
    if ctx.shutdown.is_cancelled() {
        return AttemptOutcome::Stopped;
    }
    if let Err(outcome) = still_worker(ctx, exec, &worker).await {
        return outcome;
    }
    if let Err(outcome) = base_counts(ctx, &task, &base, &commit).await {
        return outcome;
    }
    match ctx
        .store
        .attempt_ready(fresh.id, &done.checks, done.tests, done.sample, done.main_test.as_ref(), &timings)
        .await
    {
        Ok(true) => {}
        Ok(false) => return superseded_not_running(),
        Err(e) => return AttemptOutcome::Infra(e.into()),
    }
    AttemptOutcome::Ready {
        checks: done.checks,
        tests: done.tests,
        sample: done.sample,
        main_test: done.main_test,
        timings,
    }
}

/// Persists only an attempt's checks (and mirrors them to the gate row) while it is running,
/// so the concurrent check and audit loops never overwrite each other's progress.
async fn persist_checks(ctx: &crate::run::RunCtx, attempt_id: i64, checks: &[GateCheck]) -> Result<(), AttemptOutcome> {
    match ctx.store.attempt_checks(attempt_id, checks).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(superseded_not_running()),
        Err(e) => Err(AttemptOutcome::Infra(e.into())),
    }
}

/// Persists checks, audit counters and timings together at phase boundaries and terminal paths.
async fn persist_progress(
    ctx: &crate::run::RunCtx,
    attempt_id: i64,
    checks: &[GateCheck],
    audits: u32,
    no_verdicts: u32,
    timings: &AttemptTimings,
) -> Result<(), AttemptOutcome> {
    match ctx.store.attempt_progress(attempt_id, checks, audits, no_verdicts, timings).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(superseded_not_running()),
        Err(e) => Err(AttemptOutcome::Infra(e.into())),
    }
}

/// How an approval is stored in the audit's check: with the digest of what was approved.
fn approval(digest: &str) -> String {
    format!("approved change {digest}")
}

/// The check in which an audit of this entry already approved exactly this change: in an earlier
/// attempt, or in this one before it was interrupted (`attempt` is its row as the runner found it).
/// Its first line says what was approved, and the auditor's remarks follow.
async fn approved_before(ctx: &crate::run::RunCtx, attempt: &GateAttemptRow, digest: &str) -> Option<GateCheck> {
    let approved = approval(digest);
    let approval_in = |a: &GateAttemptRow| {
        let of_this = |c: &&GateCheck| {
            c.name == rounds::CHECK && c.state == "pass" && c.detail.lines().next() == Some(&*approved)
        };
        a.checks.iter().find(of_this).cloned()
    };
    if let Some(check) = approval_in(attempt) {
        return Some(check);
    }
    match ctx.store.gate_attempts(attempt.gate_id).await {
        Ok(attempts) => attempts.iter().find_map(approval_in),
        Err(e) => {
            tracing::warn!(task = %attempt.task_id, error = %e, "could not read earlier audits; auditing again");
            None
        }
    }
}

/// Sends the task back with what the audit asks for while its checks still run, which may take many
/// times as long: its agent can start on it. Returns whether it did; if not, it goes back when the
/// checks have ended.
async fn tell_now(
    ctx: &crate::run::RunCtx,
    committer: &GateCommitter,
    attempt: &GateAttemptRow,
    entry: &GateRow,
    task: &TaskRow,
    run: &AuditRun,
    reason: &str,
) -> bool {
    let _ = ctx.store.attempt_audit_counters(attempt.id, run.audits, run.no_verdicts).await;
    if let Some(check) = run.check.clone() {
        keep_audit(ctx, attempt.id, check).await;
    }
    committer.told_early(attempt, entry, task, reason).await.unwrap_or_else(|e| {
        tracing::warn!(task = %task.id, error = %e, "could not send a task back before its checks ended");
        false
    })
}

/// Adds the audit's verdict to the stored checks of an attempt that ends before it is ready.
/// Best effort: without an approval the next attempt is audited again.
async fn keep_audit(ctx: &crate::run::RunCtx, attempt_id: i64, check: GateCheck) {
    let kept = match ctx.store.gate_attempt(attempt_id).await {
        Ok(Some(row)) => {
            let mut checks = row.checks;
            checks.retain(|c| c.name != check.name);
            checks.push(check);
            ctx.store.attempt_checks(attempt_id, &checks).await.map(drop)
        }
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = kept {
        tracing::warn!(attempt = attempt_id, error = %e, "could not keep an audit's verdict");
    }
}

/// Sets a step's displayed check state, mirroring a configured check that doubles as the task
/// done-test into the separate `done-test` entry.
fn set_step_check(
    checks: &mut [GateCheck],
    step: &GateStep,
    state: &str,
    detail: String,
    cached: bool,
    duration_ms: Option<u64>,
) {
    set(checks, step.check_index, state, detail.clone(), cached, duration_ms);
    if let Some(i) = step.done_check_index {
        set(checks, i, state, detail, cached, duration_ms);
    }
}

/// The cache keys to try for one step: the exact merged tree + base key, then (when preflight
/// verified the very same tree under the branch's merge base and main has since moved) the
/// preflight key. Reuse stays bound to the exact tree, command, timeout and environment; a
/// moved main with a different merged tree still misses safely.
fn step_cache_keys(
    ctx: &crate::run::RunCtx,
    task: &TaskRow,
    step: &GateStep,
    tree: &str,
    base: &str,
    env: &EnvIdentity,
) -> Vec<andaime_store::CheckKey> {
    let project = &ctx.settings.project;
    let mut keys =
        vec![env::check_key(ctx.run_id, project, step.slot.clone(), tree, base, &step.command, step.timeout_secs, env)];
    if let Some(pre) = &task.data.preflight
        && pre.state == andaime_store::PreflightState::Passed
        && pre.tree == tree
        && !pre.base.is_empty()
        && pre.base != base
    {
        let key = env::check_key(
            ctx.run_id,
            project,
            step.slot.clone(),
            &pre.tree,
            &pre.base,
            &step.command,
            step.timeout_secs,
            env,
        );
        if keys.first().is_none_or(|k| k.key() != key.key()) {
            keys.push(key);
        }
    }
    keys
}

/// Runs one check or task done-test step on the exact merged tree: cache lookup, guarded shell
/// exec, test-count verdict, cache store and failure attribution (environment fault, baseline
/// red main or task failure). A passed step that is also the project's done-test leaves main's
/// verdict on `commit` in `main_test`. Returns `Some(outcome)` when the attempt stops here.
#[allow(clippy::too_many_arguments)]
async fn run_gate_step(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    attempt: &GateAttemptRow,
    entry: &GateRow,
    task: &TaskRow,
    worker: &str,
    info: Option<&GateWorker>,
    dir: &str,
    base: &str,
    commit: &str,
    tree: &str,
    env: &EnvIdentity,
    env_tag: &str,
    verdict_env: &str,
    cache_on: bool,
    step: &GateStep,
    checks: &mut [GateCheck],
    tests: &mut Option<TestCounts>,
    main_test: &mut Option<MainTest>,
    timings: &mut AttemptTimings,
) -> Option<AttemptOutcome> {
    if crate::run::run_paused(ctx).await {
        return Some(AttemptOutcome::Paused);
    }
    if ctx.shutdown.is_cancelled() {
        return Some(AttemptOutcome::Stopped);
    }
    if let Err(outcome) = still_worker(ctx, exec, worker).await {
        return Some(outcome);
    }
    if let Err(outcome) = base_counts(ctx, task, base, commit).await {
        return Some(outcome);
    }
    let project = &ctx.settings.project;
    let whole = step.sieve.as_ref().unwrap_or(&step.command);
    if step.cacheable {
        for key in step_cache_keys(ctx, task, step, tree, base, env) {
            match ctx.store.gate_cache_get(&key.key()).await {
                Ok(Some(found)) => {
                    set_step_check(checks, step, "pass", found.detail.clone(), true, None);
                    if step.is_done_test {
                        *tests = found.tests;
                    }
                    if step.is_project_test {
                        *main_test = remembered_verdict(commit, verdict_env, found.tests);
                    }
                    metrics.record_check(true);
                    tracing::info!(
                        task = %task.id, entry = attempt.id, check = %step.name, shard = "", cached = true,
                        duration_ms = 0, worker = %worker, env = %env_tag, "gate check"
                    );
                    if let Err(outcome) = persist_checks(ctx, attempt.id, checks).await {
                        return Some(outcome);
                    }
                    ctx.emit(RunEvent::Gate);
                    return None;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        task = %task.id, entry = attempt.id, slot = %step.slot, error = %e,
                        "could not read the gate cache"
                    );
                }
            }
        }
    }
    set_step_check(checks, step, "running", String::new(), false, None);
    if let Err(outcome) = persist_checks(ctx, attempt.id, checks).await {
        return Some(outcome);
    }
    ctx.emit(RunEvent::Gate);
    let (ask, secs_dur) = shell(&step.command, step.timeout_secs);
    let step_id = repo::check_step(step.step_index, &step.command, env_tag);
    let started = Instant::now();
    let mut out = match exec
        .exec(
            ExecCall {
                worker: worker.to_owned(),
                id: repo::gate_exec_id(&task.id, entry.id, attempt.attempt_no, &step_id),
                tool: "shell".into(),
                input: ask,
                cwd: Some(dir.to_owned()),
                timeout: secs_dur,
            },
            &ctx.shutdown,
        )
        .await
    {
        Ok(out) => out,
        Err(e) => return Some(map_call_error(e)),
    };
    let judged = |out: &ToolOutput| {
        let found = counts::parse(&out.content);
        (if step.is_done_test { judge_done_test(out, found) } else { judge(out) }, found)
    };
    let (mut ran, mut found) = judged(&out);
    // Whether it failed by chance, and what its agent should know about it if not.
    let mut note = String::new();
    // Why nobody is to blame, though it failed again.
    let mut nobodys = None;
    // What failed each time it ran.
    let mut each = BTreeSet::new();
    if matches!(ran, Ran::Failed(_))
        && (step.is_check || step.is_project_test)
        && !failure::could_not_run(&step.command, &out)
        && let Some(w) = info
    {
        let dir = format!(
            "{}.again",
            baseline::baseline_dir(project, entry.id, attempt.attempt_no, step.step_index, &attempt.checkout_dir)
        );
        let prefix =
            format!("{}.again{}", repo::gate_exec_prefix(&task.id, entry.id, attempt.attempt_no), step.step_index);
        let req = BaselineCheck {
            worker,
            info: w,
            base_commit: commit,
            base_tree: tree,
            env,
            env_tag,
            cache_on,
            doubt: Doubt::Nothing,
            is_main: false,
            name: &step.name,
            slot: &step.slot,
            command: whole,
            timeout_secs: step.timeout_secs,
            exec_prefix: &prefix,
            dir: &dir,
        };
        let passes = |out: &ToolOutput| matches!(judged(out).0, Ran::Passed);
        match chance::second_run(ctx, exec, &req, &[task.id.as_str()], step.is_done_test, &out, passes).await {
            Ok(Second::Passed { out: second, note: why }) => {
                (ran, found) = judged(&second);
                (out, note) = (second, why);
            }
            Ok(Second::LetThrough(why)) => {
                timings.checks_ms = timings.checks_ms.saturating_add(ms_since(started));
                return let_through(ctx, metrics, attempt, task, worker, step, checks, why, ms_since(started)).await;
            }
            Ok(Second::Blame { why, each: names }) => (note, each) = (why, names),
            Ok(Second::Everybodys { why, each: names }) => {
                each = names;
                let waited = match ctx.store.gate_attempts(entry.id).await {
                    Ok(all) => all.iter().filter(|a| a.cause == chance::EVERYBODYS).count(),
                    Err(e) => return Some(AttemptOutcome::Infra(e.into())),
                };
                if waited < chance::WAITS {
                    nobodys = Some(why);
                } else {
                    note = format!(
                        "\n\nThese tests fail with others' work too, or did not fail each time. But with yours the \
                         check failed {} times in a row, so see whether it plays a part.",
                        2 * waited + 2
                    );
                }
            }
            Err(outcome) => return Some(outcome),
        }
    }
    let elapsed_ms = ms_since(started);
    timings.checks_ms = timings.checks_ms.saturating_add(elapsed_ms);
    if step.is_done_test {
        *tests = found;
    }
    match ran {
        Ran::Passed => {
            if step.is_project_test {
                *main_test = verdict(commit, verdict_env, &out, found);
            }
            if step.is_check && step.sieve.is_none() && note.is_empty() {
                pace::note(ctx, &step.name, elapsed_ms, &out).await;
                chance::passed(ctx, &step.name).await;
                baseline::note_pass(checks, step.check_index, &step.command, env, info);
            }
            let counted = found.map(describe).unwrap_or_default();
            let detail = [counted, note].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ");
            set_step_check(checks, step, "pass", detail.clone(), false, Some(elapsed_ms));
            tracing::info!(
                task = %task.id, entry = attempt.id, check = %step.name, cached = false,
                duration_ms = elapsed_ms, worker = %worker, env = %env_tag, "gate check"
            );
            metrics.record_check(false);
            if step.cacheable {
                let key = env::check_key(
                    ctx.run_id,
                    project,
                    step.slot.clone(),
                    tree,
                    base,
                    &step.command,
                    step.timeout_secs,
                    env,
                );
                let entry = env::cache_entry(&key, found, detail, now_ms());
                if let Err(e) = ctx.store.gate_cache_put(&entry).await {
                    tracing::warn!(
                        task = %task.id, slot = %step.slot, error = %e, "could not store a gate cache entry"
                    );
                } else {
                    tracing::debug!(task = %task.id, slot = %step.slot, "gate cache put");
                }
            }
            if let Err(outcome) = persist_checks(ctx, attempt.id, checks).await {
                return Some(outcome);
            }
            None
        }
        Ran::Failed(log) => {
            set_step_check(checks, step, "fail", log.clone(), false, Some(elapsed_ms));
            tracing::info!(
                task = %task.id, entry = attempt.id, check = %step.name, cached = false,
                duration_ms = elapsed_ms, worker = %worker, env = %env_tag, "gate check"
            );
            if let Err(outcome) = persist_checks(ctx, attempt.id, checks).await {
                return Some(outcome);
            }
            // Otherwise the statistics would have no time for what fails. Best effort.
            let _ = ctx.store.attempt_timings(attempt.id, timings).await;
            let env_fault: Option<EnvFault> = failure::classify_env_failure(&step.command, &out);
            let task_cause = if step.is_check { "check" } else { "done_test" };
            let baseline_eligible = step.is_check || step.is_project_test;
            let blamed = format!(
                "The check `{}` failed on main merged with your branch ({}):\n{log}{note}",
                step.name,
                failure::how_it_ended(&out)
            );
            if baseline_eligible {
                let send_back = |reason: String, cause: &'static str| match &nobodys {
                    Some(why) => AttemptOutcome::Superseded { cause: chance::EVERYBODYS, reason: why.clone() },
                    None => AttemptOutcome::SentBack { checks: checks.to_vec(), reason, cause },
                };
                if let Some(w) = info.filter(|w| w.checkout_commit && w.verify_checkout) {
                    let base_tree = match ctx.repos.tree(project, base).await {
                        Ok(tree) => tree,
                        Err(e) => return Some(AttemptOutcome::Infra(e.into())),
                    };
                    let bdir = baseline::baseline_dir(
                        project,
                        entry.id,
                        attempt.attempt_no,
                        step.step_index,
                        &attempt.checkout_dir,
                    );
                    let prefix = format!(
                        "{}.base{}",
                        repo::gate_exec_prefix(&task.id, entry.id, attempt.attempt_no),
                        step.step_index
                    );
                    let req = BaselineCheck {
                        worker,
                        info: w,
                        base_commit: base,
                        base_tree: &base_tree,
                        env,
                        env_tag,
                        cache_on,
                        doubt: Doubt::about(whole, &out, step.timeout_secs),
                        is_main: task.data.builds_on.is_none(),
                        name: &step.name,
                        slot: &step.slot,
                        command: whole,
                        timeout_secs: step.timeout_secs,
                        exec_prefix: &prefix,
                        dir: &bdir,
                    };
                    match baseline::check_on_base(ctx, exec, &req, Some((&out, commit))).await {
                        Ok((BaselineVerdict::Failed(detail), cached)) => {
                            metrics.record_baseline(cached, true);
                            match below::ground(ctx, task, base).await {
                                Ok(Ground::Lower(lower)) => {
                                    let reason = below::fails(&step.name, &lower, &detail);
                                    return Some(AttemptOutcome::Superseded { cause: below::FAILS, reason });
                                }
                                Ok(_) => {}
                                Err(e) => return Some(AttemptOutcome::Infra(e)),
                            }
                            // What proves the task done has to pass, whatever main does.
                            let on_main = if step.is_done_test {
                                OnMain::Waits
                            } else {
                                chance::main_fails_too(ctx, &step.name, &[task.id.as_str()], &out, &each).await
                            };
                            match on_main {
                                OnMain::LetThrough(why) => {
                                    let ms = ms_since(started);
                                    return let_through(ctx, metrics, attempt, task, worker, step, checks, why, ms)
                                        .await;
                                }
                                OnMain::ToRepair(why) | OnMain::Own(why) => {
                                    let (checks, reason) = (checks.to_vec(), blamed + &why);
                                    return Some(AttemptOutcome::SentBack { checks, reason, cause: task_cause });
                                }
                                OnMain::Waits => {}
                            }
                            let reason = baseline::red_main_reason(&step.name, base, &detail);
                            return Some(AttemptOutcome::Superseded { cause: "baseline_red_main", reason });
                        }
                        Ok((BaselineVerdict::FailedHere(detail), cached)) => {
                            metrics.record_baseline(cached, false);
                            let reason = baseline::failed_here_reason(&step.name, base, worker, &detail);
                            return Some(AttemptOutcome::Superseded { cause: "worker_fault", reason });
                        }
                        Ok((BaselineVerdict::Passed, cached)) => {
                            metrics.record_baseline(cached, false);
                            chance::main_passed(ctx, &each).await;
                            lately::caught(ctx, (&step.name, whole), &out, commit, None).await;
                            return Some(send_back(blamed, task_cause));
                        }
                        Ok((BaselineVerdict::Unavailable(why), cached)) => {
                            metrics.record_baseline(cached, false);
                            if let Some(f) = &env_fault {
                                let reason = format!(
                                    "The configured check `{}` could not run in the gate environment ({}) and the \
                                     baseline could not be established: {why}",
                                    step.name, f.detail
                                );
                                return Some(AttemptOutcome::Superseded { cause: f.cause, reason });
                            }
                            return Some(send_back(blamed, task_cause));
                        }
                        Err(outcome) => return Some(outcome),
                    }
                }
                if let Some(f) = &env_fault {
                    let reason = format!(
                        "The configured check `{}` could not run in the gate environment ({}); the worker cannot run \
                         a separate baseline checkout",
                        step.name, f.detail
                    );
                    return Some(AttemptOutcome::Superseded { cause: f.cause, reason });
                }
                Some(send_back(blamed, task_cause))
            } else {
                // The shell, or Python, could not even parse the done-test: no change to the code
                // can make it pass, so the packet is at fault and not the task's work.
                if let Some(line) =
                    failure::shell_syntax_fault(&out).or_else(|| failure::python_syntax_fault(&step.command, &out))
                {
                    let reason = unreadable_reason(&step.command, &line);
                    return Some(AttemptOutcome::SentBack {
                        checks: checks.to_vec(),
                        reason,
                        cause: "packet_done_test_syntax",
                    });
                }
                if let Some(f) = &env_fault {
                    let reason = format!(
                        "The task's done-test could not run in the gate environment ({}): {}\nCommand: `{}`\n{log}",
                        f.cause, f.detail, step.command
                    );
                    return Some(AttemptOutcome::SentBack { checks: checks.to_vec(), reason, cause: f.cause });
                }
                Some(AttemptOutcome::SentBack { checks: checks.to_vec(), reason: blamed, cause: task_cause })
            }
        }
        Ran::Broken(why) => {
            let reason = format!("the check `{}` could not run: {why}", step.name);
            Some(if broken_check_is_lost_checkout(&why) {
                AttemptOutcome::Superseded { cause: "worker_lost_checkout", reason }
            } else {
                AttemptOutcome::Infra(GateError::Worker(reason))
            })
        }
    }
}

/// The step failed, and that holds nobody up: `why`. Nothing remembers it as a pass, for the next one may
/// be worse than main.
async fn let_through(
    ctx: &crate::run::RunCtx,
    metrics: &Arc<GateMetrics>,
    attempt: &GateAttemptRow,
    task: &TaskRow,
    worker: &str,
    step: &GateStep,
    checks: &mut [GateCheck],
    why: String,
    ms: u64,
) -> Option<AttemptOutcome> {
    set_step_check(checks, step, "pass", why, false, Some(ms));
    tracing::info!(
        task = %task.id, entry = attempt.id, check = %step.name, cached = false, duration_ms = ms, worker = %worker,
        "gate check let through"
    );
    metrics.record_check(false);
    persist_checks(ctx, attempt.id, checks).await.err()
}

fn ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Runs the audit lens until it gives its verdict, doing an audit again when one ends without a
/// verdict. Each audit's number is persisted before it starts (and is unique across attempts).
/// The audit runs concurrently with the remaining configured checks and the project done-test;
/// `cancel` stops it promptly when a check fails, and the audit itself bounds its wall time.
/// An approval of the entry's earlier attempt stands while the change is the same.
#[allow(clippy::too_many_arguments)]
async fn audit_loop(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    attempt: &GateAttemptRow,
    entry: &GateRow,
    task: &TaskRow,
    head: &str,
    between: (&str, &str),
    diff: &Value,
    worker: &str,
    dir: &str,
    checkout: Option<(&str, &str)>,
    mut audits: u32,
    mut no_verdicts: u32,
    mut audit_ms: u64,
    env_tag: &str,
    names: Vec<String>,
    cancel: &CancellationToken,
) -> AuditRun {
    let digest = audit::digest(head, task, diff, &names);
    if let Some(check) = approved_before(ctx, attempt, &digest).await {
        tracing::info!(task = %task.id, entry = attempt.id, "the audit already approved this change");
        return AuditRun {
            result: Ok(AuditEnd::Approved),
            audits,
            no_verdicts,
            audit_ms,
            check: Some(GateCheck { cached: true, ..check }),
        };
    }
    loop {
        if cancel.is_cancelled() {
            return AuditRun { result: Err(AttemptOutcome::Stopped), audits, no_verdicts, audit_ms, check: None };
        }
        if crate::run::run_paused(ctx).await {
            return AuditRun { result: Err(AttemptOutcome::Paused), audits, no_verdicts, audit_ms, check: None };
        }
        if let Err(outcome) = still_worker(ctx, exec, worker).await {
            return AuditRun { result: Err(outcome), audits, no_verdicts, audit_ms, check: None };
        }
        audits = audits.saturating_add(1);
        match ctx.store.attempt_audit_counters(attempt.id, audits, no_verdicts).await {
            Ok(true) => {}
            Ok(false) => {
                return AuditRun { result: Err(superseded_not_running()), audits, no_verdicts, audit_ms, check: None };
            }
            Err(e) => {
                return AuditRun {
                    result: Err(AttemptOutcome::Infra(e.into())),
                    audits,
                    no_verdicts,
                    audit_ms,
                    check: None,
                };
            }
        }
        metrics.record_audit_started();
        let prefix = repo::gate_audit_prefix(&task.id, entry.id, attempt.attempt_no, audits);
        if let Some((commit, tree)) = checkout
            && let Err(outcome) = ensure_checkout(ctx, exec, worker, dir, commit, tree, &prefix, env_tag).await
        {
            return AuditRun { result: Err(outcome), audits, no_verdicts, audit_ms, check: None };
        }
        let review = Review {
            task,
            diff,
            between,
            checks: names.clone(),
            entry: entry.id,
            worker,
            cwd: dir,
            exec_prefix: prefix,
            session: u32::try_from(entry.id).unwrap_or(0),
        };
        let started = Instant::now();
        let (result, remarks) = audit::audit(ctx, exec, review, cancel).await;
        audit_ms = audit_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        match result {
            Audit::Approve => {
                let remarks = rounds::listed(&[], &remarks);
                return AuditRun {
                    result: Ok(AuditEnd::Approved),
                    audits,
                    no_verdicts,
                    audit_ms,
                    check: Some(GateCheck {
                        name: rounds::CHECK.into(),
                        state: "pass".into(),
                        detail: format!("{}\n{remarks}", approval(&digest)).trim_end().to_owned(),
                        ..GateCheck::default()
                    }),
                };
            }
            Audit::SendBack(reasons) => {
                let detail = rounds::listed(&reasons, &remarks);
                return AuditRun {
                    result: Ok(AuditEnd::SendBack(rounds::reason(&detail))),
                    audits,
                    no_verdicts,
                    audit_ms,
                    check: Some(GateCheck {
                        name: rounds::CHECK.into(),
                        state: "fail".into(),
                        detail,
                        ..GateCheck::default()
                    }),
                };
            }
            Audit::Skipped(why) => {
                let title = format!("{} merges on its checks alone", task.id);
                record_gate_event(ctx, Level::Note, &task.id, title, why.clone()).await;
                return AuditRun {
                    result: Ok(AuditEnd::Approved),
                    audits,
                    no_verdicts,
                    audit_ms,
                    check: Some(GateCheck {
                        name: rounds::CHECK.into(),
                        state: "skipped".into(),
                        detail: why,
                        ..GateCheck::default()
                    }),
                };
            }
            Audit::WorkerGone(why) => {
                return AuditRun {
                    result: Err(AttemptOutcome::WorkerGone(why)),
                    audits,
                    no_verdicts,
                    audit_ms,
                    check: None,
                };
            }
            Audit::NoVerdict(why) => {
                if cancel.is_cancelled() {
                    return AuditRun {
                        result: Err(AttemptOutcome::Stopped),
                        audits,
                        no_verdicts,
                        audit_ms,
                        check: None,
                    };
                }
                if let Err(outcome) = still_worker(ctx, exec, worker).await {
                    return AuditRun { result: Err(outcome), audits, no_verdicts, audit_ms, check: None };
                }
                no_verdicts = no_verdicts.saturating_add(1);
                metrics.record_audit_no_verdict();
                match ctx.store.attempt_audit_counters(attempt.id, audits, no_verdicts).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return AuditRun {
                            result: Err(superseded_not_running()),
                            audits,
                            no_verdicts,
                            audit_ms,
                            check: None,
                        };
                    }
                    Err(e) => {
                        return AuditRun {
                            result: Err(AttemptOutcome::Infra(e.into())),
                            audits,
                            no_verdicts,
                            audit_ms,
                            check: None,
                        };
                    }
                }
                if no_verdicts >= AUDIT_TRIES {
                    let reason = format!("The audit ended without a verdict {AUDIT_TRIES} times; the last time: {why}");
                    return AuditRun {
                        result: Ok(AuditEnd::Held(reason)),
                        audits,
                        no_verdicts,
                        audit_ms,
                        check: Some(GateCheck {
                            name: rounds::CHECK.into(),
                            state: "fail".into(),
                            detail: why,
                            ..GateCheck::default()
                        }),
                    };
                }
                tracing::info!(task = %task.id, %why, "the audit ended without a verdict; auditing again");
            }
            // Waiting here would keep the worker and the slot for as long as the model is away
            // (a spent budget: until the next day). No attempt is claimed meanwhile.
            Audit::Unavailable(why) => {
                return AuditRun {
                    result: Err(AttemptOutcome::Superseded {
                        cause: "audit_unavailable",
                        reason: GateError::NoAudit(why).to_string(),
                    }),
                    audits,
                    no_verdicts,
                    audit_ms,
                    check: None,
                };
            }
            Audit::Stopped => {
                return AuditRun { result: Err(AttemptOutcome::Stopped), audits, no_verdicts, audit_ms, check: None };
            }
        }
    }
}

/// Materializes the audit's own checkout at `commit` and proves it is that commit's tree and
/// clean. Its exec ids are the audit's own, so each audit attempt re-materializes instead of
/// trusting an old directory.
async fn ensure_checkout(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    worker: &str,
    dir: &str,
    commit: &str,
    tree: &str,
    prefix: &str,
    env_tag: &str,
) -> Result<(), AttemptOutcome> {
    let call = |step: &str, input: Value| ExecCall {
        worker: worker.to_owned(),
        id: format!("{prefix}.{step}"),
        tool: "repo".into(),
        input,
        cwd: None,
        timeout: REPO_TIMEOUT,
    };
    let project = &ctx.settings.project;
    let out = exec
        .exec(call("checkout", repo::checkout_commit_input(project, dir, commit)), &ctx.shutdown)
        .await
        .map_err(map_call_error)?;
    let answer = repo::repo_answer("checkout_commit", &out)
        .map_err(|why| AttemptOutcome::Infra(GateError::Worker(format!("repo checkout_commit: {why}"))))?;
    if !checkout_matches(&answer, commit, tree) {
        return Err(AttemptOutcome::Infra(GateError::Worker(format!(
            "the audit checkout is not the verified merge tree: {answer}"
        ))));
    }
    let verify_step = format!("verify{}", repo::env_suffix(env_tag));
    let out = exec
        .exec(call(&verify_step, repo::verify_checkout_input(dir, commit, tree)), &ctx.shutdown)
        .await
        .map_err(map_call_error)?;
    let answer = repo::repo_answer("verify_checkout", &out)
        .map_err(|why| AttemptOutcome::Infra(GateError::Worker(format!("repo verify_checkout: {why}"))))?;
    if !checkout_matches(&answer, commit, tree) {
        return Err(AttemptOutcome::Infra(GateError::Worker(format!(
            "the audit checkout is not the verified merge tree: {answer}"
        ))));
    }
    Ok(())
}

/// Whether a repo checkout answer proves the checkout is at `commit`'s `tree` and clean.
pub(super) fn checkout_matches(answer: &Value, commit: &str, tree: &str) -> bool {
    text(answer, "head").as_deref() == Some(commit)
        && text(answer, "tree").as_deref() == Some(tree)
        && answer.get("clean").and_then(Value::as_bool) == Some(true)
}

/// The shell input for a command, and the exec's timeout.
pub(super) fn shell(command: &str, secs: u32) -> (Value, Duration) {
    repo::shell_input(command, secs)
}

/// What a check says that never started because of its repository's own tool declarations.
pub(super) const NO_SUCH_TOOLS: &str = "It did not start: the tools this repository declares (mise.toml, .tool-versions, Aptfile and the like) cannot be \
     installed. Correct the declaration.";

/// How the worker begins the line that says its memory ran out, not the sandbox's own.
const NO_MEMORY: &str = "[the worker's memory ran out";
const NO_MEMORY_LEFT: &str = "the worker's memory ran out while it ran";

/// Whether a command that did not pass paid for its neighbours: how it ended says nothing about it.
pub(in crate::run) fn no_memory(out: &ToolOutput) -> Option<&'static str> {
    let passed = !out.is_error && out.metadata.get("exit_code").and_then(Value::as_i64) == Some(0);
    (!passed && out.content.lines().any(|l| l.starts_with(NO_MEMORY))).then_some(NO_MEMORY_LEFT)
}

/// Whether a check passed, from the shell's output.
pub(super) fn judge(out: &ToolOutput) -> Ran {
    let meta = &out.metadata;
    match env::no_tools(out) {
        Some(env::NoTools::Invalid(why)) => {
            return Ran::Failed(format!("{NO_SUCH_TOOLS}\n{}", failure::failure_report(&why)));
        }
        Some(env::NoTools::Unavailable(why)) => {
            return Ran::Broken(format!("the declared tools are not there: {}", first_line(&why)));
        }
        None => {}
    }
    if let Some(why) = no_memory(out) {
        return Ran::Broken(why.to_owned());
    }
    if failure::ran_out_of_time(out) {
        return Ran::Failed(failure::failure_report(&out.content));
    }
    match meta.get("exit_code").and_then(Value::as_i64) {
        Some(0) if !out.is_error => Ran::Passed,
        Some(_) => Ran::Failed(failure::failure_report(&out.content)),
        None if meta.get("signal").is_some_and(|s| !s.is_null()) => Ran::Failed(failure::failure_report(&out.content)),
        None => Ran::Broken(first_line(&out.content)),
    }
}

/// Whether the task's done-test passed: by its exit code, and when its output has test counts,
/// it ran at least one test and none failed.
pub(super) fn judge_done_test(out: &ToolOutput, found: Option<TestCounts>) -> Ran {
    match (judge(out), found) {
        (Ran::Passed, Some(c)) if c.failed > 0 => Ran::Failed(format!(
            "{}\n\nIt exited 0, but {} test(s) failed.",
            failure::failure_report(&out.content),
            c.failed
        )),
        (Ran::Passed, Some(c)) if c.passed == 0 => Ran::Failed(format!(
            "{}\n\nIt ran no test: a done-test passes only when it runs at least one.",
            failure::failure_report(&out.content)
        )),
        (ran, _) => ran,
    }
}

/// The project done-test's verdict on `commit` from its output: `None` when it could not run.
/// `env` is the environment digest the verdict ran under (empty when the cache was off or the
/// environment incomplete).
pub(super) fn verdict(commit: &str, env: &str, out: &ToolOutput, found: Option<TestCounts>) -> Option<MainTest> {
    let (passed, detail) = match judge_done_test(out, found) {
        Ran::Passed => (true, String::new()),
        Ran::Failed(_) => (false, failing_line(found, &out.content)),
        Ran::Broken(_) => return None,
    };
    Some(MainTest { commit: commit.to_owned(), passed, tests: found, detail, at: now_ms(), env: env.to_owned() })
}

/// [`verdict`] from a remembered pass of the same command on the same tree and environment: its
/// test counts judge it, as its output would.
pub(super) fn remembered_verdict(commit: &str, env: &str, tests: Option<TestCounts>) -> Option<MainTest> {
    let passed = ToolOutput::ok(String::new()).with_metadata(serde_json::json!({"exit_code": 0}));
    verdict(commit, env, &passed, tests)
}

/// Why a task goes back whose done-test the shell cannot parse.
pub(super) fn unreadable_reason(command: &str, why: &str) -> String {
    format!(
        "The task's done-test is not a valid command, so it can never pass: {why}. The task's work is not at fault, and \
         no change to it helps: the done-test has to be corrected. Call `finish` with the outcome `blocked`, and give \
         as the reason a done-test that proves the same and that you ran, best a test file your work adds and the \
         command that runs it. Your work is kept. Command: `{command}`"
    )
}

/// What a failed done-test's output says in one line: its counts when it has them, else its first
/// line that names a failure, else its last line.
fn failing_line(found: Option<TestCounts>, log: &str) -> String {
    match found {
        Some(c) if c.failed > 0 => return describe(c),
        Some(c) if c.passed == 0 => return "it ran no test".into(),
        _ => {}
    }
    let lines = || log.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("[exit code"));
    let failing = failure::first_failing_line(log).or_else(|| {
        lines().find(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("fail") || l.contains("error") || l.contains("panicked")
        })
    });
    let line = failing.or_else(|| lines().next_back()).unwrap_or("it failed without output");
    line.chars().take(300).collect()
}

/// The end of `text`, at most `max` bytes, on a character boundary.
pub(super) fn tail(text: &str, max: usize) -> String {
    let text = text.trim_end();
    if text.len() <= max {
        return text.to_owned();
    }
    let mut at = text.len() - max;
    while !text.is_char_boundary(at) {
        at += 1;
    }
    format!("[…]\n{}", text.get(at..).unwrap_or_default())
}

pub(super) fn describe(c: TestCounts) -> String {
    format!("{} passed, {} failed", c.passed, c.failed)
}

fn set(checks: &mut [GateCheck], i: usize, state: &str, detail: String, cached: bool, duration_ms: Option<u64>) {
    if let Some(c) = checks.get_mut(i) {
        c.state = state.into();
        c.detail = detail;
        c.cached = cached;
        c.duration_ms = duration_ms;
    }
}

pub(super) fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}
