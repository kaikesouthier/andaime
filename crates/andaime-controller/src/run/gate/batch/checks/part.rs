//! A part of a check that runs before all of it, or in its place: what failed for the group that a batch is a part
//! of, or else what failed lately.

use super::super::again::Tried;
use super::super::outcome::BatchOutcome;
use super::super::site::Site;
use super::{Progress, Step};
use crate::run::gate::attempt::{Ran, judge, ms_since, set};
use crate::run::gate::parts::{self, Before, Runs};
use crate::run::gate::{again, lately};
use std::time::Instant;

/// What runs of a check before the rest of it.
enum First {
    /// This command.
    Runs(String),
    /// Nothing: none of the files that failed for the group is left.
    Gone,
    /// Nothing: all of the check runs at once.
    All,
}

impl Tried {
    /// Whether it failed, and not by chance or with everybody's work.
    fn at_fault(&self) -> bool {
        self.through.is_none() && !self.everybodys && matches!(judge(&self.out), Ran::Failed(_))
    }

    /// Whether what ran holds nobody up.
    fn is_fine(&self) -> bool {
        self.through.is_some() || matches!(judge(&self.out), Ran::Passed)
    }
}

impl Site<'_> {
    /// Of a part of a group that failed only what failed there, if anything of that is left in it. Else what failed
    /// for others lately first: if the batch is at fault there, the rest need not run. That main fails it too says
    /// nothing of the rest.
    async fn first(&self, step: &Step<'_>) -> First {
        let (ctx, check, commit) = (self.batch.ctx, step.check, &self.on.commit);
        let command = match step.runs {
            Runs::Only(files) => match again::on(ctx, &check.command, files, commit).await {
                Some(there) if there.is_empty() => return First::Gone,
                there => there.map(|there| again::told(&check.command, &there)),
            },
            _ if check.long() && !lately::passed(ctx, &self.batch.entries, &check.name).await => {
                lately::first(ctx, check, commit).await
            }
            _ => None,
        };
        command.map_or(First::All, First::Runs)
    }

    /// Runs what runs first of `step`, which began at `started`. `Some`: that answers all of the check, with what is
    /// to be said beside it.
    pub(super) async fn part(
        &self,
        step: &Step<'_>,
        started: Instant,
        progress: &mut Progress,
    ) -> Result<Option<String>, BatchOutcome> {
        let command = match self.first(step).await {
            First::Runs(command) => command,
            First::Gone => return Ok(Some(String::new())),
            First::All => return Ok(None),
        };
        // Its number in exec ids is one after those of the checks and the done-test.
        let index = self.batch.ctx.settings.checks.len().saturating_add(1).saturating_add(step.index);
        let tried = self.ran(step, index, &command).await?;
        let only = matches!(step.runs, Runs::Only(_));
        if only && tried.is_fine() {
            return Ok(Some(tried.through.unwrap_or(tried.note)));
        }
        if let Ran::Failed(log) = judge(&tried.out)
            && tried.at_fault()
        {
            let why = self.part_blamed(step, progress, &tried, (&log, ms_since(started))).await?;
            return Ok(Some(why).filter(|why| only && !why.is_empty()));
        }
        Ok(None)
    }

    /// Shows that the part failed, and finds out who is to blame ([`Site::blame`]). If that is not the batch, the
    /// check goes on.
    async fn part_blamed(
        &self,
        step: &Step<'_>,
        progress: &mut Progress,
        tried: &Tried,
        (log, took): (&str, u64),
    ) -> Result<String, BatchOutcome> {
        let (store, batch) = (&self.batch.ctx.store, self.batch.row.id);
        set(&mut progress.checks, step.index, "fail", log.to_owned(), false, Some(took));
        let _ = store.gate_batch_checks(batch, &progress.checks).await;
        match self.blame(&self.fault(step, tried, log, true)).await {
            Ok(why) => {
                set(&mut progress.checks, step.index, "running", String::new(), false, None);
                self.batch.keep_checks(&progress.checks).await?;
                Ok(why)
            }
            Err(outcome) => {
                progress.timings.checks_ms = progress.timings.checks_ms.saturating_add(took);
                let _ = store.gate_batch_timings(batch, &progress.timings).await;
                // Its own parts run the same.
                let only = matches!(step.runs, Runs::Only(_)) && self.batch.entries.len() > 1;
                let same = if let Before::But(rest) = &self.batch.before { Some(rest.clone()) } else { None };
                Err(parts::parted(outcome, same.filter(|_| only)))
            }
        }
    }

    /// What ran is all that has to run of `step`, and it passed. `note` is to be said beside that.
    pub(super) async fn passed_in_part(
        &self,
        step: &Step<'_>,
        progress: &mut Progress,
        note: &str,
        took: u64,
    ) -> Result<(), BatchOutcome> {
        progress.timings.checks_ms = progress.timings.checks_ms.saturating_add(took);
        // It says nothing of main, nor of the check, and nothing remembers it as a pass.
        progress.answered |= step.is_project_test;
        let detail = if note.is_empty() { parts::REST.to_owned() } else { format!("{}. {note}", parts::REST) };
        set(&mut progress.checks, step.index, "pass", detail, false, Some(took));
        tracing::info!(
            batch = self.batch.row.id, check = %step.job.name, duration_ms = took, worker = %self.batch.worker,
            "batch check: a part ran what failed for its group"
        );
        self.batch.metrics.record_check(false);
        self.show(progress).await
    }
}
