//! How many checks run at once, and which worker has a place for one more.

use super::GateScheduler;
use crate::run::gate::select::WorkerView;
use crate::run::gate::{GateError, GateWorker};
use andaime_store::{AttemptState, GateAttemptRow, GateBatchRow};
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;

/// How soon the gate looks again for room on its workers: calls of agents end without an event
/// the gate listens to.
pub(super) const ROOM_RETRY: Duration = Duration::from_secs(5);
/// So long after a place beyond those of the settings was taken, the next one may be: a worker's load says so late what
/// was begun on it.
pub(super) const MORE_EVERY: Duration = Duration::from_secs(60);

/// A worker has room for more than the settings say below so much of what it can, in percent.
const HALF_IDLE: u32 = 60;

impl GateScheduler {
    pub(super) fn effective_cap(&self, kill: bool) -> usize {
        Self::effective_cap_for(self.parallelism, self.worker_room(), kill)
    }

    /// How many attempts and batches may be at work now that `taken` are: as many as the settings say, and one more a
    /// minute while something waits and a worker has little to do, up to twice as many. Seen live: each project had four
    /// places, changes waited three quarters of an hour for one, and two of six workers were half idle.
    pub(super) fn places(&self, kill: bool, taken: usize) -> usize {
        let cap = self.effective_cap(kill);
        let most = self.parallelism.saturating_mul(2).min(self.worker_room());
        let now = self.more_at.is_none_or(|at| at.elapsed() >= MORE_EVERY);
        if kill || self.parallelism < 2 || taken < cap || taken >= most || !now {
            return cap;
        }
        let idle = |w: &GateWorker| {
            w.cpus > 0 && w.pressure > 0 && w.pressure < HALF_IDLE && !w.strained && !w.short_of_disk && !w.leaves
        };
        let room = self.gate.eligible().iter().any(|id| self.gate.exec.worker_info(id).as_ref().is_some_and(idle));
        if room { taken.saturating_add(1) } else { cap }
    }

    /// `room` is how many attempts the workers can check at once.
    pub(super) fn effective_cap_for(parallelism: usize, room: usize, kill: bool) -> usize {
        if kill { 1 } else { parallelism.max(1).min(room.max(1)) }
    }

    /// Whether ready attempts land through the landing lane (see [`super::pooled`]).
    pub(super) fn pooled(&self, kill: bool) -> bool {
        self.batch_size > 1 && !kill
    }

    /// Free slot numbers for new running attempts: `room = cap - running`. Ready/landing
    /// attempts hold no operational slot and do not reduce `room`, but their slot number is
    /// still part of the store's active-slot index until they land or are superseded; so pick
    /// unused numbers from 0 upwards and continue past `cap` when a ready attempt holds a low
    /// slot number.
    pub(super) fn free_slots_for(active: &[GateAttemptRow], running: usize, cap: usize) -> Vec<u32> {
        let room = cap.saturating_sub(running);
        if room == 0 {
            return Vec::new();
        }
        let occupied: HashSet<u32> = active.iter().filter(|a| a.state.is_active()).map(|a| a.slot).collect();
        let mut slots = Vec::with_capacity(room);
        let bounded =
            u32::try_from(cap.saturating_add(active.len()).saturating_add(room).saturating_add(8)).unwrap_or(u32::MAX);
        let mut next = 0u32;
        while slots.len() < room && next < bounded {
            if !occupied.contains(&next) {
                slots.push(next);
            }
            next = next.saturating_add(1);
        }
        while slots.len() < room {
            if !occupied.contains(&next) {
                slots.push(next);
            }
            let Some(following) = next.checked_add(1) else { break };
            next = following;
        }
        slots
    }

    pub(super) fn eligible_count(&self) -> usize {
        self.gate.eligible().len()
    }

    /// The most attempts one worker may check at once.
    pub(super) fn per_worker(&self) -> u32 {
        self.gate.ctx.settings.gate_per_worker.clamp(1, crate::config::MAX_GATE_PER_WORKER)
    }

    /// How many attempts the eligible workers can check at once.
    pub(super) fn worker_room(&self) -> usize {
        self.eligible_count().saturating_mul(self.per_worker() as usize)
    }

    /// Counts the batches at work among what their workers check.
    pub(super) fn seat_batches(workers: &mut [WorkerView], batches: &[GateBatchRow]) {
        for batch in Self::at_work(batches) {
            let on = batch.worker_id.as_deref();
            if let Some(host) = workers.iter_mut().find(|w| Some(w.id.as_str()) == on) {
                host.seat_group();
            }
        }
    }

    pub(super) async fn build_worker_views(
        &self,
        active: &[andaime_store::GateAttemptRow],
        serial: bool,
    ) -> Result<Vec<WorkerView>, GateError> {
        let now = Instant::now();
        let mut ids: Vec<String> = self.gate.eligible().into_iter().filter(|id| self.gate.exec.stays(id)).collect();
        ids = self.resting.awake(ids, now);
        // Nothing new for a worker that has too much to run or no room, unless all are like that.
        let strained = |id: &String| self.gate.exec.worker_info(id).is_some_and(|w| w.strained || w.short_of_disk);
        if !ids.iter().all(strained) {
            ids.retain(|id| !strained(id));
        }
        if !serial {
            ids.sort();
        }
        let mut views = Vec::with_capacity(ids.len());
        let open_calls = self.gate.ctx.store.open_exec_counts().await?;
        for id in ids {
            let cap = self.gate.exec.worker_capacity(&id);
            let pressure = self.gate.exec.worker_info(&id).map_or(0, |w| w.pressure);
            let capacity = cap.map_or(u32::MAX, |c| c.capacity.max(1));
            let reported = cap.map_or(0, |c| c.running);
            let busy = reported.max(open_calls.get(&id).copied().unwrap_or_default());
            // Ready/landing attempts hold no worker: only a running attempt for this project
            // makes the worker busy for admission.
            let here = active
                .iter()
                .filter(|a| a.state == AttemptState::Running && a.worker_id.as_deref() == Some(id.as_str()));
            let attempts = u32::try_from(here.count()).unwrap_or(u32::MAX);
            let cleanup = self.gate.exec.supports_cleanup(&id);
            views.push(WorkerView {
                id,
                capacity,
                busy,
                pressure,
                attempts,
                groups: 0,
                max_attempts: self.per_worker(),
                cleanup,
            });
        }
        Ok(views)
    }
}
