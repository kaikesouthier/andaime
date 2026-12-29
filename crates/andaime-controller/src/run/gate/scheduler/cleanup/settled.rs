//! The checkouts that the check of main at the end of a run left.

use super::{Cleaned, DIR_CLEAN_MIN_AGE_SECS, Sweep};
use crate::run::gate::scheduler::GateScheduler;
use crate::run::gate::settle::DirClean;
use crate::run::gate::{GateError, settle};
use andaime_store::now_ms;

/// How much longer the checkouts of another run wait: while that run is at work it removes them itself.
const OTHERS_WAIT_MS: i64 = 10 * 60 * 1000;

/// What holds for the checkouts of one run.
struct Rules {
    /// It is the last pass, and they are of its own project.
    last: bool,
    grace_ms: i64,
    /// The checkout that the run may still use.
    in_use: Option<String>,
}

impl Rules {
    fn may_go(&self, item: &DirClean) -> bool {
        let aged = self.last || now_ms().saturating_sub(item.at) >= self.grace_ms;
        aged && self.in_use.as_deref() != Some(item.dir.as_str())
    }
}

impl GateScheduler {
    /// Settle checkouts queued when their check was replaced or the run ended, across every
    /// run: an older or stopped run's queue has no scheduler of its own. Those of another run come later
    /// ([`OTHERS_WAIT_MS`]), and those of another project keep their grace in the last pass too: that project may be
    /// at work.
    pub(super) async fn clean_settled(&mut self, sweep: &Sweep<'_>) -> Result<(), GateError> {
        for (run, queue) in settle::all_cleanup_queues(&self.gate.ctx).await? {
            if queue.is_empty() {
                continue;
            }
            let rules = self.rules_for(run, sweep).await?;
            let min_age = if rules.last { 0 } else { DIR_CLEAN_MIN_AGE_SECS };
            let mut done = Vec::new();
            for item in queue {
                if sweep.cancelled() {
                    break;
                }
                if !rules.may_go(&item) || !self.may_ask(&item.worker, sweep) {
                    continue;
                }
                if !self.gate.exec.supports_cleanup(&item.worker) {
                    self.note_unsupported(&item.worker);
                    continue;
                }
                let dir = std::slice::from_ref(&item.dir);
                match self.clean_dirs(&item.worker, dir, min_age, "settle", sweep.cancel).await {
                    Cleaned::All => done.push(item),
                    Cleaned::Later => {}
                    Cleaned::Stopped => break,
                }
            }
            settle::dirs_cleaned(&self.gate.ctx, run, done).await?;
        }
        Ok(())
    }

    async fn rules_for(&self, run: i64, sweep: &Sweep<'_>) -> Result<Rules, GateError> {
        let current = settle::current_check_dir_for(&self.gate.ctx, run).await?;
        let row = self.gate.ctx.store.run_by_id(run).await?;
        // A run the owner ended (`new_run`) never resumes; its checkouts are all stale.
        let over = row.as_ref().is_some_and(|r| r.done_at.is_some() || r.ended_at.is_some());
        Ok(Rules {
            last: sweep.last && row.as_ref().is_some_and(|r| r.project == self.gate.project()),
            grace_ms: if run == self.gate.ctx.run_id {
                sweep.grace_ms
            } else {
                sweep.grace_ms.saturating_add(OTHERS_WAIT_MS)
            },
            in_use: current.filter(|_| !over),
        })
    }
}
