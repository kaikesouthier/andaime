//! Baseline attribution for a failed configured check: runs the same check, command, timeout
//! and environment on the base `main` tree in its own verified checkout. A check that fails on
//! main as well is pre-existing (`baseline_red_main`), not the task's fault, and is never charged
//! to the task's send-back or hold budget. The verdict is cached by exact base tree, command,
//! timeout and environment so one red main costs one baseline run per main commit. A main that is
//! known to pass costs none: everything on main went through the gate, whose attempts and batches
//! say what passed on which files.

#![allow(clippy::result_large_err, clippy::too_many_arguments)]

use super::attempt::{self, AttemptOutcome, Ran};
use super::{ExecCall, GateExec, again};
use super::{chance, env, failure};
use crate::run::repo::{self, REPO_TIMEOUT};
use andaime_core::ToolOutput;
use andaime_store::{EnvIdentity, GATE_CACHE_TTL_MS, GateCheck, now_ms};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// A check that may take no longer than this is a short one.
const SHORT_SECS: u32 = 600;
/// How much of a failed check's report is remembered.
const REPORT_MAX: usize = 4096;

/// What a failed check said, in the form [`BaselineVerdict::Failed`] has it for main.
pub(in crate::run) fn report(out: &ToolOutput) -> String {
    failure::clip(&failure::failure_report(&out.content), REPORT_MAX).to_owned()
}

/// The outcome of a baseline check on the base main tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run) enum BaselineVerdict {
    /// The check passed on main: the merged-tree failure is caused by the task's change.
    Passed,
    /// The check failed on main too: pre-existing, never charged to the task. What it said, as
    /// [`report`] gives it.
    Failed(String),
    /// The check failed on main, on this worker: the same tree passed it on another one, or on
    /// this one before. That is the machine's fault, such as a build that ran out of time on a
    /// busy worker, and neither main's nor the task's. What it said, as for [`Self::Failed`].
    FailedHere(String),
    /// The baseline could not be established (legacy worker, checkout/verify failure, broken
    /// run). Callers fall back to task attribution (fail-closed: never auto-pass).
    Unavailable(String),
}

/// Why nothing can pass the check `name` now: main fails it by itself, at `base`.
pub(super) fn red_main_reason(name: &str, base: &str, detail: &str) -> String {
    format!(
        "The configured check `{name}` fails on the base main tree at {} ({base}): {}",
        repo::short_commit(base),
        failure::clip(detail, 1024)
    )
}

/// Why the gate tries again elsewhere: `worker` fails the check `name` on a main that passes it.
pub(super) fn failed_here_reason(name: &str, base: &str, worker: &str, detail: &str) -> String {
    format!(
        "The configured check `{name}` failed on the base main tree at {} on {worker}, and passed on the same tree \
         before: the worker is at fault, not the code. It said: {}",
        repo::short_commit(base),
        failure::clip(detail, 1024)
    )
}

/// What about a failure may be the machine's doing, and so cannot be answered by a pass main had
/// before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::run) enum Doubt {
    Nothing,
    /// The command could not run, such as for want of a program. A pass in an environment nobody
    /// identified does not count.
    Environment,
    /// It ran out of its time, or something in it did. That another worker, or this one yesterday, had
    /// main through in time does not say that this one would now: only main itself does, here. Seen
    /// live: three workers whose line to the internet had all but stopped sent back everybody's work,
    /// for a check that begins with a download.
    Time,
}

impl Doubt {
    /// What there is to doubt about `command`, which ended with `out` and may take `timeout_secs`.
    pub(super) fn about(command: &str, out: &ToolOutput, timeout_secs: u32) -> Self {
        // A test that says so by itself is asked about where the answer takes minutes: a long check
        // has many tests, and most that wait in vain in it do so for what the change broke.
        if failure::ran_out_of_time(out) || (timeout_secs <= SHORT_SECS && failure::waited_in_vain(out)) {
            Self::Time
        } else if failure::classify_env_failure(command, out).is_some() {
            Self::Environment
        } else {
            Self::Nothing
        }
    }
}

/// Everything a baseline check of one configured check needs.
pub(in crate::run) struct BaselineCheck<'a> {
    pub worker: &'a str,
    pub info: &'a super::GateWorker,
    pub base_commit: &'a str,
    pub base_tree: &'a str,
    pub env: &'a EnvIdentity,
    pub env_tag: &'a str,
    pub cache_on: bool,
    pub doubt: Doubt,
    /// Whether the base is main as it was when the gate began, and not an older one or the work another
    /// task builds on: only then is what it fails noted for others ([`chance::main_failed`]).
    pub is_main: bool,
    /// The check name or `project-test` (for the slot and log).
    pub name: &'a str,
    /// The configured slot, e.g. `check:build`.
    pub slot: &'a str,
    pub command: &'a str,
    pub timeout_secs: u32,
    /// Unique exec-id prefix for this baseline run, e.g. `gate.T-001.1.0.base1`.
    pub exec_prefix: &'a str,
    /// The fresh checkout directory for main on the worker.
    pub dir: &'a str,
}

/// The cache key of a baseline verdict: exact base tree, base commit, slot, command, timeout
/// and environment identity. It uses a `baseline:` slot prefix so it can never collide with a
/// gate check pass.
#[must_use]
pub(super) fn baseline_key(
    run_id: i64,
    project: &str,
    slot: &str,
    base_tree: &str,
    base_commit: &str,
    command: &str,
    timeout_secs: u32,
    env: &EnvIdentity,
) -> andaime_store::CheckKey {
    env::check_key(run_id, project, format!("baseline:{slot}"), base_tree, base_commit, command, timeout_secs, env)
}

/// Whether the run already saw this command pass on this exact base commit, as main's recorded
/// done-test: the gate landed the base with that verdict, or settling ran it. The environments
/// must be the same; without the check cache none is recorded, as when settling reads it.
async fn passed_on_main(ctx: &crate::run::RunCtx, req: &BaselineCheck<'_>) -> bool {
    if ctx.settings.done_test.as_deref().is_none_or(|cmd| cmd.trim() != req.command.trim()) {
        return false;
    }
    let env = if req.cache_on && req.env.complete() { req.env.digest() } else { String::new() };
    if env.is_empty() && req.doubt != Doubt::Nothing {
        return false;
    }
    match ctx.store.main_test(ctx.run_id).await {
        Ok(test) => test.is_some_and(|t| t.passed && t.commit == req.base_commit && t.env == env),
        Err(e) => {
            tracing::warn!(check = %req.name, error = %e, "could not read main's recorded done-test");
            false
        }
    }
}

/// Notes in the record of a check that it passed at its first try, for [`passed_in_the_gate`]. One
/// that passed otherwise (a second run, tests in repair left out) proves less than that.
pub(super) fn note_pass(
    checks: &mut [GateCheck],
    index: usize,
    command: &str,
    env: &EnvIdentity,
    info: Option<&super::GateWorker>,
) {
    let tag = info.and_then(|w| env::pass_tag(command, env, &w.image));
    if let (Some(check), Some(tag)) = (checks.get_mut(index), tag) {
        check.ran = tag;
    }
}

/// Whether the gate saw this very command pass on exactly these files within a day, on a machine of
/// the same kind.
async fn passed_in_the_gate(ctx: &crate::run::RunCtx, req: &BaselineCheck<'_>) -> bool {
    let Some(tag) = env::pass_tag(req.command, req.env, &req.info.image) else { return false };
    let since = now_ms().saturating_sub(GATE_CACHE_TTL_MS);
    ctx.store.passed_in_the_gate(ctx.run_id, req.base_tree, &tag, since).await.unwrap_or_else(|e| {
        tracing::warn!(check = %req.name, error = %e, "could not read what the gate saw pass");
        false
    })
}

/// Whether main's tree passed this check before, on whatever worker.
async fn passed_before(ctx: &crate::run::RunCtx, req: &BaselineCheck<'_>) -> bool {
    let cached = ctx.store.passed_somewhere(ctx.run_id, req.base_tree, req.command).await.unwrap_or_else(|e| {
        tracing::warn!(check = %req.name, error = %e, "could not read whether main passed a check before");
        false
    });
    cached || passed_in_the_gate(ctx, req).await
}

/// Runs `check` on the base main tree, using the cached verdict when the exact key is live.
/// Exec errors that end the whole attempt (stop, pause, worker gone) are returned as the mapped
/// [`AttemptOutcome`]; checkout/verify/broken-run problems are `Unavailable` so the caller can
/// keep the safe task attribution.
///
/// `failed`: how the check ended with the change, and on which commit. Then main answers for the tests that
/// failed there alone, where the check can run a part of them ([`again`]). A test file that main does not
/// have, main does not fail.
pub(in crate::run) async fn check_on_base(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    failed: Option<(&ToolOutput, &str)>,
) -> Result<(BaselineVerdict, bool), AttemptOutcome> {
    // What looks like the machine's fault is asked of this machine.
    let known = match req.doubt {
        Doubt::Nothing => passed_on_main(ctx, req).await || passed_in_the_gate(ctx, req).await,
        Doubt::Environment => passed_on_main(ctx, req).await,
        Doubt::Time => false,
    };
    if known {
        tracing::info!(check = %req.name, base = %repo::short_commit(req.base_commit), cached = true, "gate baseline check: main is known green");
        return Ok((BaselineVerdict::Passed, true));
    }
    let project = ctx.settings.project.clone();
    let key_of = |command: &str| {
        (req.cache_on && req.env.complete()).then(|| {
            baseline_key(
                ctx.run_id,
                &project,
                req.slot,
                req.base_tree,
                req.base_commit,
                command,
                req.timeout_secs,
                req.env,
            )
        })
    };
    let only = match failed {
        Some((out, commit)) => match again::files(ctx, req.command, out, commit).await {
            Some(files) => again::on(ctx, req.command, &files, req.base_commit).await,
            None => None,
        },
        None => None,
    };
    if only.as_ref().is_some_and(Vec::is_empty) {
        tracing::info!(check = %req.name, base = %repo::short_commit(req.base_commit), "main has none of the test files that failed");
        return Ok((BaselineVerdict::Passed, false));
    }
    let only = only.unwrap_or_default();
    // What main did with all of the check answers for each part of it.
    let command = again::told(req.command, &only);
    let cache_key = key_of(&command);
    let keys = [key_of(req.command), cache_key.clone().filter(|_| !only.is_empty())];
    for key in keys.iter().flatten() {
        match ctx.store.gate_baseline_get(&key.key()).await {
            Ok(Some((true, _))) if req.doubt != Doubt::Time => {
                tracing::info!(check = %req.name, base = %repo::short_commit(req.base_commit), cached = true, "gate baseline check");
                return Ok((BaselineVerdict::Passed, true));
            }
            Ok(Some((true, _))) => {}
            // It passed elsewhere since: ask this worker again.
            Ok(Some((false, _))) if passed_before(ctx, req).await => {}
            Ok(Some((false, detail))) => {
                tracing::info!(check = %req.name, base = %repo::short_commit(req.base_commit), cached = true, "gate baseline check");
                return Ok((BaselineVerdict::Failed(detail), true));
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(check = %req.name, error = %e, "could not read the baseline cache");
            }
        }
    }
    if !(req.info.checkout_commit && req.info.verify_checkout) {
        return Ok((
            BaselineVerdict::Unavailable(
                "the gate worker cannot materialize a separate verified checkout of main".to_owned(),
            ),
            false,
        ));
    }
    if let Some((out, commit)) = failed.filter(|_| only.is_empty())
        && passes_some(ctx, exec, req, out, commit).await?
    {
        return Ok((BaselineVerdict::Passed, false));
    }
    let outcome = run_on_tree(ctx, exec, req, &only).await;
    // Every checkout the baseline materialized is queued for the worker's guarded cleanup.
    let _ = super::settle::enqueue_dir_clean(ctx, req.worker, req.dir).await;
    let verdict = match outcome? {
        OnTree::Unavailable(why) => BaselineVerdict::Unavailable(why),
        OnTree::Ran(out) => match attempt::judge(&out) {
            Ran::Passed => BaselineVerdict::Passed,
            Ran::Broken(why) => BaselineVerdict::Unavailable(format!("the baseline check could not run: {why}")),
            Ran::Failed(log) => {
                let detail = failure::clip(&log, REPORT_MAX).to_owned();
                if passed_before(ctx, req).await {
                    tracing::warn!(check = %req.name, base = %repo::short_commit(req.base_commit), worker = req.worker, "main fails a check here that it passed before: the worker's fault");
                    BaselineVerdict::FailedHere(detail)
                } else {
                    if req.is_main {
                        chance::main_failed(ctx, req.name, &out).await;
                    }
                    BaselineVerdict::Failed(detail)
                }
            }
        },
    };
    if let Some(key) = &cache_key {
        let (passed, detail) = match &verdict {
            BaselineVerdict::Passed => (true, String::new()),
            // Perhaps only here, and only now: the next one who asks may be on another worker.
            BaselineVerdict::Failed(_) if req.doubt == Doubt::Time => return Ok((verdict, false)),
            BaselineVerdict::Failed(detail) => (false, detail.clone()),
            BaselineVerdict::FailedHere(_) | BaselineVerdict::Unavailable(_) => return Ok((verdict, false)),
        };
        let created = now_ms();
        if let Err(e) = ctx
            .store
            .gate_baseline_put(
                &key.key(),
                &project,
                ctx.run_id,
                &key.slot,
                req.base_tree,
                &command,
                req.timeout_secs,
                req.env,
                passed,
                &detail,
                created,
                created.saturating_add(GATE_CACHE_TTL_MS),
            )
            .await
        {
            tracing::warn!(check = %req.name, error = %e, "could not store a baseline cache entry");
        }
    }
    Ok((verdict, false))
}

/// Whether main passes a few of the test files that failed in `out`, which is how the check ended on `commit`
/// (see [`again::some`]). If it does not, or there are none, nothing is known yet: another of them may be the change's.
async fn passes_some(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    out: &ToolOutput,
    commit: &str,
) -> Result<bool, AttemptOutcome> {
    let files = again::some(ctx, req.command, out, commit).await;
    // What main does not have says nothing of main.
    let files = again::on(ctx, req.command, &files, req.base_commit).await.unwrap_or_default();
    if files.is_empty() {
        return Ok(false);
    }
    // The whole check may follow, in a checkout where nothing ran before.
    let (dir, exec_prefix) = (format!("{}s", req.dir), format!("{}s", req.exec_prefix));
    let some = BaselineCheck { dir: &dir, exec_prefix: &exec_prefix, ..*req };
    let ran = run_on_tree(ctx, exec, &some, &files).await;
    let _ = super::settle::enqueue_dir_clean(ctx, req.worker, &dir).await;
    let passed = matches!(ran?, OnTree::Ran(out) if matches!(attempt::judge(&out), Ran::Passed));
    tracing::info!(check = %req.name, base = %repo::short_commit(req.base_commit), passed, files = files.len(), "main was asked for a few of the test files that failed");
    Ok(passed)
}

/// What became of a command run on a commit of its own.
pub(super) enum OnTree {
    Ran(ToolOutput),
    /// The commit's files could not be laid out and proven, so the command did not run.
    Unavailable(String),
}

/// Runs the check's command on `req.base_commit` in a fresh checkout that is proven to be exactly
/// that commit's files, for the test files `only` if there are any. The caller has the checkout cleaned up.
pub(super) async fn run_on_tree(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    only: &[String],
) -> Result<OnTree, AttemptOutcome> {
    if crate::run::run_paused(ctx).await {
        return Err(AttemptOutcome::Paused);
    }
    let call = |step: &str, tool: &str, input: Value, cwd: Option<&str>, timeout: Duration| ExecCall {
        worker: req.worker.to_owned(),
        id: format!("{}.{step}", req.exec_prefix),
        tool: tool.into(),
        input,
        cwd: cwd.map(str::to_owned),
        timeout,
    };
    // 1. Materialize the commit in a fresh checkout and prove it is exactly its tree and clean.
    let out = exec
        .exec(
            call(
                "checkout",
                "repo",
                repo::checkout_commit_input(&ctx.settings.project, req.dir, req.base_commit),
                None,
                REPO_TIMEOUT,
            ),
            &ctx.shutdown,
        )
        .await
        .map_err(attempt::map_call_error)?;
    let answer = match repo::repo_answer("checkout_commit", &out) {
        Ok(v) => v,
        Err(why) => {
            return Ok(OnTree::Unavailable(format!("the baseline checkout failed: {why}")));
        }
    };
    if !attempt::checkout_matches(&answer, req.base_commit, req.base_tree) {
        return Ok(OnTree::Unavailable(format!("the checkout is not the commit's verified tree: {answer}")));
    }
    let verify_step = format!("verify{}", repo::env_suffix(req.env_tag));
    let out = exec
        .exec(
            call(
                &verify_step,
                "repo",
                repo::verify_checkout_input(req.dir, req.base_commit, req.base_tree),
                None,
                REPO_TIMEOUT,
            ),
            &ctx.shutdown,
        )
        .await
        .map_err(attempt::map_call_error)?;
    let answer = match repo::repo_answer("verify_checkout", &out) {
        Ok(v) => v,
        Err(why) => {
            return Ok(OnTree::Unavailable(format!("the baseline verify failed: {why}")));
        }
    };
    if !attempt::checkout_matches(&answer, req.base_commit, req.base_tree) {
        return Ok(OnTree::Unavailable(format!("the checkout is not the commit's verified tree: {answer}")));
    }
    // 2. Run the exact check command under the same environment identity.
    let command = again::told(req.command, only);
    let (ask, secs_dur) = attempt::shell(&command, req.timeout_secs);
    let step_id = format!("run-{}", repo::fingerprint(&command));
    let out: ToolOutput = exec
        .exec(call(&step_id, "shell", ask, Some(req.dir), secs_dur), &ctx.shutdown)
        .await
        .map_err(attempt::map_call_error)?;
    Ok(OnTree::Ran(out))
}

/// The directory of a baseline checkout for one attempt/check. Unique per attempt and check so
/// a retry never reuses an unverified directory. The unique part is that of `own`, the attempt's
/// or batch's stored directory: after a restart the same calls name the same directory, and the
/// answers they had already are used.
#[must_use]
pub(super) fn baseline_dir(project: &str, entry_id: i64, attempt_no: u32, check_index: usize, own: &str) -> String {
    let unique = own.rsplit('.').next().unwrap_or(own);
    format!("gate-baselines/{project}/{entry_id}.{attempt_no}.{check_index}.{unique}")
}
