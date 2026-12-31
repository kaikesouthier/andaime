//! Folders on the workers that no attempt needs any more.

mod ended;
mod settled;

use super::GateScheduler;
use crate::run::gate::{CleanOutcome, GateError};
use crate::run::repo;
use andaime_store::now_ms;
use ended::Ended;
use std::collections::HashSet;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How old a directory must be for the worker's guarded `clean_gate` to remove it.
const DIR_CLEAN_MIN_AGE_SECS: u32 = 60;
/// How old the legacy `gate/<project>` checkout must be before cleanup.
const LEGACY_CLEAN_MIN_AGE_SECS: u32 = 300;

/// How long a directory whose cleanup failed or was busy waits before retrying, so it cannot
/// keep the cleanup page full for other attempts.
const CLEANUP_RETRY: Duration = Duration::from_secs(300);
/// How many terminal rows one scheduled cleanup pass visits.
const CLEANUP_PAGE: u32 = 8;
/// The most terminal rows one final cleanup pass visits per page and pages it may take.
const FINAL_CLEANUP_PAGE: u32 = 64;
const FINAL_CLEANUP_PAGES: u32 = 8;
/// The most time the final cleanup after a run settles may take.
const FINAL_CLEANUP_LIMIT: Duration = Duration::from_secs(15);

/// One pass over the folders nobody needs any more.
struct Sweep<'a> {
    cancel: &'a CancellationToken,
    /// The final pass (after `Settle::Done`) drains what is left, bypassing the grace: every attempt is
    /// terminal and the run is done, so no further call can use those checkouts.
    last: bool,
    grace_ms: i64,
    /// Only what ended before this is cleaned.
    cutoff: i64,
    /// How old a folder has to be, in seconds.
    min_age: u32,
    /// How many rows a page has.
    limit: u32,
    /// The workers of the gate, as they were for the last page.
    eligible: Vec<String>,
    /// The final pass visits each row at most once: failed or skipped ids are excluded from
    /// later pages so the oldest failing rows cannot fill every page and starve later rows.
    excluded: HashSet<i64>,
}

impl<'a> Sweep<'a> {
    fn new(grace: Duration, cancel: &'a CancellationToken, last: bool) -> Self {
        let grace_ms = i64::try_from(grace.as_millis()).unwrap_or(i64::MAX);
        Self {
            cancel,
            last,
            grace_ms,
            cutoff: if last { i64::MAX } else { now_ms().saturating_sub(grace_ms) },
            min_age: if last { 0 } else { DIR_CLEAN_MIN_AGE_SECS },
            limit: if last { FINAL_CLEANUP_PAGE } else { CLEANUP_PAGE },
            eligible: Vec::new(),
            excluded: HashSet::new(),
        }
    }

    /// Whether a scheduled pass is to end now. The final one has a limit of its own.
    fn cancelled(&self) -> bool {
        !self.last && self.cancel.is_cancelled()
    }

    /// Leaves a row whose worker cannot be asked: the final pass does not come back to it.
    fn pass_over(&mut self, id: i64) {
        if self.last {
            self.excluded.insert(id);
        }
    }
}

/// What came of the folders of one row.
enum Cleaned {
    All,
    /// Not now: the worker cannot, or something went wrong.
    Later,
    /// The controller stops.
    Stopped,
}

impl GateScheduler {
    /// Cleans terminal attempt/audit directories of the project (across runs) and the settle
    /// checkout queue. The scheduled pass honours the grace and visits one page of rows on
    /// eligible, cleanup-capable workers; rows that fail or are busy are cooled down so they
    /// cannot fill the page. The final pass (after `Settle::Done`) drains what is left of this
    /// run and any older rows.
    pub(super) async fn cleanup_dirs(&mut self, cancel: &CancellationToken, final_pass: bool) -> Result<(), GateError> {
        let mut sweep = Sweep::new(self.dir_grace, cancel, final_pass);
        if self.clean_ended(Ended::Attempts, &mut sweep).await? {
            self.clean_settled(&sweep).await?;
        }
        Ok(())
    }

    /// Cleans terminal batch checkouts (across runs): only batches whose state is terminal
    /// (`merged`, `failed`, `superseded`) are ever listed, so an active batch's directory is
    /// never deleted by age (audit P0-11). The scheduled pass honours the grace; the final pass
    /// after `Settle::Done` drains the rest.
    pub(super) async fn cleanup_batch_dirs(
        &mut self,
        cancel: &CancellationToken,
        final_pass: bool,
    ) -> Result<(), GateError> {
        let mut sweep = Sweep::new(self.dir_grace, cancel, final_pass);
        self.clean_ended(Ended::Batches, &mut sweep).await?;
        Ok(())
    }

    /// Whether `worker` hosts the gate and is not known to be too old to clean.
    fn may_ask(&self, worker: &str, sweep: &Sweep<'_>) -> bool {
        !self.cleanup_unsupported.contains(worker) && sweep.eligible.iter().any(|w| w == worker)
    }

    /// Remembers that `worker` cannot clean, if it is there to say so. Returns whether it is.
    fn note_unsupported(&mut self, worker: &str) -> bool {
        let there = self.gate.cleanup_eligible().iter().any(|w| w == worker);
        if there {
            self.cleanup_unsupported.insert(worker.to_owned());
        }
        there
    }

    /// Has `worker` remove `dirs`, one after the other, as long as that goes well. `kind`: what they are, for the log.
    async fn clean_dirs(
        &mut self,
        worker: &str,
        dirs: &[String],
        min_age: u32,
        kind: &str,
        cancel: &CancellationToken,
    ) -> Cleaned {
        for dir in dirs {
            match self.gate.exec.clean_dir(worker, dir, min_age, cancel).await {
                Ok(CleanOutcome::Cleaned | CleanOutcome::Missing) => {}
                Ok(CleanOutcome::Refused(why)) => clean_refused(worker, dir, &why),
                Ok(CleanOutcome::Unsupported) => {
                    self.note_unsupported(worker);
                    return Cleaned::Later;
                }
                Err(GateError::Stopped) => return Cleaned::Stopped,
                Err(e) => {
                    tracing::debug!(worker = %worker, dir = %dir, error = %e, "could not clean a {kind} directory");
                    return Cleaned::Later;
                }
            }
        }
        Cleaned::All
    }

    pub(super) async fn cleanup_legacy_dirs(&mut self, cancel: &CancellationToken) -> Result<(), GateError> {
        let run_id = self.gate.ctx.run_id;
        if cancel.is_cancelled() || !self.gate.ctx.store.gate_open_entries(run_id).await?.is_empty() {
            return Ok(());
        }
        let project = self.gate.project().to_owned();
        let dir = repo::gate_dir(&project);
        for worker in self.gate.cleanup_eligible() {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let key = format!("gate.legacy_cleaned.{project}.{worker}");
            if self.gate.ctx.store.meta(&key).await?.as_deref() == Some("1") {
                continue;
            }
            if !self.gate.exec.supports_cleanup(&worker) {
                continue;
            }
            match self.gate.exec.clean_dir(&worker, &dir, LEGACY_CLEAN_MIN_AGE_SECS, cancel).await {
                Ok(CleanOutcome::Cleaned | CleanOutcome::Missing) => {
                    self.gate.ctx.store.set_meta(&key, "1").await?;
                }
                Ok(CleanOutcome::Refused(why)) => {
                    clean_refused(&worker, &dir, &why);
                    self.gate.ctx.store.set_meta(&key, "1").await?;
                }
                Ok(CleanOutcome::Unsupported) => {}
                Err(GateError::Stopped) => return Ok(()),
                Err(e) => {
                    tracing::debug!(worker = %worker, dir = %dir, error = %e, "could not clean the legacy gate checkout");
                }
            }
        }
        Ok(())
    }

    /// One last cleanup after the run settled done: the last attempt/audit directories and the
    /// final settle checkout are younger than the regular grace, so the final pass drains them
    /// now (bounded) before the scheduler returns. A later run would otherwise never revisit this
    /// run's rows.
    pub(super) async fn final_cleanup(&mut self) {
        let cancel = CancellationToken::new();
        let deadline = tokio::time::sleep(FINAL_CLEANUP_LIMIT);
        tokio::pin!(deadline);
        let work = async {
            if let Err(e) = self.cleanup_dirs(&cancel, true).await {
                tracing::warn!(error = %e, "the final gate cleanup failed");
            }
            if let Err(e) = self.cleanup_batch_dirs(&cancel, true).await {
                tracing::warn!(error = %e, "the final batch cleanup failed");
            }
            if let Err(e) = self.cleanup_legacy_dirs(&cancel).await {
                tracing::warn!(error = %e, "the final legacy cleanup failed");
            }
        };
        tokio::pin!(work);
        tokio::select! {
            () = &mut work => {}
            () = &mut deadline => {
                cancel.cancel();
                tracing::warn!("the final gate cleanup took too long; a later run will clean what is left");
            }
        }
    }
}

/// Notes a checkout the worker never removes. The caller treats it as cleaned: the same path is
/// refused for ever, and asking again every half minute only fills the worker's log.
fn clean_refused(worker: &str, dir: &str, why: &str) {
    tracing::warn!(%worker, %dir, %why, "the worker refuses to clean this directory: it is not asked again");
}
