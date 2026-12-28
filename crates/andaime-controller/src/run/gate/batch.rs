//! One gate batch's runner: chains the independently checked member attempts into the combined
//! merge tree, runs the project's checks and done-test once on that tree, and marks the batch
//! `ready`. Never moves main or writes terminal gate/task books: the committer does.
//!
//! A batch is how what passed on an older main lands (see [`super::scheduler`]): it is built on
//! main as it is now, whatever main its members were checked on, and has one member or more.
//!
//! Tree binding (audit P0-08): member checks, task done-tests and audits are not rerun here; they
//! stay bound to each attempt's own merge commit/tree (`gate_batch_entry.attempt_merged_sha` /
//! `attempt_tree_sha`). The batch's configured checks and the project's done-test run on the
//! combined tree (`head_sha`/`tree_sha`, recorded in `gate_batch.checks`, `sample`, `main_test`
//! and `binding`). When one fails, main alone is checked first: a red main is nobody's fault here,
//! and neither is a test that fails with everybody's work (see [`super::chance`]): the batch ends,
//! its members stay ready, and the next one is checked in a moment.
//! Otherwise the batch fails, and the scheduler finds the member at fault with smaller batches.
//!
//! Beside the checks, what already works on main for a customer is tried on the combined tree
//! ([`crate::run::prove::kept`]). A batch that breaks it fails as with a check.
//!
//! Main may move on while a batch is checked, for others are checked beside it. Its checks go on: the
//! committer sees that it cannot land as it is, and the scheduler carries it over to the new main,
//! where only the short checks run.
//!
//! A member that git cannot merge leaves the batch, another one may take its place, and the rest go on
//! (see [`super::left_out`]).
//!
//! Durable step branch (audit P0-09): before every `repo merge` call the step branch is stored
//! with `gate_batch_begin_step`; recovery reuses the stored branch and exec ids, adopts a branch
//! the worker already pushed when it verifies against the expected parents, and advances only
//! through the guarded `gate_batch_record_step`.

#![allow(clippy::result_large_err, clippy::too_many_arguments)]

use super::attempt::{self, AttemptOutcome, Ran};
use super::baseline::{self, BaselineCheck, BaselineVerdict, Doubt};
use super::chance::{self, OnMain, Second};
use super::env::{self, env_from_worker};
use super::metrics::GateMetrics;
use super::parts::{self, Before, Rest, Runs};
use super::{ExecCall, GateError, GateExec, GateWorker, again, counts, failure, groups, lately, left_out};
use crate::git::{MAIN, full_sha};
use crate::run::prove::kept::{self, Trial};
use crate::run::repo::{self, DONE_TEST_TIMEOUT_SECS, REPO_TIMEOUT, first_line, task_branch};
use crate::run::{CacheMode, RunEvent, pace};
use andaime_core::ToolOutput;
use andaime_store::{
    AttemptState, BatchLeftOut, BatchTimings, EnvIdentity, GateBatchEntryRow, GateBatchRow, GateCheck, MainTest,
    TaskState, TestCounts,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

/// How one batch ended before the committer's decision.
pub enum BatchOutcome {
    Ready {
        checks: Vec<GateCheck>,
        sample: Option<TestCounts>,
        main_test: Option<MainTest>,
        tree_sha: String,
        timings: BatchTimings,
    },
    /// The only member there was, or was left, does not merge with main.
    Conflict {
        files: Vec<String>,
    },
    /// Integration failure (combined check or project done-test, `red_main` when main fails it by
    /// itself) or an invalidated batch.
    Failed {
        step: Option<usize>,
        reason: String,
        cause: &'static str,
    },
    /// A check failed because of its members, and `rest` is what each part of them has to run of it.
    Parted {
        reason: String,
        rest: Rest,
    },
    /// Main is no longer at the batch base at a checkpoint.
    Stale {
        new_main: String,
    },
    WorkerGone(String),
    Infra(GateError),
    Paused,
    Stopped,
}

fn map_call_error(e: GateError) -> BatchOutcome {
    match e {
        GateError::Stopped => BatchOutcome::Stopped,
        GateError::Paused => BatchOutcome::Paused,
        GateError::WorkerGone(why) => BatchOutcome::WorkerGone(why),
        GateError::NoAnswer(secs) => {
            BatchOutcome::WorkerGone(format!("the gate worker did not answer within {secs} s"))
        }
        GateError::Hub(
            crate::hub::HubError::NoSuchWorker(worker)
            | crate::hub::HubError::Revoked(worker)
            | crate::hub::HubError::NotConnected(worker),
        ) => BatchOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")),
        GateError::NoWorker => BatchOutcome::Infra(e),
        other => BatchOutcome::Infra(other),
    }
}

/// Whether `worker` can go on with this batch, as for an attempt.
async fn still_worker(ctx: &crate::run::RunCtx, exec: &Arc<dyn GateExec>, worker: &str) -> Result<(), BatchOutcome> {
    if super::exec::goes_on(ctx, exec, worker).await.map_err(map_call_error)? {
        Ok(())
    } else {
        Err(BatchOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")))
    }
}

/// Whether main is still where `batch` starts from.
async fn on_main(ctx: &crate::run::RunCtx, batch: &GateBatchRow) -> bool {
    current_main(ctx).await == batch.base_sha
}

/// Whether main is what `batch` was built on, or went on from there. Its checks go on then: what
/// becomes of a batch that passed and lost main is for the landing to say.
async fn stands(ctx: &crate::run::RunCtx, batch: &GateBatchRow) -> bool {
    let main = current_main(ctx).await;
    main == batch.base_sha
        || (full_sha(&main)
            && ctx.repos.is_ancestor(&ctx.settings.project, &batch.base_sha, &main).await.unwrap_or(false))
}

async fn current_main(ctx: &crate::run::RunCtx) -> String {
    ctx.repos.rev(&ctx.settings.project, MAIN).await.ok().flatten().unwrap_or_default()
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn set(checks: &mut [GateCheck], i: usize, state: &str, detail: String, cached: bool, duration_ms: Option<u64>) {
    if let Some(c) = checks.get_mut(i) {
        c.state = state.into();
        c.detail = detail;
        c.cached = cached;
        c.duration_ms = duration_ms;
    }
}

/// Whose work is in the combined tree, for a reason its agent reads when there is only one.
fn whose(entries: &[GateBatchEntryRow]) -> String {
    match entries {
        [_] => "your branch".to_owned(),
        _ => entries.iter().map(|e| e.task_id.as_str()).collect::<Vec<_>>().join(", "),
    }
}

/// A command that failed on a batch's combined tree.
struct Failed<'a> {
    index: usize,
    name: &'a str,
    slot: &'a str,
    command: &'a str,
    timeout_secs: u32,
    out: &'a ToolOutput,
    /// Main with every member's work, on which it failed.
    commit: &'a str,
    cause: &'static str,
    /// Whether only what failed lately ran of it. Then the rest still has to run, unless the batch is at fault.
    part: bool,
}

/// Stores what the checks of a batch came to so far, unless it is no longer the gate's to change.
async fn keep_checks(ctx: &crate::run::RunCtx, batch: i64, checks: &[GateCheck]) -> Result<(), BatchOutcome> {
    match ctx.store.gate_batch_checks(batch, checks).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(BatchOutcome::Failed {
            step: None,
            reason: "the batch changed during its checks".into(),
            cause: "invalid_state",
        }),
        Err(e) => Err(BatchOutcome::Infra(e.into())),
    }
}

/// What a batch's checks run on: main with every member's work.
struct Combined<'a> {
    commit: &'a str,
    tree: &'a str,
    entries: &'a [GateBatchEntryRow],
}

/// Runs a check that failed on the combined tree once more, if it looks like chance (see
/// [`chance`]).
async fn second_run(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    batch: &GateBatchRow,
    info: Option<&GateWorker>,
    (env, env_tag): (&EnvIdentity, &str),
    failed: &Failed<'_>,
    on: &Combined<'_>,
    passes: impl Fn(&ToolOutput) -> bool,
) -> Result<Second, AttemptOutcome> {
    let Some(info) = info.filter(|_| !failure::could_not_run(failed.command, failed.out)) else {
        return Ok(Second::Blame { why: String::new(), each: BTreeSet::new() });
    };
    let project = &ctx.settings.project;
    let dir = format!("{}.again", baseline::baseline_dir(project, batch.id, 0, failed.index, &batch.checkout_dir));
    let ask = BaselineCheck {
        worker: batch.worker_id.as_deref().unwrap_or_default(),
        info,
        base_commit: on.commit,
        base_tree: on.tree,
        env,
        env_tag,
        cache_on: false,
        doubt: Doubt::Nothing,
        is_main: false,
        name: failed.name,
        slot: failed.slot,
        command: failed.command,
        timeout_secs: failed.timeout_secs,
        exec_prefix: &format!("{}.again{}", repo::batch_exec_prefix(batch.id), failed.index),
        dir: &dir,
    };
    let tasks: Vec<&str> = on.entries.iter().map(|e| e.task_id.as_str()).collect();
    chance::second_run(ctx, exec, &ask, &tasks, false, failed.out, passes).await
}

/// One check of a batch, as it runs.
struct CheckRun<'a> {
    check: &'a crate::run::Check,
    timeout_secs: u32,
    worker: &'a str,
    batch: &'a GateBatchRow,
    info: Option<&'a GateWorker>,
    env: (&'a EnvIdentity, &'a str),
    on: Combined<'a>,
}

/// What a check came to, after a second look where it failed.
struct Checked {
    out: ToolOutput,
    /// What to say beside it.
    note: String,
    /// Why the batch fails, if it does.
    cause: &'static str,
    /// What failed each time it ran.
    each: BTreeSet<String>,
    /// Why it holds nobody up, though it failed.
    through: Option<String>,
}

impl Checked {
    /// Whether it failed, and not by chance or with everybody's work.
    fn at_fault(&self) -> bool {
        self.through.is_none() && self.cause == "check" && matches!(attempt::judge(&self.out), Ran::Failed(_))
    }
}

impl CheckRun<'_> {
    /// Runs `command`, which is the check or a part of it, as step `index` of the batch.
    async fn once(
        &self,
        ctx: &crate::run::RunCtx,
        exec: &Arc<dyn GateExec>,
        index: usize,
        command: &str,
    ) -> Result<Checked, BatchOutcome> {
        let (ask, timeout) = attempt::shell(command, self.timeout_secs);
        let call = ExecCall {
            worker: self.worker.to_owned(),
            id: repo::batch_exec_id(self.batch.id, &repo::check_step(index, command, self.env.1)),
            tool: "shell".into(),
            input: ask,
            cwd: Some(self.batch.checkout_dir.clone()),
            timeout,
        };
        let out = exec.exec(call, &ctx.shutdown).await.map_err(map_call_error)?;
        let mut ran = Checked { out, note: String::new(), cause: "check", each: BTreeSet::new(), through: None };
        if !matches!(attempt::judge(&ran.out), Ran::Failed(_)) {
            return Ok(ran);
        }
        let failed = Failed {
            index,
            name: &self.check.name,
            slot: &format!("check:{}", self.check.name),
            command: &self.check.command,
            timeout_secs: self.timeout_secs,
            out: &ran.out,
            commit: self.on.commit,
            cause: ran.cause,
            part: false,
        };
        let passes = |out: &ToolOutput| matches!(attempt::judge(out), Ran::Passed);
        let second = second_run(ctx, exec, self.batch, self.info, self.env, &failed, &self.on, passes).await;
        match second.map_err(ended)? {
            Second::Passed { out, note } => (ran.out, ran.note) = (out, note),
            Second::LetThrough(why) => ran.through = Some(why),
            Second::Blame { why, each } => (ran.note, ran.each) = (why, each),
            Second::Everybodys { why, each } => {
                (ran.note, ran.cause, ran.each) = (format!("\n\n{why}"), chance::EVERYBODYS, each);
            }
        }
        Ok(ran)
    }

    /// Who is to be blamed for it, the check at `index`, after it `ran` and failed with `log` ([`blame`]).
    async fn blamed(
        &self,
        ctx: &crate::run::RunCtx,
        exec: &Arc<dyn GateExec>,
        metrics: &Arc<GateMetrics>,
        (index, cache_on, part): (usize, bool, bool),
        (ran, log): (&Checked, &str),
    ) -> Result<String, BatchOutcome> {
        let failed = Failed {
            index,
            name: &self.check.name,
            slot: &format!("check:{}", self.check.name),
            command: &self.check.command,
            timeout_secs: self.timeout_secs,
            out: &ran.out,
            commit: self.on.commit,
            cause: ran.cause,
            part,
        };
        let reason = format!(
            "The check `{}` failed on main merged with {} ({}):\n{log}{}",
            self.check.name,
            whose(self.on.entries),
            failure::how_it_ended(&ran.out),
            ran.note
        );
        let env = (self.env.0, self.env.1, cache_on);
        blame(ctx, exec, metrics, self.batch, self.info, env, &failed, (self.on.entries, &ran.each), reason).await
    }
}

/// What to tell of a failure that main has only where the files that failed run by themselves.
const PASSES_WHOLE: &str = "\n\nBy themselves these files fail on main too, in another way. But main passes the whole \
                            check, so what fails here comes with this work.";

/// Who a failure on the combined tree is to be blamed on: main, if it fails the same command by
/// itself, or else the batch, with `reason`. When main fails the same tests as the batch did `each`
/// time, nothing holds the batch up; then it says what to note beside the check. Main runs only the files that
/// failed. Where it fails them in another way than the batch did, it runs all of the check, once.
async fn blame(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    batch: &GateBatchRow,
    info: Option<&GateWorker>,
    (env, env_tag, cache_on): (&EnvIdentity, &str, bool),
    failed: &Failed<'_>,
    (entries, each): (&[GateBatchEntryRow], &BTreeSet<String>),
    reason: String,
) -> Result<String, BatchOutcome> {
    let env_fault = failure::classify_env_failure(failed.command, failed.out);
    let base = batch.base_sha.as_str();
    let mut unavailable = "the worker cannot check main in a checkout of its own".to_owned();
    if let Some(info) = info.filter(|w| w.checkout_commit && w.verify_checkout) {
        let base_tree = match ctx.repos.tree(&ctx.settings.project, base).await {
            Ok(tree) => tree,
            Err(e) => return Err(BatchOutcome::Infra(e.into())),
        };
        let dir = baseline::baseline_dir(&ctx.settings.project, batch.id, 0, failed.index, &batch.checkout_dir);
        let ask = BaselineCheck {
            worker: batch.worker_id.as_deref().unwrap_or_default(),
            info,
            base_commit: base,
            base_tree: &base_tree,
            env,
            env_tag,
            cache_on,
            doubt: Doubt::about(failed.command, failed.out, failed.timeout_secs),
            is_main: true,
            name: failed.name,
            slot: failed.slot,
            command: failed.command,
            timeout_secs: failed.timeout_secs,
            exec_prefix: &format!("{}.base{}", repo::batch_exec_prefix(batch.id), failed.index),
            dir: &dir,
        };
        match baseline::check_on_base(ctx, exec, &ask, Some((failed.out, failed.commit))).await {
            Ok((BaselineVerdict::Passed, cached)) => {
                metrics.record_baseline(cached, false);
                chance::main_passed(ctx, each).await;
                lately::caught(ctx, (failed.name, failed.command), failed.out, failed.commit, None).await;
                return Err(BatchOutcome::Failed { step: None, reason, cause: failed.cause });
            }
            Ok((BaselineVerdict::Failed(detail), cached)) => {
                metrics.record_baseline(cached, true);
                let tasks: Vec<&str> = entries.iter().map(|e| e.task_id.as_str()).collect();
                let as_main = || chance::main_fails_too(ctx, failed.name, &tasks, failed.out, each);
                let mut on_main = as_main().await;
                if failed.part && matches!(on_main, OnMain::Waits) {
                    return Ok(String::new());
                }
                if matches!(on_main, OnMain::Waits)
                    && again::files(ctx, failed.command, failed.out, failed.commit).await.is_some()
                {
                    let (dir, prefix) = (format!("{dir}w"), format!("{}w", ask.exec_prefix));
                    let whole = BaselineCheck { dir: &dir, exec_prefix: &prefix, ..ask };
                    match Box::pin(baseline::check_on_base(ctx, exec, &whole, None)).await {
                        Ok((BaselineVerdict::Passed, _)) => {
                            chance::main_passed(ctx, each).await;
                            lately::caught(ctx, (failed.name, failed.command), failed.out, failed.commit, None).await;
                            return Err(BatchOutcome::Failed {
                                step: None,
                                reason: reason + PASSES_WHOLE,
                                cause: failed.cause,
                            });
                        }
                        Ok((BaselineVerdict::Failed(_), _)) => on_main = as_main().await,
                        Ok((BaselineVerdict::FailedHere(_) | BaselineVerdict::Unavailable(_), _)) => {}
                        Err(outcome) => return Err(ended(outcome)),
                    }
                }
                let (reason, cause) = match on_main {
                    OnMain::LetThrough(note) => return Ok(note),
                    // Main does not take the blame for these, nor do the other members.
                    OnMain::ToRepair(why) => (reason + &why, failed.cause),
                    OnMain::Own(why) => {
                        let what = (failed.name, failed.command);
                        lately::caught(ctx, what, failed.out, failed.commit, Some(&detail)).await;
                        (reason + &why, failed.cause)
                    }
                    OnMain::Waits => (baseline::red_main_reason(failed.name, base, &detail), "red_main"),
                };
                return Err(BatchOutcome::Failed { step: None, reason, cause });
            }
            Ok((BaselineVerdict::FailedHere(detail), cached)) => {
                metrics.record_baseline(cached, false);
                let reason = baseline::failed_here_reason(failed.name, base, ask.worker, &detail);
                return Err(BatchOutcome::Failed { step: None, reason, cause: "worker_fault" });
            }
            Ok((BaselineVerdict::Unavailable(why), cached)) => {
                metrics.record_baseline(cached, false);
                unavailable = why;
            }
            Err(outcome) => return Err(ended(outcome)),
        }
    }
    Err(match env_fault {
        Some(fault) => BatchOutcome::Infra(GateError::Worker(format!(
            "`{}` could not run in the gate environment ({}), and main could not be checked: {unavailable}",
            failed.name, fault.detail
        ))),
        None => BatchOutcome::Failed { step: None, reason, cause: failed.cause },
    })
}

/// How a check of main that never got a verdict ends the batch that asked for it.
fn ended(outcome: AttemptOutcome) -> BatchOutcome {
    match outcome {
        AttemptOutcome::Paused => BatchOutcome::Paused,
        AttemptOutcome::Stopped => BatchOutcome::Stopped,
        AttemptOutcome::WorkerGone(why) => BatchOutcome::WorkerGone(why),
        AttemptOutcome::Infra(e) => BatchOutcome::Infra(e),
        AttemptOutcome::Wait(why) => BatchOutcome::Infra(GateError::Worker(why)),
        _ => BatchOutcome::Infra(GateError::Worker("the check of main ended without a verdict".into())),
    }
}

/// Runs one batch to its boundary (`ready`, `failed`, `conflict`, `stale`, ...). Never writes
/// terminal gate/task state and never moves main. `before`: what its members passed of the long checks
/// together already. The short ones run always.
pub async fn run_batch(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    batch: GateBatchRow,
    entries: Vec<GateBatchEntryRow>,
    before: Before,
) -> BatchOutcome {
    let carried = before == Before::All;
    let project = ctx.settings.project.clone();
    let mut fresh = match ctx.store.gate_batch(batch.id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return BatchOutcome::Failed {
                step: None,
                reason: "the batch no longer exists".into(),
                cause: "invalid_state",
            };
        }
        Err(e) => return BatchOutcome::Infra(e.into()),
    };
    if !matches!(fresh.state, andaime_store::BatchState::Constructing | andaime_store::BatchState::Checking) {
        return BatchOutcome::Failed {
            step: None,
            reason: format!("the batch is {} and cannot run", fresh.state),
            cause: "invalid_state",
        };
    }
    if repo::batch_plan_fingerprint(&ctx.settings) != fresh.plan_fp {
        return BatchOutcome::Failed {
            step: None,
            reason: "the check plan changed while the batch ran".into(),
            cause: "plan_changed",
        };
    }
    if crate::run::run_paused(ctx).await {
        return BatchOutcome::Paused;
    }
    let worker = fresh.worker_id.clone().unwrap_or_default();
    if let Err(out) = still_worker(ctx, exec, &worker).await {
        return out;
    }
    let info = exec.worker_info(&worker);
    let mut env = info.as_ref().map_or_else(EnvIdentity::default, |w| env_from_worker(&project, w));
    let base_env_tag = env.tag();
    let mut entries = if entries.is_empty() {
        match ctx.store.gate_batch_entries(batch.id).await {
            Ok(e) => e,
            Err(e) => return BatchOutcome::Infra(e.into()),
        }
    } else {
        entries
    };
    if entries.is_empty() {
        return BatchOutcome::Failed { step: None, reason: "the batch has no members".into(), cause: "invalid_state" };
    }
    let mut timings = fresh.timings;
    let batch_id = fresh.id;
    let call_id = |step: &str| repo::batch_exec_id(batch_id, step);

    // ---- 1. Chain merge construction -------------------------------------------------------
    let mut i = fresh.step as usize;
    while i < entries.len() {
        if crate::run::run_paused(ctx).await {
            return BatchOutcome::Paused;
        }
        if let Err(out) = still_worker(ctx, exec, &worker).await {
            return out;
        }
        // The first member is merged with the branch main itself, the others with the step before.
        let grounded = if i == 0 { on_main(ctx, &fresh).await } else { stands(ctx, &fresh).await };
        if !grounded {
            return BatchOutcome::Stale { new_main: current_main(ctx).await };
        }
        let entry = match entries.get(i) {
            Some(entry) => entry.clone(),
            None => {
                return BatchOutcome::Failed {
                    step: Some(i),
                    reason: "the batch has no member at this step".into(),
                    cause: "invalid_state",
                };
            }
        };
        if entry.batch_id != batch_id {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: "the batch entry is foreign".into(),
                cause: "invalid_state",
            };
        }
        let Some(task) = ctx.store.task(&entry.task_id).await.ok().flatten() else {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: "the member task no longer exists".into(),
                cause: "invalid_state",
            };
        };
        let Some(attempt) = ctx.store.gate_attempt(entry.attempt_id).await.ok().flatten() else {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: "the member attempt no longer exists".into(),
                cause: "invalid_state",
            };
        };
        if task.state != TaskState::Gate
            || attempt.state != AttemptState::Ready
            || attempt.gate_id != entry.gate_id
            || attempt.task_head_sha.as_deref() != Some(entry.task_head_sha.as_str())
        {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: "a batch member moved before its merge".into(),
                cause: "invalid_state",
            };
        }
        if repo::plan_fingerprint(&ctx.settings, &task) != attempt.plan_fp {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: "the check plan changed while the batch ran".into(),
                cause: "plan_changed",
            };
        }
        let branch = task_branch(&task);
        let head_now = ctx.repos.rev(&project, &branch).await.ok().flatten();
        if head_now.as_deref() != Some(entry.task_head_sha.as_str()) {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: format!("the task branch {branch} moved while the batch ran"),
                cause: "task_branch_changed",
            };
        }
        let prev_commit = if i == 0 { fresh.base_sha.clone() } else { fresh.head_sha.clone().unwrap_or_default() };
        // A member already contained in the chain (a zero-commit branch, or work that main or a
        // member before it has) is not a merge step: the batch goes on without it.
        let member_head = entry.task_head_sha.as_str();
        let contained = member_head == prev_commit
            || (full_sha(member_head)
                && full_sha(&prev_commit)
                && match (
                    ctx.repos.has_commit(&project, member_head).await,
                    ctx.repos.has_commit(&project, &prev_commit).await,
                ) {
                    (Ok(true), Ok(true)) => match ctx.repos.is_ancestor(&project, member_head, &prev_commit).await {
                        Ok(found) => found,
                        Err(e) => return BatchOutcome::Infra(e.into()),
                    },
                    (Err(e), _) | (_, Err(e)) => return BatchOutcome::Infra(e.into()),
                    _ => false,
                });
        if contained {
            let mut left = BatchLeftOut {
                task_id: entry.task_id.clone(),
                gate_id: entry.gate_id,
                attempt_id: entry.attempt_id,
                ..BatchLeftOut::default()
            };
            left.with = entries.iter().take(i).map(|e| e.task_id.clone()).collect();
            match left_out::go_on_without(ctx, &mut fresh, &mut entries, left).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => return BatchOutcome::Infra(e),
            }
            return BatchOutcome::Failed {
                step: Some(i),
                reason: format!(
                    "the member {} is already contained in {} (no-op merge)",
                    entry.task_id,
                    repo::short_commit(&prev_commit)
                ),
                cause: "no_op_member",
            };
        }
        let prev_branch = if i == 0 {
            MAIN.to_owned()
        } else if fresh.branch_pending {
            fresh.prev_branch.clone()
        } else {
            fresh.branch.clone()
        };
        if i > 0 && (prev_commit.is_empty() || prev_branch.is_empty()) {
            return BatchOutcome::Failed {
                step: Some(i),
                reason: "the batch chain has no previous step".into(),
                cause: "invalid_state",
            };
        }
        if i > 0 {
            let prev_head = ctx.repos.rev(&project, &prev_branch).await.ok().flatten();
            if prev_head.as_deref() != Some(prev_commit.as_str()) {
                return BatchOutcome::Failed {
                    step: Some(i),
                    reason: format!(
                        "the batch step branch {prev_branch} no longer points at the recorded commit {prev_commit}"
                    ),
                    cause: "invalid_state",
                };
            }
        }
        // Durable step branch before the merge call (P0-09).
        let (step_branch, resumed) = if fresh.branch_pending {
            (fresh.branch.clone(), true)
        } else {
            let branch_name = repo::batch_step_branch(batch_id, i);
            match ctx.store.gate_batch_begin_step(batch_id, u32::try_from(i).unwrap_or(u32::MAX), &branch_name).await {
                Ok(true) => (branch_name, false),
                Ok(false) => {
                    return BatchOutcome::Failed {
                        step: Some(i),
                        reason: "the batch changed concurrently".into(),
                        cause: "invalid_state",
                    };
                }
                Err(e) => return BatchOutcome::Infra(e.into()),
            }
        };
        // Crash-after-push-before-record: if the stored pending branch already holds a verified
        // merge commit with the expected parents, adopt it instead of merging again.
        let mut merged: Option<(String, String)> = None;
        if resumed
            && let Ok(Some(pushed)) = ctx.repos.rev(&project, &step_branch).await
            && full_sha(&pushed)
            && ctx.repos.has_commit(&project, &pushed).await.unwrap_or(false)
            && ctx.repos.parents(&project, &pushed).await.unwrap_or_default()
                == [prev_commit.as_str(), entry.task_head_sha.as_str()]
            && let Ok(tree) = ctx.repos.tree(&project, &pushed).await
        {
            merged = Some((pushed, tree));
        }
        let (commit, step_tree) = if let Some(found) = merged {
            found
        } else {
            if crate::run::run_paused(ctx).await {
                return BatchOutcome::Paused;
            }
            if let Err(out) = still_worker(ctx, exec, &worker).await {
                return out;
            }
            let message = format!("Merge {branch} (batch {batch_id})");
            let input = repo::merge_input(&project, &fresh.checkout_dir, &branch, &prev_branch, &step_branch, &message);
            let call = ExecCall {
                worker: worker.clone(),
                // By its rank: another member may have been at this step before.
                id: call_id(&format!("merge{}", entry.rank)),
                tool: "repo".into(),
                input,
                cwd: None,
                timeout: REPO_TIMEOUT,
            };
            let started = Instant::now();
            let out = match exec.exec(call, &ctx.shutdown).await {
                Ok(out) => out,
                Err(e) => return map_call_error(e),
            };
            let answer = match repo::repo_answer("merge", &out) {
                Ok(v) => v,
                Err(why) => return BatchOutcome::Infra(GateError::Worker(format!("repo merge: {why}"))),
            };
            timings.merge_ms =
                timings.merge_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            if answer.get("merged").and_then(Value::as_bool) != Some(true) {
                let files = strings(answer.get("conflicts"));
                let before = entries.get(..i).unwrap_or_default();
                let left = match left_out::leaves(ctx, &entry, before, files.clone()).await {
                    Ok(left) => left,
                    Err(e) => return BatchOutcome::Infra(e),
                };
                match left_out::go_on_without(ctx, &mut fresh, &mut entries, left).await {
                    Ok(true) => continue,
                    Ok(false) if i == 0 => return BatchOutcome::Conflict { files },
                    Ok(false) => {
                        return BatchOutcome::Failed {
                            step: Some(i),
                            reason: "the batch changed while its step merged".into(),
                            cause: "invalid_state",
                        };
                    }
                    Err(e) => return BatchOutcome::Infra(e),
                }
            }
            let expect = attempt::MergeExpect {
                base: Some(prev_commit.as_str()),
                head: Some(entry.task_head_sha.as_str()),
                gate_branch: &step_branch,
                branch: &branch,
                branch_before: Some(entry.task_head_sha.as_str()),
            };
            let checked = match attempt::assess_merge(ctx, &expect, &answer).await {
                Ok(attempt::MergeVerdict::Accepted(found)) => found,
                Ok(attempt::MergeVerdict::BranchMoved(reason)) => {
                    return BatchOutcome::Failed { step: Some(i), reason, cause: "task_branch_changed" };
                }
                Ok(attempt::MergeVerdict::Invalid(reason)) => {
                    let no_op = answer.get("no_op").and_then(Value::as_bool) == Some(true)
                        || attempt::text(&answer, "commit").as_deref() == Some(prev_commit.as_str());
                    if no_op {
                        return BatchOutcome::Failed {
                            step: Some(i),
                            reason: format!("the batch step merge was a no-op: {reason}"),
                            cause: "no_op_member",
                        };
                    }
                    // Another batch landed before the worker fetched main: that is nobody's fault.
                    if i == 0 && !on_main(ctx, &fresh).await {
                        return BatchOutcome::Stale { new_main: current_main(ctx).await };
                    }
                    return BatchOutcome::Infra(GateError::Worker(reason));
                }
                Err(e) => return BatchOutcome::Infra(e),
            };
            if checked.no_op {
                return BatchOutcome::Failed {
                    step: Some(i),
                    reason: format!("the batch step merge of {} was a no-op", entry.task_id),
                    cause: "task_branch_changed",
                };
            }
            let (commit, tree) = (checked.commit, checked.tree);
            if i == 0 && !on_main(ctx, &fresh).await {
                return BatchOutcome::Stale { new_main: current_main(ctx).await };
            }
            (commit, tree)
        };
        let recorded = ctx
            .store
            .gate_batch_record_step(
                batch_id,
                u32::try_from(i).unwrap_or(u32::MAX),
                &commit,
                &step_branch,
                &step_tree,
                &worker,
            )
            .await;
        match recorded {
            Ok(true) => {}
            Ok(false) => {
                return BatchOutcome::Failed {
                    step: Some(i),
                    reason: "the batch changed while its step merged".into(),
                    cause: "invalid_state",
                };
            }
            Err(e) => return BatchOutcome::Infra(e.into()),
        }
        let _ = ctx.store.gate_batch_timings(batch_id, &timings).await;
        match ctx.store.gate_batch(batch_id).await {
            Ok(Some(row)) => fresh = row,
            Ok(None) => {
                return BatchOutcome::Failed {
                    step: Some(i),
                    reason: "the batch disappeared".into(),
                    cause: "invalid_state",
                };
            }
            Err(e) => return BatchOutcome::Infra(e.into()),
        }
        i = fresh.step as usize;
    }
    let Some(final_head) = fresh.head_sha.clone().filter(|h| !h.is_empty()) else {
        return BatchOutcome::Failed {
            step: None,
            reason: "the batch has no merged head".into(),
            cause: "invalid_state",
        };
    };
    let Some(final_tree) = fresh.tree_sha.clone().filter(|t| !t.is_empty()) else {
        return BatchOutcome::Failed {
            step: None,
            reason: "the batch has no merged tree".into(),
            cause: "invalid_state",
        };
    };

    // ---- 2. Combined-tree verification and checks ------------------------------------------
    if crate::run::run_paused(ctx).await {
        return BatchOutcome::Paused;
    }
    if let Err(out) = still_worker(ctx, exec, &worker).await {
        return out;
    }
    if info.as_ref().is_some_and(|w| w.verify_checkout) {
        let step = format!("verify{}", repo::env_suffix(&base_env_tag));
        let ask = repo::verify_checkout_input(&fresh.checkout_dir, &final_head, &final_tree);
        let call = ExecCall {
            worker: worker.clone(),
            id: call_id(&step),
            tool: "repo".into(),
            input: ask,
            cwd: None,
            timeout: REPO_TIMEOUT,
        };
        let out = match exec.exec(call, &ctx.shutdown).await {
            Ok(out) => out,
            Err(e) => return map_call_error(e),
        };
        let answer = match repo::repo_answer("verify_checkout", &out) {
            Ok(v) => v,
            Err(why) => return BatchOutcome::Infra(GateError::Worker(format!("repo verify_checkout: {why}"))),
        };
        if !attempt::checkout_matches(&answer, &final_head, &final_tree) {
            return BatchOutcome::Infra(GateError::Worker(format!(
                "the batch checkout is not the verified combined tree: {answer}"
            )));
        }
    }
    let trial = Trial::begin(ctx, exec, &fresh, &entries, carried);
    // Toolchain probe and cache identity run on the verified combined checkout, after the chain
    // is materialized and verified, so every check's cache key binds the exact combined tree.
    let cache_requested = ctx.settings.gate.cache == CacheMode::Run && info.as_ref().is_some_and(|w| w.verify_checkout);
    if cache_requested
        && let Some(probe) = ctx.settings.gate.toolchain_probe.as_deref().map(str::trim).filter(|p| !p.is_empty())
    {
        if let Err(out) = still_worker(ctx, exec, &worker).await {
            return out;
        }
        let step = env::probe_step(probe);
        let (ask, secs_dur) = attempt::shell(probe, env::PROBE_TIMEOUT_SECS);
        let probe_call = ExecCall {
            worker: worker.clone(),
            id: call_id(&step),
            tool: "shell".into(),
            input: ask,
            cwd: Some(fresh.checkout_dir.clone()),
            timeout: secs_dur,
        };
        match exec.exec(probe_call, &ctx.shutdown).await {
            Ok(out) => {
                if let Some(digest) = env::toolchain_digest(probe, &out) {
                    env.toolchain_digest = digest;
                }
            }
            Err(GateError::Stopped) => return BatchOutcome::Stopped,
            Err(GateError::Paused) => return BatchOutcome::Paused,
            Err(e @ GateError::WorkerGone(_)) => return map_call_error(e),
            Err(e) => {
                tracing::warn!(batch = batch_id, error = %e, "the batch toolchain probe failed; cache is off");
            }
        }
    }
    let cache_on = cache_requested && env.complete();
    let env_tag = env.tag();
    let verdict_env = if cache_on { env.digest() } else { String::new() };
    let mut checks: Vec<GateCheck> = ctx
        .settings
        .checks
        .iter()
        .map(|c| GateCheck { name: c.name.clone(), state: "queued".into(), ..GateCheck::default() })
        .collect();
    if fresh.state == andaime_store::BatchState::Constructing {
        match ctx.store.gate_batch_begin_checks(batch_id, &checks).await {
            Ok(true) => {}
            Ok(false) => {
                return BatchOutcome::Failed {
                    step: None,
                    reason: "the batch is no longer constructing".into(),
                    cause: "invalid_state",
                };
            }
            Err(e) => return BatchOutcome::Infra(e.into()),
        }
    } else {
        match ctx.store.gate_batch_checks(batch_id, &checks).await {
            Ok(true) => {}
            Ok(false) => {
                return BatchOutcome::Failed {
                    step: None,
                    reason: "the batch is no longer checking".into(),
                    cause: "invalid_state",
                };
            }
            Err(e) => return BatchOutcome::Infra(e.into()),
        }
    }
    let project_cmd = ctx.settings.done_test.as_deref().map(str::trim).filter(|c| !c.is_empty());
    // Main's verdict on the combined tree, from the configured check that runs the project's
    // done-test command (the same command never runs twice on one tree) or from section 3.
    let mut main_test: Option<MainTest> = None;
    // Whether a check of the same command was let through: that is no verdict on main, and it would only
    // fail again.
    let mut answered = false;
    for (idx, check) in ctx.settings.checks.iter().enumerate() {
        let runs = before.of(&ctx.settings.checks, idx);
        if runs == Runs::Nothing {
            set(&mut checks, idx, "queued", groups::PASSED.into(), false, None);
            continue;
        }
        let is_project_test = project_cmd == Some(check.command.trim());
        if crate::run::run_paused(ctx).await {
            return BatchOutcome::Paused;
        }
        if let Err(out) = still_worker(ctx, exec, &worker).await {
            return out;
        }
        if !stands(ctx, &fresh).await {
            return BatchOutcome::Stale { new_main: current_main(ctx).await };
        }
        let timeout_secs = repo::normalized_timeout(check.timeout_secs);
        let cacheable = cache_on && check.cache != Some(CacheMode::Off);
        if cacheable {
            let key = env::check_key(
                ctx.run_id,
                &project,
                format!("check:{}", check.name),
                &final_tree,
                &fresh.base_sha,
                &check.command,
                timeout_secs,
                &env,
            );
            match ctx.store.gate_cache_get(&key.key()).await {
                Ok(Some(entry)) => {
                    set(&mut checks, idx, "pass", entry.detail.clone(), true, None);
                    if is_project_test {
                        main_test = attempt::remembered_verdict(&final_head, &verdict_env, entry.tests);
                    }
                    tracing::info!(
                        batch = batch_id, check = %check.name, cached = true, duration_ms = 0, worker = %worker,
                        env = %env_tag, "batch check"
                    );
                    metrics.record_check(true);
                    if let Err(outcome) = keep_checks(ctx, batch_id, &checks).await {
                        return outcome;
                    }
                    ctx.emit(RunEvent::Gate);
                    continue;
                }
                Ok(None) => {
                    tracing::debug!(batch = batch_id, check = %check.name, "batch check cache miss");
                }
                Err(e) => {
                    tracing::warn!(
                        batch = batch_id, check = %check.name, error = %e, "could not read the gate cache"
                    );
                }
            }
        }
        set(&mut checks, idx, "running", String::new(), false, None);
        if let Err(outcome) = keep_checks(ctx, batch_id, &checks).await {
            return outcome;
        }
        ctx.emit(RunEvent::Gate);
        let started = Instant::now();
        let run = CheckRun {
            check,
            timeout_secs,
            worker: &worker,
            batch: &fresh,
            info: info.as_ref(),
            env: (&env, &env_tag),
            on: Combined { commit: &final_head, tree: &final_tree, entries: &entries },
        };
        // Of a part of a group that failed only what failed there, if anything of that is left in it. Else what failed
        // for others lately first: if the batch is at fault there, the rest need not run. That main fails it too says
        // nothing of the rest.
        let mut done = None;
        let part = match runs {
            Runs::Only(files) => match again::on(ctx, &check.command, files, &final_head).await {
                Some(there) if there.is_empty() => {
                    done = Some(String::new());
                    None
                }
                there => there.map(|there| again::told(&check.command, &there)),
            },
            _ if check.long() && !lately::passed(ctx, &entries, &check.name).await => {
                lately::first(ctx, check, &final_head).await
            }
            _ => None,
        };
        let only = matches!(runs, Runs::Only(_));
        if let Some(command) = part {
            let index = ctx.settings.checks.len().saturating_add(1).saturating_add(idx);
            let first = match run.once(ctx, exec, index, &command).await {
                Ok(first) => first,
                Err(outcome) => return outcome,
            };
            if only && (first.through.is_some() || matches!(attempt::judge(&first.out), Ran::Passed)) {
                done = Some(first.through.clone().unwrap_or_else(|| first.note.clone()));
            } else if let Ran::Failed(log) = attempt::judge(&first.out)
                && first.at_fault()
            {
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                set(&mut checks, idx, "fail", log.clone(), false, Some(elapsed_ms));
                let _ = ctx.store.gate_batch_checks(batch_id, &checks).await;
                match run.blamed(ctx, exec, metrics, (idx, cache_on, true), (&first, &log)).await {
                    Ok(why) => done = (only && !why.is_empty()).then_some(why),
                    Err(outcome) => {
                        timings.checks_ms = timings.checks_ms.saturating_add(elapsed_ms);
                        let _ = ctx.store.gate_batch_timings(batch_id, &timings).await;
                        // Its own parts run the same.
                        let same = if let Before::But(rest) = &before { Some(rest.clone()) } else { None };
                        return parts::parted(outcome, same.filter(|_| only && entries.len() > 1));
                    }
                }
                set(&mut checks, idx, "running", String::new(), false, None);
                if let Err(outcome) = keep_checks(ctx, batch_id, &checks).await {
                    return outcome;
                }
            }
        }
        if let Some(note) = done {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            timings.checks_ms = timings.checks_ms.saturating_add(elapsed_ms);
            // It says nothing of main, nor of the check, and nothing remembers it as a pass.
            answered |= is_project_test;
            let detail = if note.is_empty() { parts::REST.to_owned() } else { format!("{}. {note}", parts::REST) };
            set(&mut checks, idx, "pass", detail, false, Some(elapsed_ms));
            tracing::info!(
                batch = batch_id, check = %check.name, duration_ms = elapsed_ms, worker = %worker,
                "batch check: a part ran what failed for its group"
            );
            metrics.record_check(false);
            if let Err(outcome) = keep_checks(ctx, batch_id, &checks).await {
                return outcome;
            }
            ctx.emit(RunEvent::Gate);
            continue;
        }
        let ran = match run.once(ctx, exec, idx, &check.command).await {
            Ok(ran) => ran,
            Err(outcome) => return outcome,
        };
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        timings.checks_ms = timings.checks_ms.saturating_add(elapsed_ms);
        let found = counts::parse(&ran.out.content);
        match attempt::judge(&ran.out) {
            Ran::Passed => {
                if ran.note.is_empty() {
                    pace::note(ctx, &check.name, elapsed_ms, &ran.out).await;
                    chance::passed(ctx, &check.name).await;
                    baseline::note_pass(&mut checks, idx, &check.command, &env, info.as_ref());
                }
                let counted = found.map(attempt::describe).unwrap_or_default();
                let detail = [counted, ran.note].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ");
                if is_project_test {
                    main_test = attempt::verdict(&final_head, &verdict_env, &ran.out, found);
                }
                set(&mut checks, idx, "pass", detail.clone(), false, Some(elapsed_ms));
                tracing::info!(
                    batch = batch_id, check = %check.name, cached = false, duration_ms = elapsed_ms, worker = %worker,
                    env = %env_tag, "batch check"
                );
                metrics.record_check(false);
                if cacheable {
                    let key = env::check_key(
                        ctx.run_id,
                        &project,
                        format!("check:{}", check.name),
                        &final_tree,
                        &fresh.base_sha,
                        &check.command,
                        timeout_secs,
                        &env,
                    );
                    let cache_entry = env::cache_entry(&key, found, detail, andaime_store::now_ms());
                    if let Err(e) = ctx.store.gate_cache_put(&cache_entry).await {
                        tracing::warn!(batch = batch_id, check = %check.name, error = %e, "could not store a gate cache entry");
                    }
                }
                if let Err(outcome) = keep_checks(ctx, batch_id, &checks).await {
                    return outcome;
                }
                ctx.emit(RunEvent::Gate);
            }
            Ran::Failed(log) => {
                let why = if let Some(why) = ran.through {
                    why
                } else {
                    set(&mut checks, idx, "fail", log.clone(), false, Some(elapsed_ms));
                    let _ = ctx.store.gate_batch_checks(batch_id, &checks).await;
                    let _ = ctx.store.gate_batch_timings(batch_id, &timings).await;
                    match run.blamed(ctx, exec, metrics, (idx, cache_on, false), (&ran, &log)).await {
                        Ok(why) => why,
                        Err(outcome) if entries.len() < 2 => return outcome,
                        Err(outcome) => {
                            return parts::parted(outcome, parts::rest(ctx, check, &ran.out, &final_head).await);
                        }
                    }
                };
                // Nothing remembers it as a pass: the next one may be worse than main.
                answered |= is_project_test;
                set(&mut checks, idx, "pass", why, false, Some(elapsed_ms));
                tracing::info!(
                    batch = batch_id, check = %check.name, cached = false, duration_ms = elapsed_ms, worker = %worker,
                    env = %env_tag, "batch check let through"
                );
                metrics.record_check(false);
                if let Err(outcome) = keep_checks(ctx, batch_id, &checks).await {
                    return outcome;
                }
                ctx.emit(RunEvent::Gate);
            }
            Ran::Broken(why) => {
                let reason = format!("the batch check `{}` could not run: {why}", check.name);
                if attempt::broken_check_is_lost_checkout(&why) {
                    return BatchOutcome::Failed { step: Some(idx), reason, cause: "worker_lost_checkout" };
                }
                return BatchOutcome::Infra(GateError::Worker(reason));
            }
        }
    }

    // ---- 3. Project done-test once on the combined tree ------------------------------------
    // A check of the same command answers it, and fails the batch as the done-test itself would
    // when its test counts say it did not really pass.
    if let Some(test) = main_test.as_ref().filter(|test| !test.passed) {
        return BatchOutcome::Failed {
            step: None,
            reason: format!("The project's done-test failed on main merged with {}: {}", whose(&entries), test.detail),
            cause: "done_test",
        };
    }
    let mut sample = main_test.as_ref().and_then(|test| test.tests);
    if let Some(cmd) =
        project_cmd.filter(|_| main_test.is_none() && !answered && !matches!(before, Before::All | Before::Checks))
    {
        if crate::run::run_paused(ctx).await {
            return BatchOutcome::Paused;
        }
        if let Err(out) = still_worker(ctx, exec, &worker).await {
            return out;
        }
        if !stands(ctx, &fresh).await {
            return BatchOutcome::Stale { new_main: current_main(ctx).await };
        }
        let timeout_secs = repo::normalized_timeout(DONE_TEST_TIMEOUT_SECS);
        let mut cached_hit = None;
        if cache_on {
            let key = env::check_key(
                ctx.run_id,
                &project,
                "project-test".into(),
                &final_tree,
                &fresh.base_sha,
                cmd,
                timeout_secs,
                &env,
            );
            match ctx.store.gate_cache_get(&key.key()).await {
                Ok(Some(entry)) => {
                    tracing::info!(
                        batch = batch_id, check = "project-test", cached = true, duration_ms = 0, worker = %worker,
                        env = %env_tag, "batch check"
                    );
                    metrics.record_check(true);
                    cached_hit = Some(entry);
                }
                Ok(None) => {
                    tracing::debug!(batch = batch_id, check = "project-test", "batch check cache miss");
                }
                Err(e) => {
                    tracing::warn!(
                        batch = batch_id, check = "project-test", error = %e, "could not read the gate cache"
                    );
                }
            }
        }
        if let Some(entry) = cached_hit {
            sample = entry.tests;
            main_test = Some(MainTest {
                commit: final_head.clone(),
                passed: true,
                tests: entry.tests,
                detail: entry.detail,
                at: andaime_store::now_ms(),
                env: verdict_env.clone(),
            });
        } else {
            let (ask, secs_dur) = attempt::shell(cmd, DONE_TEST_TIMEOUT_SECS);
            let step_id = repo::project_test_step(cmd, &env_tag);
            let call = ExecCall {
                worker: worker.clone(),
                id: call_id(&step_id),
                tool: "shell".into(),
                input: ask,
                cwd: Some(fresh.checkout_dir.clone()),
                timeout: secs_dur,
            };
            let started = Instant::now();
            let mut out = match exec.exec(call, &ctx.shutdown).await {
                Ok(out) => out,
                Err(e) => return map_call_error(e),
            };
            let judge = |out: &ToolOutput| {
                let found = counts::parse(&out.content);
                (attempt::verdict(&final_head, &verdict_env, out, found), found)
            };
            let (mut judged, mut found) = judge(&out);
            let (mut note, mut cause) = (String::new(), "done_test");
            let (mut each, mut through) = (BTreeSet::new(), false);
            if judged.as_ref().is_some_and(|test| !test.passed) {
                let failed = Failed {
                    index: ctx.settings.checks.len(),
                    name: "project-test",
                    slot: "project-test",
                    command: cmd,
                    timeout_secs,
                    out: &out,
                    commit: &final_head,
                    cause,
                    part: false,
                };
                let on = Combined { commit: &final_head, tree: &final_tree, entries: &entries };
                let passes = |out: &ToolOutput| judge(out).0.is_some_and(|test| test.passed);
                match second_run(ctx, exec, &fresh, info.as_ref(), (&env, &env_tag), &failed, &on, passes).await {
                    Ok(Second::Passed { out: second, .. }) => {
                        (judged, found) = judge(&second);
                        out = second;
                    }
                    Ok(Second::LetThrough(_)) => through = true,
                    Ok(Second::Blame { why, each: names }) => (note, each) = (why, names),
                    Ok(Second::Everybodys { why, each: names }) => {
                        (note, cause, each) = (format!("\n\n{why}"), chance::EVERYBODYS, names);
                    }
                    Err(outcome) => return ended(outcome),
                }
            }
            timings.done_test_ms =
                timings.done_test_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            metrics.record_check(false);
            match judged {
                Some(test) if test.passed => {
                    tracing::info!(
                        batch = batch_id, check = "project-test", cached = false, duration_ms = timings.done_test_ms,
                        worker = %worker, env = %env_tag, "batch check"
                    );
                    if cache_on {
                        let key = env::check_key(
                            ctx.run_id,
                            &project,
                            "project-test".into(),
                            &final_tree,
                            &fresh.base_sha,
                            cmd,
                            timeout_secs,
                            &env,
                        );
                        let cache_entry = env::cache_entry(&key, found, test.detail.clone(), andaime_store::now_ms());
                        if let Err(e) = ctx.store.gate_cache_put(&cache_entry).await {
                            tracing::warn!(batch = batch_id, check = "project-test", error = %e, "could not store a gate cache entry");
                        }
                    }
                    sample = found;
                    main_test = Some(test);
                }
                Some(_) if through => {}
                Some(test) => {
                    let failed = Failed {
                        index: ctx.settings.checks.len(),
                        name: "project-test",
                        slot: "project-test",
                        command: cmd,
                        timeout_secs,
                        out: &out,
                        commit: &final_head,
                        cause,
                        part: false,
                    };
                    let who = whose(&entries);
                    let reason =
                        format!("The project's done-test failed on main merged with {who}: {}{note}", test.detail);
                    let env = (&env, env_tag.as_str(), cache_on);
                    let on = (entries.as_slice(), &each);
                    if let Err(outcome) =
                        blame(ctx, exec, metrics, &fresh, info.as_ref(), env, &failed, on, reason).await
                    {
                        return outcome;
                    }
                }
                None => {
                    return BatchOutcome::Infra(GateError::Worker(format!(
                        "the project's done-test could not run on the combined tree: {}",
                        first_line(&out.content)
                    )));
                }
            }
        }
    }

    if let Some(reason) = trial.verdict().await {
        return BatchOutcome::Failed { step: None, reason, cause: kept::BROKE };
    }

    // ---- 4. Final staleness checkpoint and ready -------------------------------------------
    if crate::run::run_paused(ctx).await {
        return BatchOutcome::Paused;
    }
    if let Err(out) = still_worker(ctx, exec, &worker).await {
        return out;
    }
    if !stands(ctx, &fresh).await {
        return BatchOutcome::Stale { new_main: current_main(ctx).await };
    }
    match ctx.store.gate_batch_ready(batch_id, &checks, &final_tree, sample, main_test.as_ref(), &timings).await {
        Ok(true) => {}
        Ok(false) => {
            return BatchOutcome::Failed {
                step: None,
                reason: "the batch is no longer checking".into(),
                cause: "invalid_state",
            };
        }
        Err(e) => return BatchOutcome::Infra(e.into()),
    }
    ctx.emit(RunEvent::Gate);
    BatchOutcome::Ready { checks, sample, main_test, tree_sha: final_tree, timings }
}
