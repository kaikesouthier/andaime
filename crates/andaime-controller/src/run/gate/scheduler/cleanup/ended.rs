//! The folders of attempts and batches that ended, a page of them at a time.

use super::{CLEANUP_RETRY, Cleaned, FINAL_CLEANUP_PAGES, Sweep};
use crate::run::gate::GateError;
use crate::run::gate::scheduler::GateScheduler;
use crate::run::repo;
use std::collections::HashMap;
use tokio::time::Instant;

/// What ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ended {
    Attempts,
    Batches,
}

/// One that ended, and what it left on its worker.
struct Left {
    id: i64,
    worker: Option<String>,
    dirs: Vec<String>,
}

/// How it goes with a page.
#[derive(Default)]
struct Page {
    /// A worker was asked.
    tried: bool,
    /// The controller stops.
    stopped: bool,
}

impl GateScheduler {
    /// Cleans the folders of what ended across runs, a page at a time. Returns false for a scheduled pass that was
    /// cancelled on the way.
    pub(super) async fn clean_ended(&mut self, ended: Ended, sweep: &mut Sweep<'_>) -> Result<bool, GateError> {
        let now = Instant::now();
        self.cooling_down(ended).retain(|_, until| *until > now);
        for _ in 0..FINAL_CLEANUP_PAGES {
            if sweep.cancelled() {
                return Ok(false);
            }
            let rows = self.next_page(ended, sweep).await?;
            let full = rows.len() >= sweep.limit as usize;
            let excluded_before = sweep.excluded.len();
            let mut page = Page::default();
            for left in rows {
                if sweep.cancelled() {
                    return Ok(false);
                }
                self.clean_one(ended, &left, sweep, &mut page).await?;
            }
            let progressed = page.tried || sweep.excluded.len() > excluded_before;
            if page.stopped || !sweep.last || !full || !progressed {
                break;
            }
        }
        Ok(true)
    }

    /// The rows whose folders the workers of now may be asked to remove.
    async fn next_page(&self, ended: Ended, sweep: &mut Sweep<'_>) -> Result<Vec<Left>, GateError> {
        sweep.eligible = self.gate.cleanup_eligible();
        let capable = |w: &&String| !self.cleanup_unsupported.contains(*w) && self.gate.exec.supports_cleanup(w);
        let capable: Vec<String> = sweep.eligible.iter().filter(capable).cloned().collect();
        let (store, project) = (&self.gate.ctx.store, self.gate.project());
        let excluded = || sweep.excluded.iter().copied().collect::<Vec<i64>>();
        match ended {
            Ended::Attempts => {
                let exclude = if sweep.last {
                    excluded()
                } else {
                    // One whose task is back already may still run its checks there.
                    self.cleanup_retry_after.keys().chain(self.handles.keys()).copied().collect()
                };
                let rows = store.gate_attempts_to_clean(project, &capable, &exclude, sweep.cutoff, sweep.limit).await?;
                let left = rows.into_iter().map(|row| {
                    let audit = repo::audit_dir(project, row.gate_id, row.attempt_no);
                    Left { id: row.id, worker: row.worker_id, dirs: vec![row.checkout_dir, audit] }
                });
                Ok(left.collect())
            }
            Ended::Batches => {
                let exclude =
                    if sweep.last { excluded() } else { self.batch_cleanup_retry_after.keys().copied().collect() };
                let rows = store.gate_batches_to_clean(project, &capable, &exclude, sweep.cutoff, sweep.limit).await?;
                let left = rows.into_iter().map(|row| Left {
                    id: row.id,
                    worker: row.worker_id,
                    dirs: vec![row.checkout_dir],
                });
                Ok(left.collect())
            }
        }
    }

    /// Has the folders of one row removed, if its worker can be asked now.
    async fn clean_one(
        &mut self,
        ended: Ended,
        left: &Left,
        sweep: &mut Sweep<'_>,
        page: &mut Page,
    ) -> Result<(), GateError> {
        if sweep.excluded.contains(&left.id) {
            return Ok(());
        }
        let Some(worker) = left.worker.as_deref().filter(|w| self.may_ask(w, sweep)) else {
            sweep.pass_over(left.id);
            return Ok(());
        };
        if !self.gate.exec.supports_cleanup(worker) {
            if self.note_unsupported(worker) {
                sweep.pass_over(left.id);
            } else {
                self.put_off(ended, left.id, sweep);
            }
            return Ok(());
        }
        page.tried = true;
        let kind = match ended {
            Ended::Attempts => "gate",
            Ended::Batches => "batch",
        };
        match self.clean_dirs(worker, &left.dirs, sweep.min_age, kind, sweep.cancel).await {
            Cleaned::All => self.mark_clean(ended, left.id).await?,
            Cleaned::Later => self.put_off(ended, left.id, sweep),
            Cleaned::Stopped => page.stopped = true,
        }
        Ok(())
    }

    /// The rows that wait before they are tried again, and until when.
    fn cooling_down(&mut self, ended: Ended) -> &mut HashMap<i64, Instant> {
        match ended {
            Ended::Attempts => &mut self.cleanup_retry_after,
            Ended::Batches => &mut self.batch_cleanup_retry_after,
        }
    }

    /// Lets a row that could not be cleaned wait: for a while, or for a later run after the last pass.
    fn put_off(&mut self, ended: Ended, id: i64, sweep: &mut Sweep<'_>) {
        if sweep.last {
            sweep.excluded.insert(id);
        } else {
            self.cooling_down(ended).insert(id, Instant::now() + CLEANUP_RETRY);
        }
    }

    async fn mark_clean(&self, ended: Ended, id: i64) -> Result<(), GateError> {
        let store = &self.gate.ctx.store;
        match ended {
            Ended::Attempts => store.attempt_mark_dir_clean(id).await?,
            Ended::Batches => store.gate_batch_mark_dir_clean(id).await?,
        };
        Ok(())
    }
}
