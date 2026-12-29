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

mod cleanup;
mod main_check;

pub(in crate::run) use cleanup::all_cleanup_queues;
pub(crate) use cleanup::enqueue_dir_clean;
pub(super) use cleanup::{DirClean, dirs_cleaned};
pub(super) use main_check::current_check_dir_for;

use super::attempt::describe;
use super::{Gate, GateError, HOLD_AFTER};
use crate::git::MAIN;
use crate::run::CacheMode;
use crate::run::done::{Finish, declare, short};
use crate::run::prove;
use andaime_store::{Level, NewEvent, RunEnd};
use main_check::{MainCheck, check_key, check_main};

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

fn tests_passed(n: u32) -> String {
    if n == 1 { "1 test passed".into() } else { format!("{n} tests passed") }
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

async fn run_event(gate: &Gate, level: Level, title: &str, detail: String) {
    let project = gate.project().to_owned();
    let event = NewEvent { level, kind: "run", subject: project, title: title.into(), detail, link: "overview" };
    if let Err(e) = gate.ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "could not record a run event");
    }
}

#[cfg(test)]
#[path = "settle_tests.rs"]
mod tests;
