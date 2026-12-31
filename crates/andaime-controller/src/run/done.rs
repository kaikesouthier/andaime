//! A run's end: the rules in code that decide it, and what stops once it is done.
//!
//! - A task is **open** unless it is merged (a research task's notes end it merged) or replaced
//!   by a split ([`andaime_store::TaskState::is_open`]).
//! - The run is **done** when the project's done-test passed on the commit main is at and no
//!   task is open. The merge gate decides it: it records the done-test's verdict with the commit
//!   it ran on, and when main is there with nothing open, the run is done
//!   ([`super::gate::Gate::settle`]). A project without a done-test is finished by the overseer's
//!   `finish_run`, which is refused while a task is open.
//! - [`declare`] ends the run: the store sets it done in the same transaction that checks no
//!   task is open, records one "Run done" event, and the run's own stop fires, so its loops
//!   (dispatcher, plan master, overseer, watchdogs, gate, balance checks) end and no session
//!   starts or makes another provider call. The panel's actions that would start work answer
//!   409 ([`RUN_DONE`]); pause and stop still work. A done run stays its project's current run:
//!   a restart starts nothing.

use super::{RunCtx, RunEvent};
use andaime_store::{Level, NewEvent, RunEnd, StoreError};

/// What every refusal after the end says.
pub const RUN_DONE: &str = "the run is done";

/// How a run ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finish {
    /// Main's commit.
    pub commit: Option<String>,
    /// Why it is done, short: `17 tests passed`, or the overseer's summary.
    pub summary: String,
    /// The "Run done" event's detail.
    pub detail: String,
}

/// Whether the run is done. A store that cannot be read says no: the caller's own store calls
/// fail next.
pub async fn is_done(ctx: &RunCtx) -> bool {
    match ctx.store.run_by_id(ctx.run_id).await {
        Ok(run) => run.is_some_and(|r| r.is_done()),
        Err(e) => {
            tracing::warn!(error = %e, "could not read whether the run is done");
            false
        }
    }
}

/// Ends the run as done if no task is open (see the module's docs). Only the first call that
/// finds nothing open does it; later ones answer [`RunEnd::AlreadyDone`].
///
/// # Errors
/// The store failed.
pub async fn declare(ctx: &RunCtx, finish: Finish) -> Result<RunEnd, StoreError> {
    let end = ctx.store.finish_run(ctx.run_id, finish.commit.as_deref(), &finish.summary).await?;
    if let RunEnd::Done(run) = &end {
        if let Err(e) = super::desk::close_cards_after_done(&ctx.store, run.id).await {
            tracing::warn!(error = %e, "could not close the desk cards of the done run");
        }
        let commit = finish.commit.as_deref().map_or("none", short);
        tracing::info!(
            run = run.id,
            project = %run.project,
            %commit,
            summary = %finish.summary,
            "the run is done: nothing more starts"
        );
        let event = NewEvent {
            level: Level::Info,
            kind: "run",
            subject: run.project.clone(),
            title: "Run done".into(),
            detail: finish.detail,
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record the run's end");
        }
        ctx.emit(RunEvent::Run);
        // The run's own stop: every loop ends and every session stops.
        ctx.shutdown.cancel();
    }
    Ok(end)
}

/// A commit's short form, as `git log --oneline` shows it.
#[must_use]
pub fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}
