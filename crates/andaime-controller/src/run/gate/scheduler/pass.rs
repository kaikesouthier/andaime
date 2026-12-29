//! One pass of the gate: what was begun goes on, what passed lands, what waits begins, and once nothing is left the
//! run settles.

use super::GateScheduler;
use super::attempts::Lane;
use super::wake::SettleEnd;
use crate::run::gate::RETRY_AFTER;
use tokio::time::Instant;

/// What comes after a pass.
pub(super) enum After {
    /// The next one at once: the run may have been paused in the middle of this one.
    Again,
    /// The next one once something happened, at this time at the latest if there is one.
    Wait(Option<Instant>),
    /// Nothing before the run goes on.
    Paused,
    /// Nothing more: the run settled, or the controller stops.
    End,
}

impl After {
    /// The store or the repository could not be read.
    fn soon() -> Self {
        Self::Wait(Some(Instant::now() + RETRY_AFTER))
    }
}

impl GateScheduler {
    pub(super) async fn pass(&mut self) -> After {
        if let Some(after) = self.held_up().await {
            return after;
        }
        let kill = self.parallel_off().await;
        if let Err(e) = self.resume_active(kill).await {
            tracing::warn!(error = %e, "the gate could not resume its active attempts");
        }
        // A landing in resume_active may have observed a pause recorded after the tick's
        // first read (or a store error may hide one): re-check before claiming or settling.
        if self.paused_now().await {
            return After::Again;
        }
        let mut recovery_failed = false;
        if let Err(e) = self.recover_legacy().await {
            tracing::warn!(error = %e, "the gate could not recover a legacy merge");
            recovery_failed = true;
        }
        if self.paused_now().await {
            return After::Again;
        }
        if recovery_failed {
            // Never fall through to fill_slots in the same tick: a legacy entry whose books
            // could not be recovered must not be claimed again or sent back as unpushed.
            return After::soon();
        }
        if let Err(e) = self.resume_batches().await {
            tracing::warn!(error = %e, "the gate could not resume its batches");
        }
        if self.paused_now().await {
            return After::Again;
        }
        // The landing lane first: a batch finds the slot that was just left, and new attempts
        // start on the main that this pass landed.
        let lane = self.look_at_lane(kill).await;
        if self.paused_now().await {
            return After::Again;
        }
        // While a batch waits for room, what gets free is its own.
        if lane != Lane::Waiting
            && let Err(e) = self.fill_slots(kill).await
        {
            tracing::warn!(error = %e, "the gate could not fill its slots");
        }
        if let Err(e) = self.maintenance(kill).await {
            tracing::warn!(error = %e, "gate maintenance failed");
        }
        if self.paused_now().await {
            return After::Again;
        }
        self.end_pass(kill).await
    }

    /// Whether the run is paused, or nobody can say so.
    async fn held_up(&mut self) -> Option<After> {
        match self.gate.run_paused().await {
            Ok(true) => {
                if !self.told_paused {
                    tracing::info!("the run is paused: the merge gate waits");
                    self.told_paused = true;
                }
                Some(After::Paused)
            }
            Ok(false) => {
                self.told_paused = false;
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not read whether the run is paused; trying again soon");
                Some(After::soon())
            }
        }
    }

    /// Whether the switch is set that lets nothing run side by side.
    async fn parallel_off(&mut self) -> bool {
        let kill = match self.gate.ctx.store.gate_parallel_off(self.gate.ctx.run_id).await {
            Ok(kill) => kill,
            Err(e) => {
                // Fail closed: a store read error must never turn parallel claims on.
                tracing::warn!(error = %e, "could not read the gate parallel switch; treating it as on");
                true
            }
        };
        if self.kill_logged != Some(kill) {
            tracing::info!(parallel_off = kill, "gate parallel switch is {}", if kill { "on" } else { "off" });
            self.kill_logged = Some(kill);
        }
        self.last_kill = kill;
        kill
    }

    /// Lands what is ready, or has it checked together. A lane that cannot be read is idle.
    async fn look_at_lane(&mut self, kill: bool) -> Lane {
        let lane = match self.land_ready(kill).await {
            Ok(lane) => lane,
            Err(e) => {
                tracing::warn!(error = %e, "the gate could not land what is ready");
                Lane::Idle
            }
        };
        if self.batch_size > 1 {
            self.gate.metrics.set_batch_state(lane == Lane::Waiting, lane.as_str());
        }
        lane
    }

    /// Settles the run if nothing is left to do.
    async fn end_pass(&mut self, kill: bool) -> After {
        match self.settle_if_idle().await {
            Ok(SettleEnd::Done) => {
                self.final_cleanup().await;
                return After::End;
            }
            Ok(SettleEnd::Stopped) => return After::End,
            Ok(SettleEnd::Continue) => {}
            Err(e) => {
                tracing::warn!(error = %e, "settling the run failed; trying again soon");
                self.settle_wait = Some(Instant::now() + RETRY_AFTER);
            }
        }
        self.log_metrics(kill).await;
        After::Wait(None)
    }
}
