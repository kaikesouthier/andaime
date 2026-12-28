//! Settling the run when the merge gate's queue is empty, by the rules in [`crate::run::done`]:
//!
//! - Only when no gate entry is open, no attempt is active and no attempt task is running.
//! - A task is open, or the run has no task yet (it is not planned): there is nothing to settle.
//! - No done-test is configured: the overseer is told, once per main commit, to end the run with
//!   `finish_run` or to ask for a re-plan.
//! - Main's verdict is the project done-test's on the commit main is at, which the gate records
//!   with the merge that moved main there. Passed: the run is done. Failed: the overseer is told
//!   at once, with the counts or the first failing line, so it re-plans.
//! - Unknown (after a restart, or after a merge whose done-test could not run): the done-test
//!   runs once on main in its own checkout (`gate-main/<project>/<run>.<round>.<ulid>`), as the
//!   gate runs it, and then the verdict decides. Its exec ids are
//!   `settle.<run>.<commit>.<round>.<step>`, with the first 12 digits of main's commit; the round,
//!   its worker, branch and checkout directory are stored before they are used, so a restart asks
//!   for the same execs and the worker's journal answers those that ran. A legacy stored check
//!   without a directory bumps its round and uses a fresh `gate-main` directory and branch (never
//!   replaying old `gate/<project>` payloads). A failure that is not the done-test's starts a new
//!   round after a pause.
//!
//! The final “declare done” decision re-acquires the run's landing lock, re-reads pause, main,
//! open entries/attempts and the verdict for that exact commit.

use super::attempt::{describe, shell, text, verdict};
use super::env;
use super::{ExecCall, Gate, GateError, HOLD_AFTER, counts};
use crate::git::MAIN;
use crate::run::done::{Finish, declare, short};
use crate::run::prove;
use crate::run::repo::{
    self, DONE_TEST_TIMEOUT_SECS, REPO_TIMEOUT, first_line, merge_input, new_ulid, project_test_step, settle_dir,
    settle_exec_prefix,
};
use crate::run::{CacheMode, RunCtx};
use andaime_store::{EnvIdentity, Level, MainTest, NewEvent, RunEnd};
use serde::{Deserialize, Serialize};

/// What settling did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settle {
    /// Nothing to do now: a task is open, or the overseer was told why the run goes on.
    Idle,
    /// The run is done.
    Done,
    /// Main cannot be checked now; try again later.
    Wait(String),
    /// The controller is stopping; the check is asked for again after the restart.
    Stopped,
}

/// Where the check of main stands, kept in `meta` while it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct MainCheck {
    commit: String,
    round: u32,
    worker: Option<String>,
    /// The branch the round's checkout pushes, named before it is asked for.
    branch: Option<String>,
    /// The `gate-main` checkout of the round; `None` in a legacy record.
    dir: Option<String>,
}

/// One checkout queued for guarded cleanup after the settle check that used it is replaced or
/// the run ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::run) struct DirClean {
    pub worker: String,
    pub dir: String,
    pub at: i64,
}

fn cleanup_key(run_id: i64) -> String {
    format!("gate.dir_clean.{run_id}")
}

const CLEANUP_PREFIX: &str = "gate.dir_clean.";

/// Every run's queued settle-directory cleanup, so a scheduler drains the queues of older or
/// stopped runs as well as its own (their checkout directories would otherwise leak).
pub(in crate::run) async fn all_cleanup_queues(ctx: &RunCtx) -> Result<Vec<(i64, Vec<DirClean>)>, GateError> {
    let mut out = Vec::new();
    for (key, text) in ctx.store.meta_with_prefix(CLEANUP_PREFIX).await? {
        let Some(run_id) = key.strip_prefix(CLEANUP_PREFIX).and_then(|id| id.parse::<i64>().ok()) else {
            continue;
        };
        out.push((run_id, serde_json::from_str(&text).unwrap_or_default()));
    }
    Ok(out)
}

/// Changes a run's cleanup queue in one step: the lander, preflight and the scheduler write to it
/// at the same time.
async fn edit_cleanup_queue(
    ctx: &RunCtx,
    run_id: i64,
    edit: impl FnOnce(&mut Vec<DirClean>) + Send + 'static,
) -> Result<(), GateError> {
    let edit = move |old: Option<String>| {
        let mut queue: Vec<DirClean> = old.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        edit(&mut queue);
        serde_json::to_string(&queue).ok()
    };
    Ok(ctx.store.edit_meta(&cleanup_key(run_id), edit).await?)
}

/// Takes checkouts that need no cleanup any more off a run's queue.
pub(super) async fn dirs_cleaned(ctx: &RunCtx, run_id: i64, done: Vec<DirClean>) -> Result<(), GateError> {
    if done.is_empty() {
        return Ok(());
    }
    edit_cleanup_queue(ctx, run_id, move |queue| queue.retain(|item| !done.contains(item))).await
}

pub(crate) async fn enqueue_dir_clean(ctx: &RunCtx, worker: &str, dir: &str) -> Result<(), GateError> {
    if worker.is_empty() || dir.is_empty() {
        return Ok(());
    }
    let item = DirClean { worker: worker.to_owned(), dir: dir.to_owned(), at: andaime_store::now_ms() };
    edit_cleanup_queue(ctx, ctx.run_id, move |queue| {
        if !queue.iter().any(|q| q.worker == item.worker && q.dir == item.dir) {
            queue.push(item);
        }
    })
    .await
}

/// The `gate-main` checkout a run's stored main check would resume in, if any.
pub(super) async fn current_check_dir_for(ctx: &RunCtx, run_id: i64) -> Result<Option<String>, GateError> {
    let Some(text) = ctx.store.meta(&check_key(run_id)).await? else { return Ok(None) };
    if let Ok(check) = serde_json::from_str::<MainCheck>(&text) {
        return Ok(check.dir);
    }
    Ok(serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("dir").and_then(|d| d.as_str()).map(str::to_owned)))
}

fn check_key(run_id: i64) -> String {
    format!("main_check.{run_id}")
}

fn tests_passed(n: u32) -> String {
    if n == 1 { "1 test passed".into() } else { format!("{n} tests passed") }
}

/// Reconciles a stored check with the current main: a different commit starts fresh (round 0);
/// a legacy record for the same commit without a `dir` bumps its round, worker and branch so new
/// exec ids and a fresh `gate-main` directory are used. Returns the check to continue with and
/// an old (worker, dir) to queue for cleanup, if any.
fn prepare_check(stored: Option<MainCheck>, main: &str) -> (MainCheck, Option<(String, String)>) {
    match stored {
        Some(mut check) if check.commit == main => {
            if check.dir.is_none() {
                check.round = check.round.saturating_add(1);
                check.worker = None;
                check.branch = None;
                check.dir = None;
            }
            (check, None)
        }
        Some(old) => {
            let cleanup = old.worker.zip(old.dir);
            (MainCheck { commit: main.to_owned(), ..MainCheck::default() }, cleanup)
        }
        None => (MainCheck { commit: main.to_owned(), ..MainCheck::default() }, None),
    }
}

/// Settles the run while the queue is empty (see the module's docs).
pub(super) async fn settle(gate: &mut Gate) -> Result<Settle, GateError> {
    let run_id = gate.ctx.run_id;
    let Some(run) = gate.ctx.store.run_by_id(run_id).await? else { return Ok(Settle::Idle) };
    if run.is_done() {
        return Ok(Settle::Done);
    }
    // A paused run settles nothing: it may not run the done-test nor end the run.
    if run.paused {
        return Ok(Settle::Idle);
    }
    // A racing entry or active attempt can never be overtaken by a settle.
    if !gate.ctx.store.gate_open_entries(run_id).await?.is_empty()
        || !gate.ctx.store.active_gate_attempts(run_id).await?.is_empty()
    {
        return Ok(Settle::Idle);
    }
    let tally = gate.ctx.store.task_tally(run_id).await?;
    let steered = prove::steers(&gate.ctx).await;
    if !tally.open.is_empty() || (tally.total == 0 && !steered) {
        gate.told = None;
        return Ok(Settle::Idle);
    }
    let main = match gate.ctx.repos.rev(gate.project(), MAIN).await {
        Ok(main) => main,
        // A project without a repository has no commit on main.
        Err(crate::git::GitError::NoRepo(_)) => None,
        Err(e) => return Err(e.into()),
    };
    if steered {
        let Some(main) = main.as_deref() else { return Ok(Settle::Idle) };
        // What does not work asks for its work itself.
        if !matches!(prove::all_work(&gate.ctx, main).await?, Some(Ok(_)))
            || !prove::is_through(&gate.ctx, &gate.exec, main).await?
        {
            return Ok(Settle::Idle);
        }
        if gate.project_test().is_none() {
            return done(gate, main, None).await;
        }
    }
    let Some(cmd) = gate.project_test().map(str::to_owned) else {
        let at = main.as_deref().map_or_else(|| "has no commit".to_owned(), |m| format!("is at {}", short(m)));
        let reason = format!(
            "Every task of the run is closed ({} in all) and main {at}. The project has no done-test, so the \
             run ends only when you call `finish_run` with a summary of what was built. If the goal is not met \
             yet, ask for a re-plan instead.",
            tally.total
        );
        let title = "Every task is closed: the overseer decides whether the run is done";
        tell(gate, main.as_deref().unwrap_or_default(), Level::Note, title, reason).await;
        return Ok(Settle::Idle);
    };
    let Some(main) = main else {
        let reason = "Every task of the run is closed, but main has no commit, so the done-test cannot run on \
                      it. Ask for a re-plan of the work that is missing."
            .to_owned();
        tell(gate, "", Level::Warn, "Every task is closed but main has no commit", reason).await;
        return Ok(Settle::Idle);
    };
    let cache_mode = gate.ctx.settings.gate.cache == CacheMode::Run;
    let stored = gate.ctx.store.main_test(run_id).await?.filter(|t| t.commit == main);
    let test = if let Some(test) = stored.as_ref().filter(|_| !cache_mode) {
        // Cache off: the commit-only fast path, with no worker call (today's behavior).
        test.clone()
    } else {
        match check_main(gate, &main, &cmd, stored.as_ref()).await {
            Ok((test, reused)) => {
                gate.settle_failures = 0;
                if reused {
                    tracing::info!(
                        commit = %short(&main), passed = test.passed,
                        "main's done-test was reused with the same environment"
                    );
                } else {
                    gate.ctx.store.record_main_test(run_id, &test).await?;
                    tracing::info!(commit = %short(&main), passed = test.passed, "the done-test ran on main");
                }
                test
            }
            Err(GateError::Stopped) => return Ok(Settle::Stopped),
            Err(GateError::Paused) => return Ok(Settle::Idle),
            Err(e @ GateError::NoWorker) => return Ok(Settle::Wait(e.to_string())),
            Err(e) => return Ok(check_broken(gate, &main, &e).await),
        }
    };
    if test.passed {
        return done(gate, &main, Some(&cmd)).await;
    }
    let reason = format!(
        "Every task of the run is merged, but the done-test `{cmd}` fails on main at {}: {}. Re-plan the work \
         that is missing.",
        short(&main),
        test.detail
    );
    tell(gate, &main, Level::Warn, "Every task is merged but the done-test fails on main", reason).await;
    Ok(Settle::Idle)
}

/// The run is done on `main`, unless a task was added meanwhile or main moved / the run paused
/// while deciding. Re-verifies everything under the landing lock and re-reads the verdict for
/// that exact commit before declaring. `cmd` is the project's done-test, if it has one.
async fn done(gate: &mut Gate, main: &str, cmd: Option<&str>) -> Result<Settle, GateError> {
    let run_id = gate.ctx.run_id;
    let _guard = gate.control.lock().await;
    if gate.ctx.store.run_by_id(run_id).await?.is_some_and(|r| r.paused) {
        return Ok(Settle::Idle);
    }
    let now_main = match gate.ctx.repos.rev(gate.project(), MAIN).await {
        Ok(main) => main,
        Err(crate::git::GitError::NoRepo(_)) => None,
        Err(e) => return Err(e.into()),
    };
    if now_main.as_deref() != Some(main) {
        return Ok(Settle::Idle);
    }
    if !gate.ctx.store.gate_open_entries(run_id).await?.is_empty()
        || !gate.ctx.store.active_gate_attempts(run_id).await?.is_empty()
    {
        return Ok(Settle::Idle);
    }
    let outcomes = match prove::all_work(&gate.ctx, main).await? {
        Some(Err(_)) => return Ok(Settle::Idle),
        Some(Ok(tally)) => Some(tally),
        None => None,
    };
    let (mut summary, mut detail) = (Vec::new(), Vec::new());
    if let Some(tally) = outcomes {
        summary.push(tally.to_string());
        detail.push(format!("On main at {}: {tally}.", short(main)));
    }
    if let Some(cmd) = cmd {
        let Some(verdict) = gate.ctx.store.main_test(run_id).await?.filter(|t| t.commit == main && t.passed) else {
            return Ok(Settle::Idle);
        };
        let counts = verdict.tests.map_or_else(|| "it exited 0".to_owned(), describe);
        summary.push(verdict.tests.map_or_else(|| "the done-test passed".to_owned(), |c| tests_passed(c.passed)));
        detail
            .push(format!("The done-test `{cmd}` passed on main at {} ({counts}), and no task is open.", short(main)));
    }
    let (summary, detail) = (summary.join(", "), detail.join(" "));
    let finish = Finish { commit: Some(main.to_owned()), summary, detail };
    let outcome = declare(&gate.ctx, finish).await?;
    let out = match outcome {
        RunEnd::Done(_) | RunEnd::AlreadyDone(_) => Settle::Done,
        RunEnd::Open(_) | RunEnd::Missing => Settle::Idle,
    };
    if out == Settle::Done {
        // The settle checkout is no longer needed once the run is done.
        if let Some(text) = gate.ctx.store.meta(&check_key(run_id)).await?
            && let Ok(check) = serde_json::from_str::<MainCheck>(&text)
            && let (Some(worker), Some(dir)) = (check.worker, check.dir)
        {
            let _ = enqueue_dir_clean(&gate.ctx, &worker, &dir).await;
        }
    }
    Ok(out)
}

/// Tells the overseer (the escalation the gate's holds use) and the owner (an event) why the
/// run cannot end by itself on `commit`, once per commit while nothing is open.
async fn tell(gate: &mut Gate, commit: &str, level: Level, title: &str, reason: String) {
    if gate.told.as_deref() == Some(commit) {
        return;
    }
    gate.told = Some(commit.to_owned());
    tracing::info!(commit = %short(commit), %reason, "nothing is open, but the run is not done: the overseer is told");
    run_event(gate, level, title, reason.clone()).await;
    gate.escalate("gate", reason);
}

/// A check of main that could not run: the owner hears of the first, and the overseer too
/// after [`HOLD_AFTER`] in a row; it is tried again after a pause.
async fn check_broken(gate: &mut Gate, main: &str, e: &GateError) -> Settle {
    gate.settle_failures = gate.settle_failures.saturating_add(1);
    let why = e.to_string();
    tracing::warn!(commit = %short(main), failures = gate.settle_failures, error = %why, "the done-test could not run on main");
    if gate.settle_failures == 1 || gate.settle_failures == HOLD_AFTER {
        run_event(gate, Level::Warn, "The done-test could not run on main", why.clone()).await;
    }
    if gate.settle_failures == HOLD_AFTER {
        let reason = format!(
            "Every task of the run is closed, but the done-test could not run on main at {} {HOLD_AFTER} times \
             in a row; the last time: {why}",
            short(main)
        );
        gate.escalate("gate", reason);
    }
    Settle::Wait(why)
}

/// Runs the project's done-test on `main`: one round on one worker in its own `gate-main`
/// checkout, stored before its execs are asked for. A failure that is not the done-test's makes
/// the next try a new round. With the cache on, `known` is reused only after the checkout and
/// toolchain probe prove the same environment digest; the bool says whether it was reused.
async fn check_main(
    gate: &mut Gate,
    main: &str,
    cmd: &str,
    known: Option<&MainTest>,
) -> Result<(MainTest, bool), GateError> {
    let run_id = gate.ctx.run_id;
    let project = gate.project().to_owned();
    let key = check_key(run_id);
    let stored = match gate.ctx.store.meta(&key).await? {
        Some(text) => serde_json::from_str::<MainCheck>(&text).ok(),
        None => None,
    };
    let (mut check, old_clean) = prepare_check(stored, main);
    if let Some((worker, dir)) = old_clean {
        enqueue_dir_clean(&gate.ctx, &worker, &dir).await?;
    }
    let mut online: Vec<String> =
        gate.exec.workers().into_iter().filter(|w| !gate.ctx.settings.exclude_workers.contains(w)).collect();
    online.sort();
    let mut changed = false;
    let worker = if let Some(w) = check.worker.clone().filter(|w| online.contains(w)) {
        w
    } else {
        let pick = gate
            .last_worker
            .clone()
            .filter(|w| online.contains(w))
            .or_else(|| online.first().cloned())
            .ok_or(GateError::NoWorker)?;
        if check.worker.is_some() {
            // Execs belong to the worker they were sent to: another worker is a new round.
            if let (Some(old_worker), Some(old_dir)) = (check.worker.clone(), check.dir.clone()) {
                enqueue_dir_clean(&gate.ctx, &old_worker, &old_dir).await?;
            }
            check.round = check.round.saturating_add(1);
            check.branch = None;
            check.dir = None;
        }
        check.worker = Some(pick.clone());
        gate.last_worker = Some(pick.clone());
        changed = true;
        pick
    };
    if check.branch.is_none() {
        check.branch = Some(format!("gate/main.{}.{}.{}", run_id, check.round, new_ulid()));
        changed = true;
    }
    if check.dir.is_none() {
        check.dir = Some(settle_dir(&project, run_id, check.round, &new_ulid()));
        changed = true;
    }
    if changed {
        store_check(gate, &key, &check).await?;
    }
    let result = run_check(gate, &worker, &check, cmd, known).await;
    if let Err(e) = &result
        && !matches!(e, GateError::Stopped | GateError::NoWorker | GateError::Paused)
    {
        if let (Some(old_worker), Some(old_dir)) = (check.worker.clone(), check.dir.clone()) {
            let _ = enqueue_dir_clean(&gate.ctx, &old_worker, &old_dir).await;
        }
        check.round = check.round.saturating_add(1);
        check.worker = None;
        check.branch = None;
        check.dir = None;
        store_check(gate, &key, &check).await?;
    }
    result
}

async fn store_check(gate: &Gate, key: &str, check: &MainCheck) -> Result<(), GateError> {
    let text = serde_json::to_string(check).map_err(|e| GateError::Worker(format!("the check of main: {e}")))?;
    Ok(gate.ctx.store.set_meta(key, &text).await?)
}

/// One round of the check: a clean tree of main in the round's own `gate-main` checkout, then
/// the done-test. With the cache on, the environment is probed and `known` is reused only when
/// its recorded `MainTest.env` matches the complete environment digest.
async fn run_check(
    gate: &Gate,
    worker: &str,
    check: &MainCheck,
    cmd: &str,
    known: Option<&MainTest>,
) -> Result<(MainTest, bool), GateError> {
    let project = gate.project().to_owned();
    let dir =
        check.dir.clone().ok_or_else(|| GateError::Worker("the check of main has no checkout directory".into()))?;
    let main = check.commit.as_str();
    let prefix = settle_exec_prefix(gate.ctx.run_id, main, check.round);
    let call = |step: &str, tool: &str, input, cwd: Option<&str>, timeout| ExecCall {
        worker: worker.to_owned(),
        id: format!("{prefix}.{step}"),
        tool: tool.into(),
        input,
        cwd: cwd.map(str::to_owned),
        timeout,
    };
    let branch = check.branch.clone().unwrap_or_default();
    let info = gate.exec.worker_info(worker);
    let base_env = info.as_ref().map_or_else(EnvIdentity::default, |w| env::env_from_worker(&project, w));
    let base_env_tag = base_env.tag();
    // Main merged into itself: the repo tool's clean checkout of main, changing nothing. The
    // checkout exec id carries the base env tag so a rebooted worker cannot replay an old checkout
    // proof after the controller persisted this round.
    let checkout_step = format!("checkout{}", repo::env_suffix(&base_env_tag));
    let input = merge_input(&project, &dir, MAIN, MAIN, &branch, "Check main");
    let merged = gate.repo(call(&checkout_step, "repo", input, None, REPO_TIMEOUT)).await;
    delete_main_branches(gate).await;
    let merged = merged?;
    let (base, head) = (text(&merged, "base"), text(&merged, "commit"));
    if merged.get("merged").and_then(serde_json::Value::as_bool) != Some(true)
        || base.as_deref() != Some(main)
        || head.as_deref() != Some(main)
    {
        return Err(GateError::Worker(format!("the checkout of main at {main} answered {merged}")));
    }
    // A pause recorded while the checkout ran stops the round before any probe or done-test.
    if crate::run::run_paused(&gate.ctx).await {
        return Err(GateError::Paused);
    }
    let mut env = base_env;
    let cache_requested =
        gate.ctx.settings.gate.cache == CacheMode::Run && info.as_ref().is_some_and(|w| w.verify_checkout);
    if cache_requested
        && let Some(probe) = gate.ctx.settings.gate.toolchain_probe.as_deref().map(str::trim).filter(|p| !p.is_empty())
    {
        let step = env::probe_step(probe);
        let (ask, secs) = shell(probe, env::PROBE_TIMEOUT_SECS);
        let probed = match gate.run(call(&step, "shell", ask, Some(&dir), secs)).await {
            Ok(out) => Some(out),
            Err(GateError::Stopped) => return Err(GateError::Stopped),
            Err(GateError::Paused) => return Err(GateError::Paused),
            Err(e @ GateError::WorkerGone(_)) => return Err(e),
            Err(e) => {
                tracing::warn!(commit = %short(main), error = %e, "the toolchain probe failed; the cache is off for this settle");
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
    let verdict_env = if cache_on { env.digest() } else { String::new() };
    if cache_requested
        && cache_on
        && let Some(known) = known
        && known.commit == main
        && known.env == verdict_env
    {
        return Ok((known.clone(), true));
    }
    if crate::run::run_paused(&gate.ctx).await {
        return Err(GateError::Paused);
    }
    let (ask, secs) = shell(cmd, DONE_TEST_TIMEOUT_SECS);
    let step = project_test_step(cmd, &env.tag());
    let out = gate.run(call(&step, "shell", ask, Some(&dir), secs)).await?;
    let found = counts::parse(&out.content);
    let test = verdict(main, &verdict_env, &out, found).ok_or_else(|| {
        GateError::Worker(format!("the done-test could not run on main: {}", first_line(&out.content)))
    })?;
    Ok((test, false))
}

/// The branches the checks of main pushed.
async fn delete_main_branches(gate: &Gate) {
    let prefix = format!("gate/main.{}.", gate.ctx.run_id);
    if let Err(e) = gate.ctx.repos.delete_branches(gate.project(), &prefix).await {
        tracing::warn!(%prefix, error = %e, "could not delete the branches of the check of main");
    }
}

async fn run_event(gate: &Gate, level: Level, title: &str, detail: String) {
    let project = gate.project().to_owned();
    let event = NewEvent { level, kind: "run", subject: project, title: title.into(), detail, link: "overview" };
    if let Err(e) = gate.ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "could not record a run event");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_read_as_a_sentence() {
        assert_eq!(tests_passed(1), "1 test passed");
        assert_eq!(tests_passed(17), "17 tests passed");
    }

    #[test]
    fn the_check_of_main_reads_what_an_older_build_stored() {
        let check: MainCheck = serde_json::from_str(r#"{"commit": "abc", "round": 2}"#).unwrap();
        assert_eq!(
            (check.commit.as_str(), check.round, check.worker, check.branch, check.dir),
            ("abc", 2, None, None, None)
        );
    }

    #[test]
    fn a_legacy_check_without_a_dir_bumps_its_round_and_uses_a_fresh_checkout() {
        let legacy = MainCheck {
            commit: "abc".into(),
            round: 2,
            worker: Some("w-01".into()),
            branch: Some("gate/main.1.2.old".into()),
            dir: None,
        };
        let (check, cleanup) = prepare_check(Some(legacy), "abc");
        assert_eq!(check.round, 3, "a new round, never reusing the legacy exec ids");
        assert_eq!((check.worker, check.branch, check.dir), (None, None, None));
        assert!(cleanup.is_none());
        let with_dir = MainCheck {
            commit: "abc".into(),
            round: 3,
            worker: Some("w-01".into()),
            branch: Some("gate/main.1.3.x".into()),
            dir: Some("gate-main/demo/1.3.x".into()),
        };
        let (kept, cleanup) = prepare_check(Some(with_dir.clone()), "abc");
        assert_eq!(kept, with_dir, "a current check is kept as it was");
        assert!(cleanup.is_none());
        let (fresh, cleanup) = prepare_check(Some(with_dir), "def");
        assert_eq!((fresh.commit.as_str(), fresh.round, fresh.dir.is_none()), ("def", 0, true));
        assert_eq!(cleanup, Some(("w-01".to_owned(), "gate-main/demo/1.3.x".to_owned())));
    }
}
