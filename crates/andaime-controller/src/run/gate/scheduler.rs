//! The gate scheduler: resumes durable attempts, claims waiting entries up to the run's
//! parallelism, runs attempts on separate tasks, applies their outcomes through the committer,
//! runs maintenance (directory cleanup, branch GC, legacy checkout cleanup) and settles when
//! everything is idle. A pass runs when an attempt ends, when something the gate acts on changed
//! and at its next deadline, never for what agents say or workers send.
//!
//! # The landing lane
//!
//! A task's checks take minutes, and main moves many times in that time. With `gate_batch_size`
//! above 1, what passed stays passed: an attempt runs to its end on the main it was built on, and
//! then waits ready. One main is still where it was lands at once. All the others are merged
//! together onto main as it is now, the project's checks run once on that, and they land with one
//! move: a batch, of one member or more. The next takes whatever became ready meanwhile, so nobody
//! waits for anybody and the busier the gate, the more tasks land for one run of the checks. Each
//! [`GateScheduler::land_ready`] is one look at this lane.
//!
//! The next batch does not wait for the last one to land. As long as a worker has room, more of them
//! are checked beside it, each on main as it is when it starts ([`LANES`]), and none of them depends on
//! how another one ends. But one with a long check, or with a trial of what works for a customer, that is not
//! full leaves the last places to what waits for its first look, which is short ([`groups::gathers`]).
//! What is urgent ([`crate::run::first`]) takes the next room, whoever waits, and is checked by itself:
//! nobody else's fault is to hold it up. What passed while main moved on by the run's own landings is
//! *carried*: all of that is merged together onto main as it is now, and only the short checks run on it,
//! with a short trial of what works. The long ones it had pass already; what came together since is in the
//! main that the next batches are checked on, and should it not fit, main fails there by itself and is
//! mended. So something is
//! carried only while more work is in the gate that is checked after it. As long as that takes, another
//! batch that passed waits with landing: else what is carried would have to begin again each time.
//!
//! When a batch fails its checks and main alone passes them, one of its members does not fit with
//! main or another member. It is parted, and both parts are checked at once, until one member is left:
//! that one is sent back with the output. If the output names a member ([`guess`]), it is parted off
//! at once, else each part is a half. When all of them pass once they are apart, it is what they do
//! together that fails: the one that passes last is not carried, but checked in full on the main that has
//! the others ([`Parting`]).
//! A member that git cannot merge with those before it leaves its batch, which goes on with the others
//! and with a ready one in its place ([`left_out`]). It comes first once main moved; if it conflicts with
//! main itself, it is sent back. What waits for its turn is told so before ([`clash`](super::clash)).

use super::attempt::run_attempt;
use super::batch::{BatchOutcome, run_batch};
use super::below::{self, Ground};
use super::chance;
use super::clash::Clashes;
use super::env::env_from_worker;
use super::groups::Coming;
use super::metrics::{SlotTable, attempt_stats};
use super::parting::Parting;
use super::parts::{Before, Rest};
use super::rest::Resting;
use super::select::{
    RankedEntry, ReadyEntry, SelectionInput, SkipReason, WorkerView, call_width_for, carry_for_next, group_host,
    landing_order, leave_busy, rank_waiting, reserve_for, select_batch, select_entries,
};
use super::settle::{self, Settle};
use super::{
    AttemptOutcome, BranchCheck, CleanOutcome, Gate, GateError, GateWorker, LandOutcome, MoveDelta, MoveKind, Precheck,
    Step, UnmergedCause, UnmergedOutcome, groups, guess, left_out, move_cause,
};
use crate::git::MAIN;
use crate::hub::HubEvent;
use crate::run::first::{urgency, urgent};
use crate::run::prove::{ahead, kept};
use crate::run::repo;
use crate::run::{RunCtx, RunEvent, RunSettings};
use andaime_store::{
    AgentRow, AgentState, AttemptState, BatchState, GateAttemptRow, GateBatchEntryRow, GateBatchRow, GateRow,
    GateState, Level, NewEvent, NewGateBatchEntry, TaskRow, TaskState, now_ms,
};
use futures::FutureExt as _;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::task::{AbortHandle, Id as TaskId, JoinError, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long a terminal attempt's directory waits before cleanup.
const DIR_GRACE: Duration = Duration::from_millis(60_000);
/// How old a directory must be for the worker's guarded `clean_gate` to remove it.
const DIR_CLEAN_MIN_AGE_SECS: u32 = 60;
/// How old the legacy `gate/<project>` checkout must be before cleanup.
const LEGACY_CLEAN_MIN_AGE_SECS: u32 = 300;
/// How often terminal attempt directories are cleaned.
const CLEANUP_EVERY: Duration = Duration::from_secs(30);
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
/// How often orphan gate branches are collected.
const GC_EVERY: Duration = Duration::from_secs(300);
/// How often the metrics are logged with the statistics of the last day's attempts; a change of
/// the metrics alone is logged at once.
const METRICS_EVERY: Duration = Duration::from_secs(300);
/// How long an entry waits after an attempt that failed because the check fails on main too. It
/// doubles with every such attempt while main stays where it is, up to the second value: the same
/// check on the same main fails again, but it may hang on something outside the repository.
const BASELINE_RETRY_AFTER: Duration = Duration::from_secs(60);
const BASELINE_RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// The least time between two passes that an event or a deadline asks for. A busy run emits
/// hundreds of events a minute, and one pass answers them all.
const TICK_GAP: Duration = Duration::from_millis(250);
/// How soon the gate looks again for room on its workers: calls of agents end without an event
/// the gate listens to.
const ROOM_RETRY: Duration = Duration::from_secs(5);
/// So long after a place beyond those of the settings was taken, the next one may be: a worker's load says so late what
/// was begun on it.
const MORE_EVERY: Duration = Duration::from_secs(60);
/// A worker has room for more than the settings say below so much of what it can, in percent.
const HALF_IDLE: u32 = 60;

#[derive(Clone)]
struct AttemptHandle {
    gate_id: i64,
    attempt_id: i64,
}

struct AttemptDone {
    handle: AttemptHandle,
    outcome: AttemptOutcome,
}

struct BatchDone {
    batch_id: i64,
    outcome: BatchOutcome,
}

enum Wake {
    Shutdown,
    Event,
    Join(Option<Result<(TaskId, Box<AttemptDone>), JoinError>>),
    BatchJoin(Option<Result<(TaskId, Box<BatchDone>), JoinError>>),
    Timeout,
}

/// How one scheduler tick ended after settling was attempted.
enum SettleEnd {
    Done,
    Stopped,
    Continue,
}

/// What the landing lane did in one pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Lane {
    /// It has nothing to do, or as many batches run as may.
    #[default]
    Idle,
    /// Ready attempts need a batch, and there is no room for it yet: the next room is its own.
    Waiting,
    /// A batch was created and its runner spawned.
    Started,
}

impl Lane {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Started => "started",
        }
    }
}

/// How often a check failed on the main that is still there, for one entry.
struct RedMain {
    main: String,
    tries: u32,
}

/// The same for the batches. What became ready since then may be what repairs main, so the lane
/// waits only while it has nothing but what it tried.
struct RedBatch {
    main: String,
    tries: u32,
    tried: HashSet<i64>,
    until: Option<Instant>,
}

impl RedBatch {
    /// Whether all of `ready` were in a batch on this main, and it is too early for another.
    fn holds(&self, ready: &[ReadyEntry]) -> bool {
        self.until.is_some_and(|at| at > Instant::now()) && ready.iter().all(|r| self.tried.contains(&r.attempt.id))
    }
}

/// The most batches that are checked at once. How many there are depends on the workers' room.
const LANES: usize = 8;

fn attempts_of(entries: &[GateBatchEntryRow]) -> Vec<i64> {
    entries.iter().map(|e| e.attempt_id).collect()
}

/// The gate scheduler of one run.
pub struct GateScheduler {
    gate: Gate,
    parallelism: usize,
    batch_size: usize,
    running: JoinSet<AttemptDone>,
    handles: HashMap<i64, AttemptHandle>,
    /// Which attempt each spawned task drives, so a `JoinError` can still retire its handle.
    task_attempts: HashMap<TaskId, i64>,
    /// The runner of each attempt.
    runners: HashMap<i64, AbortHandle>,
    batch_running: JoinSet<BatchDone>,
    batch_ids: HashMap<TaskId, i64>,
    /// The batches that have a runner, and whether it is only for the short checks: they are carried.
    batch_runners: HashMap<i64, bool>,
    batch_retry_after: Option<Instant>,
    batch_cleanup_retry_after: HashMap<i64, Instant>,
    retry_after: HashMap<i64, Instant>,
    /// Workers that take nothing new for a while after a fault of their own.
    resting: Resting,
    retry_promoted: HashSet<i64>,
    cleanup_unsupported: HashSet<String>,
    cleanup_retry_after: HashMap<i64, Instant>,
    last_gc: Instant,
    last_cleanup: Instant,
    /// When the attempts' statistics were last logged.
    last_metrics_log: Instant,
    last_metrics_version: u64,
    gc_clean_idle: bool,
    kill_logged: Option<bool>,
    /// Last read of the parallel kill switch (used by `after_move` and ready handling).
    last_kill: bool,
    warned_worker_clamp: bool,
    /// Whose batch ended without landing, and what that means for the next ones.
    parting: Parting,
    /// How many changes a batch takes: see [`groups::size`].
    group_size: usize,
    /// Attempts git could not merge with other members, and the main that was tried on.
    clashed: HashMap<i64, String>,
    /// Which of those that wait conflict with main.
    with_main: Clashes,
    /// Who left which batch, once it is seen to: the batch and the attempt.
    left_out: HashSet<(i64, i64)>,
    /// The main that fails the batches' checks by itself.
    red_batch: Option<RedBatch>,
    /// The worker the last batch could not run on: another is tried first.
    batch_avoids: Option<String>,
    /// Batches in a row that lost main to something besides this run.
    foreign_moves: u32,
    /// The ready attempts the landing lane knew of in this pass; `None` when it did not look.
    lane_saw: Option<HashSet<i64>>,
    settle_wait: Option<Instant>,
    /// Something happened since the last settle that can change what it finds.
    settle_due: bool,
    /// When the last pass began.
    last_tick: Instant,
    /// The workers as the last pass saw them (see [`worker_set`]).
    seen_workers: Vec<(String, Option<GateWorker>)>,
    /// An entry or a batch found no room on a worker: look again then.
    room_retry: Option<Instant>,
    /// When a place beyond those of the settings was last taken ([`Self::places`]).
    more_at: Option<Instant>,
    /// What each waiting entry's branch was last found good with.
    prechecked: HashMap<i64, BranchCheck>,
    red_main: HashMap<i64, RedMain>,
    /// The commit of the work below on which a check of the entry fails without it (see [`below`]).
    red_below: HashMap<i64, String>,
    dir_grace: Duration,
    cleanup_every: Duration,
    gc_every: Duration,
    metrics_every: Duration,
}

impl GateScheduler {
    #[must_use]
    pub fn new(gate: Gate) -> Self {
        let parallelism =
            usize::try_from(gate.ctx.settings.gate_parallelism.clamp(1, crate::config::MAX_GATE_PARALLELISM))
                .unwrap_or(1);
        let batch_size = usize::try_from(gate.ctx.settings.gate_batch_size.clamp(1, 8)).unwrap_or(1);
        let now = Instant::now();
        let old = |d: Duration| now.checked_sub(d).unwrap_or(now);
        Self {
            gate,
            parallelism,
            batch_size,
            running: JoinSet::new(),
            handles: HashMap::new(),
            task_attempts: HashMap::new(),
            runners: HashMap::new(),
            batch_running: JoinSet::new(),
            batch_ids: HashMap::new(),
            batch_runners: HashMap::new(),
            batch_retry_after: None,
            batch_cleanup_retry_after: HashMap::new(),
            retry_after: HashMap::new(),
            resting: Resting::new(),
            retry_promoted: HashSet::new(),
            cleanup_unsupported: HashSet::new(),
            cleanup_retry_after: HashMap::new(),
            last_gc: now,
            last_cleanup: old(CLEANUP_EVERY),
            last_metrics_log: now,
            last_metrics_version: u64::MAX,
            gc_clean_idle: false,
            kill_logged: None,
            last_kill: false,
            warned_worker_clamp: false,
            parting: Parting::default(),
            group_size: batch_size,
            clashed: HashMap::new(),
            with_main: Clashes::default(),
            left_out: HashSet::new(),
            red_batch: None,
            batch_avoids: None,
            foreign_moves: 0,
            lane_saw: None,
            settle_wait: None,
            settle_due: true,
            last_tick: now,
            seen_workers: Vec::new(),
            room_retry: None,
            more_at: None,
            prechecked: HashMap::new(),
            red_main: HashMap::new(),
            red_below: HashMap::new(),
            dir_grace: DIR_GRACE,
            cleanup_every: CLEANUP_EVERY,
            gc_every: GC_EVERY,
            metrics_every: METRICS_EVERY,
        }
    }

    /// Sets the grace before a terminal attempt directory is cleaned (tests use zero).
    #[must_use]
    pub fn with_dir_grace(mut self, grace: Duration) -> Self {
        self.dir_grace = grace;
        self
    }

    /// Sets how often maintenance runs (tests use zero).
    #[must_use]
    pub fn with_cleanup_every(mut self, every: Duration) -> Self {
        self.cleanup_every = every;
        self
    }

    /// Sets how often orphan gate branches are collected (tests use zero).
    #[must_use]
    pub fn with_gc_every(mut self, every: Duration) -> Self {
        self.gc_every = every;
        self
    }

    fn effective_cap(&self, kill: bool) -> usize {
        Self::effective_cap_for(self.parallelism, self.worker_room(), kill)
    }

    /// How many attempts and batches may be at work now that `taken` are: as many as the settings say, and one more a
    /// minute while something waits and a worker has little to do, up to twice as many. Seen live: each project had four
    /// places, changes waited three quarters of an hour for one, and two of six workers were half idle.
    fn places(&self, kill: bool, taken: usize) -> usize {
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

    /// Something was begun while `taken` were at work: where that is one more than the settings say, the next waits.
    fn began(&mut self, kill: bool, taken: usize) {
        if taken >= self.effective_cap(kill) {
            tracing::info!(taken, "the gate checks one more than its settings say: a worker has room");
            self.more_at = Some(Instant::now());
        }
    }

    /// `room` is how many attempts the workers can check at once.
    fn effective_cap_for(parallelism: usize, room: usize, kill: bool) -> usize {
        if kill { 1 } else { parallelism.max(1).min(room.max(1)) }
    }

    /// Whether ready attempts land through the landing lane (see [`super::pooled`]).
    fn pooled(&self, kill: bool) -> bool {
        self.batch_size > 1 && !kill
    }

    /// Free slot numbers for new running attempts: `room = cap - running`. Ready/landing
    /// attempts hold no operational slot and do not reduce `room`, but their slot number is
    /// still part of the store's active-slot index until they land or are superseded; so pick
    /// unused numbers from 0 upwards and continue past `cap` when a ready attempt holds a low
    /// slot number.
    fn free_slots_for(active: &[GateAttemptRow], running: usize, cap: usize) -> Vec<u32> {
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

    fn eligible_count(&self) -> usize {
        self.gate.eligible().len()
    }

    /// The most attempts one worker may check at once.
    fn per_worker(&self) -> u32 {
        self.gate.ctx.settings.gate_per_worker.clamp(1, crate::config::MAX_GATE_PER_WORKER)
    }

    /// How many attempts the eligible workers can check at once.
    fn worker_room(&self) -> usize {
        self.eligible_count().saturating_mul(self.per_worker() as usize)
    }

    /// Runs the scheduler until shutdown or the run is settled (done or stopped).
    pub async fn run(mut self) {
        let mut events = self.gate.ctx.events.subscribe();
        let mut workers = self.gate.exec.changes();
        let mut told_paused = false;
        if let Some(hint) = repeated_done_test(&self.gate.ctx.settings) {
            tracing::warn!("{hint}");
            say_twice_the_work(&self.gate.ctx, hint).await;
        }
        loop {
            if self.gate.ctx.shutdown.is_cancelled() {
                // Dropping the JoinSet aborts the running attempt tasks; attempts stay active in
                // the store with their execs open, so a restart resumes them with the same ids.
                return;
            }
            self.begin_tick(&mut events, &mut workers);
            self.reap().await;
            let paused = match self.gate.run_paused().await {
                Ok(paused) => paused,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read whether the run is paused; trying again soon");
                    if !self.wait_next(&mut events, &mut workers, Some(Instant::now() + super::RETRY_AFTER)).await {
                        return;
                    }
                    continue;
                }
            };
            if paused {
                if !told_paused {
                    tracing::info!("the run is paused: the merge gate waits");
                    told_paused = true;
                }
                if !self.wait_paused(&mut events).await {
                    return;
                }
                continue;
            }
            told_paused = false;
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
            if let Err(e) = self.resume_active(kill).await {
                tracing::warn!(error = %e, "the gate could not resume its active attempts");
            }
            // A landing in resume_active may have observed a pause recorded after the tick's
            // first read (or a store error may hide one): re-check before claiming or settling.
            if self.paused_now().await {
                continue;
            }
            let mut recovery_failed = false;
            if let Err(e) = self.recover_legacy().await {
                tracing::warn!(error = %e, "the gate could not recover a legacy merge");
                recovery_failed = true;
            }
            if self.paused_now().await {
                continue;
            }
            if recovery_failed {
                // Never fall through to fill_slots in the same tick: a legacy entry whose books
                // could not be recovered must not be claimed again or sent back as unpushed.
                if !self.wait_next(&mut events, &mut workers, Some(Instant::now() + super::RETRY_AFTER)).await {
                    return;
                }
                continue;
            }
            if let Err(e) = self.resume_batches().await {
                tracing::warn!(error = %e, "the gate could not resume its batches");
            }
            if self.paused_now().await {
                continue;
            }
            // The landing lane first: a batch finds the slot that was just left, and new attempts
            // start on the main that this pass landed.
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
            if self.paused_now().await {
                continue;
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
                continue;
            }
            match self.settle_if_idle().await {
                Ok(SettleEnd::Done) => {
                    self.final_cleanup().await;
                    return;
                }
                Ok(SettleEnd::Stopped) => return,
                Ok(SettleEnd::Continue) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "settling the run failed; trying again soon");
                    self.settle_wait = Some(Instant::now() + super::RETRY_AFTER);
                }
            }
            self.log_metrics(kill).await;
            if !self.wait_next(&mut events, &mut workers, None).await {
                return;
            }
        }
    }

    /// Begins a pass: takes in every event so far, which this pass answers, and drops the
    /// deadlines that have passed. One left behind would end every wait at once, for as long as
    /// nothing uses the entry it belongs to (all slots full, say).
    fn begin_tick(
        &mut self,
        events: &mut broadcast::Receiver<RunEvent>,
        workers: &mut Option<broadcast::Receiver<HubEvent>>,
    ) {
        let now = Instant::now();
        self.last_tick = now;
        while let Some(event) = drain(events) {
            self.settle_due |= event.is_none_or(|e| concerns_gate(&e));
        }
        if let Some(workers) = workers {
            while drain(workers).is_some() {}
        }
        // After the drain: a change from here on is an event the next wait still hears.
        let set = worker_set(&self.gate);
        self.settle_due |= set != self.seen_workers;
        self.seen_workers = set;
        self.retry_after.retain(|_, at| *at > now);
        self.batch_cleanup_retry_after.retain(|_, at| *at > now);
        self.resting.look(now);
        self.batch_retry_after = self.batch_retry_after.filter(|at| *at > now);
        if let Some(red) = &mut self.red_batch {
            red.until = red.until.filter(|at| *at > now);
        }
        self.room_retry = None;
    }

    /// Whether the run is paused now; a store read error counts as paused for claim/settle
    /// decisions so a transient failure never starts work during a pause.
    async fn paused_now(&self) -> bool {
        match self.gate.run_paused().await {
            Ok(paused) => paused,
            Err(e) => {
                tracing::warn!(error = %e, "could not read whether the run is paused; treating it as paused");
                true
            }
        }
    }

    async fn reap(&mut self) {
        while let Some(res) = self.running.try_join_next_with_id() {
            self.on_join(res).await;
        }
        while let Some(res) = self.batch_running.try_join_next_with_id() {
            self.on_batch_join(res).await;
        }
    }

    async fn on_batch_join(&mut self, res: Result<(TaskId, BatchDone), JoinError>) {
        match res {
            Ok((task_id, done)) => {
                self.batch_ids.remove(&task_id);
                self.batch_runners.remove(&done.batch_id);
                if let Err(e) = self.handle_batch_done(done).await {
                    tracing::warn!(error = %e, "the gate could not apply a finished batch");
                }
            }
            Err(e) => {
                let mapped = self.batch_ids.remove(&e.id());
                if let Some(batch_id) = mapped {
                    self.batch_runners.remove(&batch_id);
                }
                if e.is_cancelled() {
                    return;
                }
                tracing::warn!(error = %e, "a gate batch task failed");
                if let Some(batch_id) = mapped {
                    let done = BatchDone {
                        batch_id,
                        outcome: BatchOutcome::Infra(GateError::Worker(format!("the gate batch task failed: {e}"))),
                    };
                    if let Err(e2) = self.handle_batch_done(done).await {
                        tracing::warn!(error = %e2, "the gate could not retire a failed batch task");
                    }
                }
            }
        }
    }

    async fn on_join(&mut self, res: Result<(TaskId, AttemptDone), JoinError>) {
        match res {
            Ok((task_id, done)) => {
                self.task_attempts.remove(&task_id);
                if let Err(e) = self.handle_done(done).await {
                    tracing::warn!(error = %e, "the gate could not apply a finished attempt");
                }
            }
            Err(e) => {
                let mapped = self.task_attempts.remove(&e.id());
                if e.is_cancelled() {
                    if let Some(attempt_id) = mapped {
                        self.handles.remove(&attempt_id);
                    }
                    return;
                }
                // The spawned task panicked or was aborted: its handle must not stay in
                // `handles` forever (the gate would treat the attempt as busy/running for good).
                tracing::warn!(error = %e, "a gate attempt task failed");
                if let Some(attempt_id) = mapped {
                    let handle = self.handles.get(&attempt_id).cloned();
                    let gate_id = match handle.as_ref() {
                        Some(h) => Some(h.gate_id),
                        None => self.gate.ctx.store.gate_attempt(attempt_id).await.ok().flatten().map(|a| a.gate_id),
                    };
                    if let Some(gate_id) = gate_id {
                        let done = AttemptDone {
                            handle: AttemptHandle { gate_id, attempt_id },
                            outcome: AttemptOutcome::Infra(GateError::Worker(format!(
                                "the gate attempt task failed: {e}"
                            ))),
                        };
                        if let Err(e2) = self.handle_done(done).await {
                            tracing::warn!(error = %e2, "the gate could not retire a failed attempt task");
                        }
                    } else {
                        self.handles.remove(&attempt_id);
                    }
                }
            }
        }
    }

    async fn wait_paused(&mut self, events: &mut broadcast::Receiver<RunEvent>) -> bool {
        let shutdown = self.gate.ctx.shutdown.clone();
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return false,
                ev = events.recv() => match ev {
                    Ok(RunEvent::Run | RunEvent::Gate) | Err(RecvError::Lagged(_)) => return true,
                    Ok(_) => {}
                    Err(RecvError::Closed) => {
                        shutdown.cancelled().await;
                        return false;
                    }
                },
            }
        }
    }

    /// Waits until another pass can find something new: an attempt or batch ended, an event that
    /// concerns the gate, another set of workers, or the next deadline. Returns false when the
    /// controller stops.
    async fn wait_next(
        &mut self,
        events: &mut broadcast::Receiver<RunEvent>,
        workers: &mut Option<broadcast::Receiver<HubEvent>>,
        forced: Option<Instant>,
    ) -> bool {
        let shutdown = self.gate.ctx.shutdown.clone();
        // An attempt that ends is answered at once; everything else leaves the pause between passes.
        let rest = self.last_tick + TICK_GAP;
        let deadline = forced.or_else(|| self.next_deadline()).map(|at| at.max(rest));
        let mut heard = false;
        let has_running = !self.running.is_empty();
        let has_batch = !self.batch_running.is_empty();
        let wake = {
            let sleep = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(sleep);
            let running = &mut self.running;
            let batch_running = &mut self.batch_running;
            let run_event = async {
                gate_event(events).await;
                heard = true;
                tokio::time::sleep_until(rest).await;
            };
            tokio::pin!(run_event);
            let (gate, seen) = (&self.gate, &self.seen_workers);
            let worker_event = async {
                worker_change(workers.as_mut(), || worker_set(gate) != *seen).await;
                tokio::time::sleep_until(rest).await;
            };
            tokio::pin!(worker_event);
            let join = async {
                if has_running {
                    running.join_next_with_id().await.map(|res| res.map(|(id, done)| (id, Box::new(done))))
                } else {
                    std::future::pending::<Option<Result<(TaskId, Box<AttemptDone>), JoinError>>>().await
                }
            };
            tokio::pin!(join);
            let batch_join = async {
                if has_batch {
                    batch_running.join_next_with_id().await.map(|res| res.map(|(id, done)| (id, Box::new(done))))
                } else {
                    std::future::pending::<Option<Result<(TaskId, Box<BatchDone>), JoinError>>>().await
                }
            };
            tokio::pin!(batch_join);
            tokio::select! {
                biased;
                () = shutdown.cancelled() => Wake::Shutdown,
                () = &mut run_event => Wake::Event,
                () = &mut worker_event => Wake::Event,
                res = &mut join => Wake::Join(res),
                res = &mut batch_join => Wake::BatchJoin(res),
                () = &mut sleep => Wake::Timeout,
            }
        };
        // Heard, but overtaken by an attempt that ended: the next pass answers both.
        self.settle_due |= heard;
        match wake {
            Wake::Shutdown => false,
            Wake::Join(res) => {
                if let Some(res) = res {
                    self.on_join(res.map(|(id, done)| (id, *done))).await;
                }
                true
            }
            Wake::BatchJoin(res) => {
                if let Some(res) = res {
                    self.on_batch_join(res.map(|(id, done)| (id, *done))).await;
                }
                true
            }
            Wake::Event | Wake::Timeout => true,
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut consider = |at: Instant| {
            next = Some(next.map_or(at, |current| current.min(at)));
        };
        for at in self.retry_after.values().copied() {
            consider(at);
        }
        for at in self.batch_cleanup_retry_after.values().copied() {
            consider(at);
        }
        for at in self.resting.deadlines() {
            consider(at);
        }
        let red = self.red_batch.as_ref().and_then(|red| red.until);
        for at in [self.batch_retry_after, red, self.settle_wait, self.room_retry].into_iter().flatten() {
            consider(at);
        }
        consider(self.last_cleanup + self.cleanup_every);
        consider(self.last_gc + self.gc_every);
        consider(self.last_metrics_log + self.metrics_every);
        next
    }

    /// Resumes stored active attempts: ready/landing through the committer; running on their
    /// stored worker/dir/branch/exec ids when valid and within the effective cap.
    async fn resume_active(&mut self, kill: bool) -> Result<(), GateError> {
        // What went on beyond the settings goes on.
        let cap = if kill || self.parallelism < 2 {
            self.effective_cap(kill)
        } else {
            self.parallelism.saturating_mul(2).min(self.worker_room().max(1))
        };
        let run_id = self.gate.ctx.run_id;
        let project = self.gate.project().to_owned();
        let batches = self.gate.ctx.store.active_gate_batches(run_id).await?;
        let batch_active = !batches.is_empty();
        let member_ids = Self::members_of(&batches);
        // A batch occupies one effective slot of the run; batched member attempts are excluded
        // from single-attempt occupancy while batched (audit P0-10).
        let single_cap = cap.saturating_sub(Self::at_work(&batches).count());
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await?;
        // What each worker hosts, spawned attempts and batches: stored Running rows past what it may
        // host are superseded cleanly.
        let per_worker = self.per_worker();
        let mut hosted: HashMap<String, u32> = HashMap::new();
        for worker in Self::at_work(&batches).filter_map(|b| b.worker_id.clone()).filter(|w| !w.is_empty()) {
            *hosted.entry(worker).or_default() += 1;
        }
        for attempt in &active {
            if self.handles.contains_key(&attempt.id)
                && let Some(worker) = attempt.worker_id.as_deref().filter(|w| !w.is_empty())
            {
                *hosted.entry(worker.to_owned()).or_default() += 1;
            }
        }
        for attempt in active {
            if self.handles.contains_key(&attempt.id) || member_ids.contains(&attempt.id) {
                continue;
            }
            let Some(entry) = self.gate.ctx.store.gate_row(attempt.gate_id).await? else {
                self.gate
                    .committer
                    .supersede(&attempt, "orphaned", "the gate entry no longer exists", MoveDelta::NONE, 0)
                    .await?;
                continue;
            };
            let Some(task) = self.gate.ctx.store.task(&entry.task_id).await? else {
                self.gate
                    .committer
                    .supersede(&attempt, "orphaned", "the task no longer exists", MoveDelta::NONE, 0)
                    .await?;
                continue;
            };
            if entry.state != GateState::Checking || task.state != TaskState::Gate {
                self.gate
                    .committer
                    .supersede(&attempt, "invalid_state", "the gate entry or task moved", MoveDelta::NONE, 0)
                    .await?;
                continue;
            }
            match attempt.state {
                AttemptState::Ready | AttemptState::Landing => {
                    if self.pooled(kill) || batch_active {
                        // They land through the landing lane, or after the batch that was running
                        // when the parallel switch was turned off.
                        continue;
                    }
                    let out = self.gate.committer.land(&attempt, &entry, &task).await?;
                    self.apply_land(&entry, &task, &attempt, out).await?;
                }
                AttemptState::Running => {
                    if self.retry_after.get(&attempt.gate_id).is_some_and(|t| *t > Instant::now()) {
                        continue;
                    }
                    let worker = attempt.worker_id.clone().unwrap_or_default();
                    let plan_fp = repo::plan_fingerprint(&self.gate.ctx.settings, &task);
                    let env_tag = self
                        .gate
                        .exec
                        .worker_info(&worker)
                        .map(|w| env_from_worker(&project, &w).tag())
                        .unwrap_or_default();
                    let branch = repo::task_branch(&task);
                    let mut invalid: Option<(&'static str, String, u32)> = None;
                    if !self.gate.keeps(&worker) {
                        invalid =
                            Some(("worker_gone", format!("the gate worker {worker} cannot host the gate now"), 0));
                    } else if attempt.plan_fp != plan_fp {
                        invalid = Some(("plan_changed", "the check plan changed while the attempt ran".to_owned(), 0));
                    } else if env_tag != attempt.env_tag && !self.gate.exec.away(&worker) {
                        invalid = Some((
                            "env_changed",
                            "the gate worker's environment changed while the attempt ran".to_owned(),
                            0,
                        ));
                    } else if let Some(head) = attempt.task_head_sha.as_deref() {
                        let now_head = self.gate.ctx.repos.rev(&project, &branch).await?;
                        if now_head.as_deref() != Some(head) {
                            invalid = Some((
                                "task_branch_changed",
                                format!("the task branch {branch} moved while the attempt ran"),
                                0,
                            ));
                        }
                    }
                    if let Some((cause, reason, failures)) = invalid {
                        let prefix = super::attempt_exec_prefix(&task.id, attempt.gate_id, attempt.attempt_no);
                        let _ = self.gate.exec.abandon_prefix(&worker, &prefix, &reason).await;
                        self.gate.committer.supersede(&attempt, cause, &reason, MoveDelta::NONE, failures).await?;
                        continue;
                    }
                    if hosted.get(&worker).is_some_and(|n| *n >= per_worker) {
                        let reason = format!("worker {worker} already checks as many gate attempts as it may");
                        let prefix = super::attempt_exec_prefix(&task.id, attempt.gate_id, attempt.attempt_no);
                        let _ = self.gate.exec.abandon_prefix(&worker, &prefix, &reason).await;
                        self.gate.committer.supersede(&attempt, "worker_conflict", &reason, MoveDelta::NONE, 0).await?;
                        continue;
                    }
                    if self.handles.len() >= single_cap {
                        continue;
                    }
                    *hosted.entry(worker).or_default() += 1;
                    self.spawn_attempt(attempt, entry, task);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn spawn_attempt(&mut self, attempt: andaime_store::GateAttemptRow, entry: GateRow, task: TaskRow) {
        let attempt_id = attempt.id;
        let handle = AttemptHandle { gate_id: attempt.gate_id, attempt_id };
        self.handles.insert(attempt_id, handle.clone());
        let ctx = self.gate.ctx.clone();
        let exec = std::sync::Arc::clone(&self.gate.exec);
        let metrics = std::sync::Arc::clone(&self.gate.metrics);
        let committer = std::sync::Arc::clone(&self.gate.committer);
        let abort = self.running.spawn(async move {
            let run = Box::pin(run_attempt(&ctx, &exec, &metrics, &committer, attempt, entry, task));
            let outcome = AssertUnwindSafe(run)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| AttemptOutcome::Infra(GateError::Worker("the gate attempt task panicked".into())));
            AttemptDone { handle, outcome }
        });
        self.task_attempts.insert(abort.id(), attempt_id);
        self.runners.insert(attempt_id, abort);
    }

    /// The active attempts, and as running ones those whose task an audit sent back while their checks
    /// go on: these keep their place until then. Once a new version of the task is in the gate, the
    /// checks of the old one say nothing any more and are stopped.
    async fn attempts_at_work(&mut self) -> Result<Vec<GateAttemptRow>, GateError> {
        let store = self.gate.ctx.store.clone();
        let mut attempts = store.active_gate_attempts(self.gate.ctx.run_id).await?;
        self.runners.retain(|id, _| self.handles.contains_key(id));
        let known: HashSet<i64> = attempts.iter().map(|a| a.id).collect();
        let ended: Vec<i64> = self.handles.keys().filter(|id| !known.contains(id)).copied().collect();
        for id in ended {
            let Some(row) = store.gate_attempt(id).await? else { continue };
            if !matches!(row.state, AttemptState::SentBack | AttemptState::Held) {
                continue;
            }
            if !store.task(&row.task_id).await?.is_some_and(|t| t.state == TaskState::Gate) {
                attempts.push(GateAttemptRow { state: AttemptState::Running, ..row });
                continue;
            }
            if let Some(runner) = self.runners.remove(&id) {
                runner.abort();
            }
            self.handles.remove(&id);
            let worker = row.worker_id.clone().unwrap_or_default();
            let prefix = super::attempt_exec_prefix(&row.task_id, row.gate_id, row.attempt_no);
            let _ = self.gate.exec.abandon_prefix(&worker, &prefix, "a new version of the task is in the gate").await;
            self.gate.told_late(&row, None).await?;
        }
        Ok(attempts)
    }

    /// Spawns one batch runner as its own task.
    fn spawn_batch(&mut self, batch: GateBatchRow, entries: Vec<GateBatchEntryRow>) {
        let batch_id = batch.id;
        let before = self.parting.before(&attempts_of(&entries));
        let carried = before == Before::All;
        let ctx = self.gate.ctx.clone();
        let exec = std::sync::Arc::clone(&self.gate.exec);
        let metrics = std::sync::Arc::clone(&self.gate.metrics);
        let abort = self.batch_running.spawn(async move {
            // One that was checked on this very main by itself is here only for what works on main.
            let passed = kept::any(&ctx).await && groups::checked_before(&ctx, batch_id).await.unwrap_or_default();
            let before = if passed { Before::All } else { before };
            let outcome = AssertUnwindSafe(Box::pin(run_batch(&ctx, &exec, &metrics, batch, entries, before)))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| BatchOutcome::Infra(GateError::Worker("the gate batch task panicked".into())));
            BatchDone { batch_id, outcome }
        });
        self.batch_ids.insert(abort.id(), batch_id);
        self.batch_runners.insert(batch_id, carried);
        self.gate.ctx.emit(RunEvent::Gate);
    }

    /// The batches that are checked now, not those that passed and land.
    fn at_work(batches: &[GateBatchRow]) -> impl Iterator<Item = &GateBatchRow> {
        batches.iter().filter(|b| matches!(b.state, BatchState::Constructing | BatchState::Checking))
    }

    /// The attempts in one of `batches`. Each row says it of itself, together with who left it: read
    /// apart, one that leaves in between would be in neither.
    fn members_of(batches: &[GateBatchRow]) -> HashSet<i64> {
        batches.iter().flat_map(|batch| &batch.binding.members).map(|member| member.attempt_id).collect()
    }

    /// Goes on with the run's active batches that nobody runs, and lands those that passed.
    async fn resume_batches(&mut self) -> Result<(), GateError> {
        for batch in self.gate.ctx.store.active_gate_batches(self.gate.ctx.run_id).await? {
            if self.paused_now().await {
                return Ok(());
            }
            self.resume_batch(batch).await?;
        }
        Ok(())
    }

    /// Ends a batch before it has a result, and what of it still runs on its worker: nobody waits for
    /// that any more, and a long check would keep the worker's processors for its whole time.
    async fn give_up_batch(&self, batch: &GateBatchRow, why: &str) -> Result<(), GateError> {
        let worker = batch.worker_id.clone().unwrap_or_default();
        let prefix = format!("{}.", repo::batch_exec_prefix(batch.id));
        if let Err(e) = self.gate.exec.abandon_prefix(&worker, &prefix, why).await {
            tracing::warn!(batch = batch.id, error = %e, "could not stop what still runs of a batch");
        }
        self.gate.committer.abort_batch(batch, why).await?;
        Ok(())
    }

    /// Goes on with one active batch, if nothing runs for it: constructing/checking batches re-drive
    /// the same row, dir, step, branch and exec ids (journal-answered); ready/landing batches go to
    /// the committer (which finalizes, retries or supersedes them).
    async fn resume_batch(&mut self, batch: GateBatchRow) -> Result<(), GateError> {
        if self.batch_runners.contains_key(&batch.id) {
            return Ok(());
        }
        self.see_who_left(&batch).await?;
        match batch.state {
            BatchState::Constructing | BatchState::Checking => {
                let worker = batch.worker_id.clone().unwrap_or_default();
                if repo::batch_plan_fingerprint(&self.gate.ctx.settings) != batch.plan_fp {
                    return self.give_up_batch(&batch, "plan_changed: the batch check plan changed while it ran").await;
                }
                if worker.is_empty() || !self.gate.keeps(&worker) {
                    let why = format!("worker_gone: the gate worker {worker} cannot host the gate now");
                    return self.give_up_batch(&batch, &why).await;
                }
                let entries = self.gate.ctx.store.gate_batch_entries(batch.id).await?;
                if entries.is_empty() {
                    self.gate.committer.abort_batch(&batch, "the batch has no entries").await?;
                    return Ok(());
                }
                self.spawn_batch(batch, entries);
            }
            BatchState::Ready | BatchState::Landing => {
                let entries = self.gate.ctx.store.gate_batch_entries(batch.id).await?;
                self.land_batch(&batch, &entries).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Lands a batch that passed. Not while one is carried, for that has lost main before and takes no
    /// more than the short checks: this one is asked again when it ended.
    async fn land_batch(&mut self, batch: &GateBatchRow, entries: &[GateBatchEntryRow]) -> Result<(), GateError> {
        if batch.state == BatchState::Ready && self.batch_runners.values().any(|carried| *carried) {
            return Ok(());
        }
        let out = self.gate.committer.land_batch(batch, entries).await?;
        self.apply_batch_land(batch, entries, out).await
    }

    async fn apply_batch_land(
        &mut self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        out: super::commit::BatchLandOutcome,
    ) -> Result<(), GateError> {
        use super::commit::BatchLandOutcome;
        match out {
            BatchLandOutcome::Merged { .. } => {
                self.foreign_moves = 0;
                self.batch_avoids = None;
                self.parting.landed(&attempts_of(entries));
            }
            BatchLandOutcome::Paused | BatchLandOutcome::Superseded { .. } => {}
            BatchLandOutcome::Refused { reason } => {
                tracing::warn!(batch = batch.id, %reason, "the gate batch landing was refused; it will be retried");
            }
            BatchLandOutcome::Stale { new_main, kind } => {
                // It passed, and only then lost main.
                if kind == MoveKind::Sibling {
                    self.parting.lost_main(&attempts_of(entries));
                }
                self.batch_moved(kind, &new_main).await;
            }
        }
        Ok(())
    }

    /// Whether what is carried, and a part of a group that failed, may land without all of the long checks. Not
    /// on a `main` that somebody else moved, for nobody checked that. And not when the gate has no other work:
    /// that is checked in full on what comes of main, and without it nobody would do that.
    async fn may_carry(&self, main: &str, active: &[GateAttemptRow]) -> Result<bool, GateError> {
        if self.gate.committer.classify_main(main).await? == MoveKind::External {
            return Ok(false);
        }
        let carried = active.iter().filter(|a| self.parting.trusts(a.id));
        let carried: HashSet<i64> = carried.map(|a| a.gate_id).collect();
        let open = self.gate.ctx.store.gate_open_entries(self.gate.ctx.run_id).await?;
        Ok(open.iter().any(|entry| !carried.contains(&entry.id)))
    }

    /// Something moved main under a batch. One of the run's own landings is no more than a second
    /// try for its members; anything else that keeps doing it keeps every batch from landing.
    async fn batch_moved(&mut self, kind: MoveKind, new_main: &str) {
        if kind == MoveKind::Sibling {
            return;
        }
        self.foreign_moves = self.foreign_moves.saturating_add(1);
        if self.foreign_moves.is_multiple_of(super::HOLD_AFTER) {
            let why = format!(
                "Main moved {} times while finished tasks were checked together, the last time to {}: something besides \
                 the gate moves main, and nothing can land as long as it goes on.",
                self.foreign_moves,
                repo::short_commit(new_main)
            );
            self.gate.event(andaime_store::Level::Warn, "gate", "main keeps moving".into(), why.clone()).await;
            self.gate.escalate("gate", why);
        }
    }

    /// Applies a finished batch runner's outcome: lands a ready batch, and otherwise ends it and
    /// decides what becomes of its members, which stay ready unless one is at fault.
    async fn handle_batch_done(&mut self, done: BatchDone) -> Result<(), GateError> {
        let batch_id = done.batch_id;
        let Some(batch) = self.gate.ctx.store.gate_batch(batch_id).await? else { return Ok(()) };
        if !batch.state.is_active() {
            return Ok(());
        }
        self.see_who_left(&batch).await?;
        let entries = self.gate.ctx.store.gate_batch_entries(batch_id).await?;
        match done.outcome {
            BatchOutcome::Ready { .. } => {
                let fresh = self.gate.ctx.store.gate_batch(batch_id).await?.unwrap_or(batch);
                if matches!(fresh.state, BatchState::Ready | BatchState::Landing) {
                    self.land_batch(&fresh, &entries).await?;
                }
            }
            BatchOutcome::Conflict { files } => self.batch_conflict(&batch, &entries, &files).await?,
            BatchOutcome::Failed { step, reason, cause } => {
                self.batch_failed(&batch, &entries, step, (&reason, cause), None).await?;
            }
            BatchOutcome::Parted { reason, rest } => {
                self.batch_failed(&batch, &entries, None, (&reason, "check"), Some(rest)).await?;
            }
            BatchOutcome::Stale { new_main } => {
                let kind = self.gate.committer.batch_lost_main(&batch, &new_main).await?;
                self.batch_moved(kind, &new_main).await;
            }
            BatchOutcome::WorkerGone(why) => {
                self.give_up_batch(&batch, &format!("worker_gone: {why}")).await?;
                self.batch_retry_after = Some(Instant::now() + super::RETRY_AFTER);
            }
            BatchOutcome::Infra(e) => {
                let why = e.to_string();
                tracing::warn!(batch = batch_id, error = %why, "the gate batch could not run");
                self.give_up_batch(&batch, &format!("infra: {why}")).await?;
                self.batch_avoids.clone_from(&batch.worker_id);
                self.batch_retry_after = Some(Instant::now() + super::RETRY_AFTER);
            }
            BatchOutcome::Paused | BatchOutcome::Stopped => {}
        }
        Ok(())
    }

    /// Decides what becomes of those that left `batch`, once for each. One that conflicts with main goes
    /// back to its agent. One that conflicts with members before it waits until these landed.
    async fn see_who_left(&mut self, batch: &GateBatchRow) -> Result<(), GateError> {
        for left in &batch.binding.left_out {
            let id = (batch.id, left.attempt_id);
            if self.left_out.contains(&id) {
                continue;
            }
            if left.with_main {
                self.conflicts_with_main(batch, (left.attempt_id, left.gate_id, &left.task_id), &left.files).await?;
            } else {
                self.clashed.insert(left.attempt_id, batch.base_sha.clone());
                if !left.files.is_empty() {
                    self.parting.clashed(left.attempt_id);
                    super::crowded::note(&self.gate.ctx, &left.task_id, &left.files, now_ms()).await;
                }
            }
            self.left_out.insert(id);
        }
        Ok(())
    }

    async fn conflicts_with_main(
        &mut self,
        batch: &GateBatchRow,
        member: (i64, i64, &str),
        files: &[String],
    ) -> Result<(), GateError> {
        let Some((attempt, entry, task)) = self.member_rows(member).await? else { return Ok(()) };
        let onto = (MAIN, batch.base_sha.as_str());
        let out = self.gate.committer.conflict((&attempt, &entry, &task), onto, files).await?;
        self.apply_unmerged(&entry, &task, &attempt, out).await
    }

    /// The only member of a batch conflicts with main.
    async fn batch_conflict(
        &mut self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        files: &[String],
    ) -> Result<(), GateError> {
        let Some(only) = entries.first() else {
            self.gate.committer.abort_batch(batch, "the batch has no entries").await?;
            return Ok(());
        };
        let reason = left_out::why(&left_out::leaves(&self.gate.ctx, only, &[], files.to_vec()).await?);
        self.gate.committer.abort_batch(batch, &format!("conflict: {reason}")).await?;
        self.conflicts_with_main(batch, (only.attempt_id, only.gate_id, &only.task_id), files).await
    }

    /// Ends a batch that did not pass, or could not go on, and decides what becomes of its members. `rest`: what
    /// their parts have to run, where that is known.
    async fn batch_failed(
        &mut self,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        step: Option<usize>,
        (reason, cause): (&str, &'static str),
        rest: Option<Rest>,
    ) -> Result<(), GateError> {
        let committer = std::sync::Arc::clone(&self.gate.committer);
        if matches!(cause, "check" | "done_test" | kept::BROKE) {
            let [only] = entries else {
                let parts = self.part(entries, reason).await?;
                let next = "each part of them is checked by itself until the one at fault is found";
                committer.fail_batch(batch, entries, reason, cause, next).await?;
                // What works on main is tried last: whatever broke that has passed all of the checks.
                let checked = if cause == kept::BROKE { Before::Checks } else { Before::Nothing };
                self.parting.part(parts, &rest.map_or(checked, Before::But));
                return Ok(());
            };
            committer.fail_batch(batch, entries, reason, cause, "it goes back to its agent").await?;
            self.parting.at_fault(only.attempt_id);
            let member = (only.attempt_id, only.gate_id, only.task_id.as_str());
            let Some((attempt, entry, task)) = self.member_rows(member).await? else { return Ok(()) };
            let next = "merge main into your branch, fix what fails, and finish again.";
            let mut reason = if cause == kept::BROKE {
                reason.to_owned() // it says what to do
            } else if groups::left(&attempt) {
                format!("{reason}\n\nThis check ran for the first time on your work, merged with main: {next}")
            } else {
                let passed_on = repo::short_commit(attempt.base_sha.as_deref().unwrap_or_default());
                format!(
                    "{reason}\n\nYour branch passed on main as it was at {passed_on}. What landed since then does not \
                     fit with it: {next}"
                )
            };
            reason.push_str(&super::rounds::remarks(&attempt.checks));
            let out = committer.unmerged(&attempt, &entry, &task, super::unmerged_cause(cause), &reason, None).await?;
            return self.apply_unmerged(&entry, &task, &attempt, out).await;
        }
        committer.abort_batch(batch, &format!("{cause}: {reason}")).await?;
        let member = step.and_then(|i| entries.get(i));
        match (cause, member) {
            ("task_branch_changed", Some(member)) => {
                let member = (member.attempt_id, member.gate_id, member.task_id.as_str());
                if let Some((attempt, ..)) = self.member_rows(member).await? {
                    committer.supersede(&attempt, cause, reason, MoveDelta::NONE, 0).await?;
                }
            }
            // The members before it brought its work along: once they landed, main has it.
            ("no_op_member", Some(member)) => {
                self.clashed.insert(member.attempt_id, batch.base_sha.clone());
            }
            ("worker_lost_checkout" | "worker_fault", _) => {
                if let Some(worker) = batch.worker_id.clone().filter(|w| !w.is_empty()) {
                    let rest = self.resting.fault(&worker, Instant::now());
                    tracing::warn!(%worker, minutes = rest.as_secs() / 60, cause, "a worker rests from the gate's work");
                }
            }
            ("red_main", _) => {
                let subject = entries.first().map_or("gate", |e| e.task_id.as_str());
                self.note_red_main(subject, reason).await;
                let main = &batch.base_sha;
                let mut red = self.red_batch.take().filter(|red| red.main == *main).unwrap_or_else(|| RedBatch {
                    main: main.clone(),
                    tries: 0,
                    tried: HashSet::new(),
                    until: None,
                });
                red.tried.extend(entries.iter().map(|e| e.attempt_id));
                // Batches side by side that find the same out are one try.
                if red.until.is_none_or(|at| at <= Instant::now()) {
                    red.tries = red.tries.saturating_add(1);
                    red.until = Some(Instant::now() + baseline_backoff(red.tries));
                }
                self.red_batch = Some(red);
            }
            // The next look finds out what moved. Should it find nothing, this keeps the gate from
            // trying the same thing without a pause.
            _ => self.batch_retry_after = Some(Instant::now() + ROOM_RETRY),
        }
        Ok(())
    }

    /// How a batch that failed is parted: from the one that was to repair it or that its output names, or in halves.
    async fn part(&self, entries: &[GateBatchEntryRow], reason: &str) -> Result<[Vec<i64>; 2], GateError> {
        let mut changed = Vec::new();
        for e in entries {
            let task = self.gate.ctx.store.task(&e.task_id).await?;
            changed.push(task.map_or_else(Vec::new, |t| {
                if t.data.actual_files.is_empty() { t.data.files } else { t.data.actual_files }
            }));
        }
        let ids = attempts_of(entries);
        let tasks: Vec<&str> = entries.iter().map(|e| e.task_id.as_str()).collect();
        // Who was to repair what fails, and did not, needs no guess.
        let repairs = chance::repairs(&self.gate.ctx, &tasks, reason).await;
        let named = repairs.or_else(|| guess::at_fault(reason, &changed)).and_then(|i| ids.get(i).copied());
        if let Some(one) = named {
            tracing::info!(attempt = one, "the output of the failed group names one of its members");
            // The others first: most likely they land.
            return Ok([ids.into_iter().filter(|id| *id != one).collect(), vec![one]]);
        }
        let (first, second) = ids.split_at(ids.len().div_ceil(2));
        Ok([first.to_vec(), second.to_vec()])
    }

    /// Tells the overseer, once for each main and check, that main fails a check by itself. The
    /// part of `reason` after "): " may differ from run to run.
    async fn note_red_main(&self, subject: &str, reason: &str) {
        let key = format!("baseline:{}", reason.split("): ").next().unwrap_or(reason));
        if self.gate.note_fault(&key) {
            let title = "gate.baseline_red_main".to_owned();
            self.gate.event(andaime_store::Level::Warn, subject, title, reason.to_owned()).await;
            self.gate.escalate("gate", format!("{subject}: {reason}"));
        }
    }

    /// A batch member's attempt, gate entry and task, while the attempt is active.
    async fn member_rows(
        &self,
        (attempt, gate, task): (i64, i64, &str),
    ) -> Result<Option<(GateAttemptRow, GateRow, TaskRow)>, GateError> {
        let store = &self.gate.ctx.store;
        let Some(attempt) = store.gate_attempt(attempt).await?.filter(|a| a.state.is_active()) else {
            return Ok(None);
        };
        let (Some(entry), Some(task)) = (store.gate_row(gate).await?, store.task(task).await?) else {
            return Ok(None);
        };
        Ok(Some((attempt, entry, task)))
    }

    /// Whether `attempt` became ready after the landing lane looked in this pass. It ends its task
    /// right after that, which begins the next pass.
    fn unseen(&self, attempt: &GateAttemptRow) -> bool {
        attempt.state == AttemptState::Ready && self.lane_saw.as_ref().is_some_and(|saw| !saw.contains(&attempt.id))
    }

    /// One look at the landing lane (see the module's notes): lands what may land without another
    /// check, and starts a batch with the rest, beside those that run.
    async fn land_ready(&mut self, kill: bool) -> Result<Lane, GateError> {
        self.lane_saw = None;
        if !self.pooled(kill) || self.paused_now().await {
            return Ok(Lane::Idle);
        }
        let run_id = self.gate.ctx.run_id;
        let batches = self.gate.ctx.store.active_gate_batches(run_id).await?;
        self.left_out.retain(|(id, _)| batches.iter().any(|batch| batch.id == *id));
        for batch in &batches {
            self.see_who_left(batch).await?;
        }
        let members = Self::members_of(&batches);
        let active = self.attempts_at_work().await?;
        let mut ready = self.ready_entries(&active).await?;
        self.lane_saw = Some(ready.iter().map(|r| r.attempt.id).collect());
        self.forget_all_but(&ready);
        ready.retain(|r| !members.contains(&r.attempt.id));
        let ready = self.may_land(ready).await?;
        if ready.is_empty() {
            return Ok(Lane::Idle);
        }
        let project = self.gate.project().to_owned();
        let Some(mut main) = self.gate.ctx.repos.rev(&project, MAIN).await? else { return Ok(Lane::Idle) };
        let here = |a: &GateAttemptRow, main: &str| a.base_sha.as_deref() == Some(main) && !groups::left(a);
        // Where something works for a customer, a change is tried on it before it lands: in a batch, also alone.
        let tried =
            batches.is_empty() && ready.iter().any(|r| here(&r.attempt, &main)) && kept::any(&self.gate.ctx).await;
        let mut rest = Vec::new();
        for r in ready {
            let a = &r.attempt;
            // A landing that was interrupted, one that changes nothing, or one whose main is there. Under
            // a batch main does not move for a single one: that goes with the next.
            let free = a.state == AttemptState::Landing || (here(a, &main) && !tried);
            if !batches.is_empty() || (!free && a.merged_sha != a.base_sha) {
                rest.push(r);
                continue;
            }
            match self.gate.committer.land_or_keep(a, &r.entry).await? {
                LandOutcome::Merged { .. } => {
                    self.parting.landed(&[a.id]);
                    main = self.gate.ctx.repos.rev(&project, MAIN).await?.unwrap_or(main);
                }
                LandOutcome::Paused => return Ok(Lane::Idle),
                _ => {}
            }
        }
        let mut rest = Box::pin(self.still_merge(rest, &main)).await?;
        // Those that wait for others are not needed yet, unless there is nothing else.
        if !batches.is_empty() || rest.iter().any(|r| !self.parting.waits(r.attempt.id)) {
            rest.retain(|r| !self.parting.waits(r.attempt.id));
        }
        if rest.is_empty() {
            return Ok(Lane::Idle);
        }
        self.red_batch.take_if(|red| red.main != main);
        // Nothing is put beside a batch on a main that fails by itself: it would only fail there too.
        let red = self.red_batch.as_ref().is_some_and(|red| !batches.is_empty() || red.holds(&rest));
        let hurry = !self.hurry(&rest, &main).is_empty();
        let full = batches.len() >= LANES && !hurry;
        if red || self.batch_retry_after.is_some_and(|at| at > Instant::now()) || full {
            return Ok(Lane::Idle);
        }
        // Asked before anything is read from the repository: this may be the answer for minutes.
        let known = rest.iter().any(|r| self.parting.carries(r.attempt.id) || self.parting.is_part(r.attempt.id));
        let running = active.iter().filter(|a| a.state == AttemptState::Running).count();
        let taken = running.saturating_add(Self::at_work(&batches).count());
        let cap = self.places(kill, taken);
        let long = rest.iter().any(|r| groups::left(&r.attempt));
        let coming = if known || hurry {
            Coming::Nobody
        } else if !batches.is_empty() && self.queue_for(cap.saturating_sub(taken)).await? {
            Coming::Queue
        } else if running > 0 || (!long && !batches.is_empty() && !kept::has_room()) {
            // Without room for one more trial of what works, a batch would only wait for that, with nobody new in it.
            Coming::Some
        } else {
            Coming::Nobody
        };
        let gathers = groups::gathers(&rest, self.group_size, coming, now_ms());
        if gathers && (long || kept::any(&self.gate.ctx).await) {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
            return Ok(Lane::Idle);
        }
        // The first batch, a full one, a part, what is carried and what is urgent take the next room. Any
        // other takes only what nobody else needs.
        let waiting = batches.is_empty() || known || hurry || rest.len() >= self.group_size;
        let waiting = if waiting { Lane::Waiting } else { Lane::Idle };
        if taken >= cap {
            return Ok(waiting);
        }
        // What waits to be checked by itself is who fills the next groups. Seen live: parts of groups that had failed,
        // one or two changes each, held all places for an hour. 54 changes waited for a check of minutes, so each
        // group of twenty minutes that followed was as small, and that did not end by itself.
        let groups = Self::at_work(&batches).count();
        if groups > 0 && !hurry && groups >= cap.saturating_sub(cap / 2) && self.queue_for(1).await? {
            return Ok(Lane::Idle);
        }
        let rest = self.still_good(rest, &main).await?;
        self.group_size = groups::size(&self.gate.ctx, self.batch_size).await;
        if self.parting.trusts_any() && !self.may_carry(&main, &active).await? {
            self.parting.trust_nobody();
        }
        let (members, spares) = self.next_batch(&rest, &main, !batches.is_empty());
        if self.red_batch.as_ref().is_some_and(|red| red.holds(&members)) {
            return Ok(Lane::Idle);
        }
        let ids: Vec<i64> = members.iter().map(|r| r.attempt.id).collect();
        let whole = self.parting.before(&ids) == Before::Nothing;
        let lane = self.start_batch((&members, &spares), &active, &batches, &main).await?;
        if lane == Lane::Started {
            self.began(kill, taken);
        }
        if lane == Lane::Started && whole {
            self.parting.checked_in_full(&ids);
        }
        Ok(if lane == Lane::Waiting { waiting } else { lane })
    }

    /// Whether the entries that wait for an attempt would take all of `places`, and one at the least.
    async fn queue_for(&self, places: usize) -> Result<bool, GateError> {
        let ctx = &self.gate.ctx;
        let mut left = places.max(1);
        for entry in ctx.store.gate_waiting_entries(ctx.run_id).await? {
            if self.retry_after.get(&entry.id).is_some_and(|at| *at > Instant::now()) {
                continue;
            }
            let Some(task) = ctx.store.task(&entry.task_id).await? else { continue };
            if below::waits(ctx, &task, self.red_below.get(&entry.id)).await? {
                continue;
            }
            left = left.saturating_sub(1);
            if left == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Forgets what is known of attempts that are not `ready` any more.
    fn forget_all_but(&mut self, ready: &[ReadyEntry]) {
        let there = |id: &i64| ready.iter().any(|r| r.attempt.id == *id);
        self.clashed.retain(|id, _| there(id));
        self.with_main.keep(there);
        self.parting.keep(|id| there(&id));
    }

    /// Those of `ready` that may land. What was checked on work that is not on main yet waits for that
    /// (see [`below`]), and an attempt whose ground is gone ends.
    async fn may_land(&self, ready: Vec<ReadyEntry>) -> Result<Vec<ReadyEntry>, GateError> {
        let mut may_land = Vec::new();
        for r in ready {
            let Some((cause, why)) = below::moved(&r.task) else {
                may_land.push(r);
                continue;
            };
            match below::ground(&self.gate.ctx, &r.task, r.attempt.base_sha.as_deref().unwrap_or_default()).await? {
                Ground::Main => may_land.push(r),
                Ground::Lower(_) => {}
                Ground::Gone => {
                    self.gate.committer.supersede(&r.attempt, cause, &why, MoveDelta::NONE, 0).await?;
                }
            }
        }
        Ok(may_land)
    }

    /// Those of `ready` that merge with `main` as it is now, as far as that is known. The others go back to
    /// their agents, who need not wait for their turn to hear it.
    async fn still_merge(&mut self, ready: Vec<ReadyEntry>, main: &str) -> Result<Vec<ReadyEntry>, GateError> {
        let mut merge = Vec::new();
        for r in ready {
            let files = self.with_main.with_main(&self.gate.ctx, (&r.attempt, &r.task), main).await;
            if files.is_empty() {
                merge.push(r);
                continue;
            }
            let out = self.gate.committer.conflict((&r.attempt, &r.entry, &r.task), (MAIN, main), &files).await?;
            self.apply_unmerged(&r.entry, &r.task, &r.attempt, out).await?;
        }
        Ok(merge)
    }

    /// The ready (or landing) attempts with their entry and task, in the order they land.
    async fn ready_entries(&self, active: &[GateAttemptRow]) -> Result<Vec<ReadyEntry>, GateError> {
        let store = &self.gate.ctx.store;
        let mut ready = Vec::new();
        for attempt in active.iter().filter(|a| matches!(a.state, AttemptState::Ready | AttemptState::Landing)) {
            let Some(entry) = store.gate_row(attempt.gate_id).await? else { continue };
            let Some(task) = store.task(&attempt.task_id).await? else { continue };
            if entry.state == GateState::Checking && task.state == TaskState::Gate {
                ready.push(ReadyEntry { attempt: attempt.clone(), entry, task });
            }
        }
        ready.sort_by_key(|r| landing_order(&r.attempt, &r.task));
        Ok(ready)
    }

    /// Those of `ready` whose checks still say something about what would land on `main`. The others are
    /// superseded, and their entries start over.
    async fn still_good(&mut self, ready: Vec<ReadyEntry>, main: &str) -> Result<Vec<ReadyEntry>, GateError> {
        let project = self.gate.project().to_owned();
        let committer = std::sync::Arc::clone(&self.gate.committer);
        let mut good = Vec::new();
        for r in ready {
            let branch = repo::task_branch(&r.task);
            let repos = &self.gate.ctx.repos;
            let head = r.attempt.task_head_sha.as_deref().unwrap_or_default();
            let base = r.attempt.base_sha.as_deref().unwrap_or_default();
            let none = MoveDelta::NONE;
            if repo::plan_fingerprint(&self.gate.ctx.settings, &r.task) != r.attempt.plan_fp {
                let why = "the check plan changed after the attempt passed";
                committer.supersede(&r.attempt, "plan_changed", why, none, 0).await?;
            } else if repos.rev(&project, &branch).await?.as_deref() != Some(head) {
                let why = format!("the task branch {branch} moved after the attempt passed");
                committer.supersede(&r.attempt, "task_branch_changed", &why, none, 0).await?;
            } else if !super::attempt::base_on_main(repos, &project, Some(main), base).await? {
                let (cause, why) = move_cause(MoveKind::External, &r.task.id, main);
                committer.supersede(&r.attempt, cause, &why, MoveDelta::of(MoveKind::External), 0).await?;
                self.after_move(&r.entry, &r.task, r.attempt.id, MoveKind::External).await?;
            } else if repos.is_ancestor(&project, head, main).await? {
                // Another branch brought its commits along: its entry ends without an attempt.
                committer.supersede(&r.attempt, "already_on_main", "main has its commits already", none, 0).await?;
            } else {
                good.push(r);
            }
        }
        Ok(good)
    }

    /// The most urgent of `ready` that can be checked on `base` now, if anything is urgent. After a batch
    /// of them failed, only those of one part.
    fn hurry(&self, ready: &[ReadyEntry], base: &str) -> Vec<i64> {
        let can = |r: &&ReadyEntry| {
            let id = r.attempt.id;
            urgent(&r.task)
                && self.clashed.get(&id).is_none_or(|on| on != base)
                && !self.red_batch.as_ref().is_some_and(|red| red.tried.contains(&id))
        };
        let can: Vec<&ReadyEntry> = ready.iter().filter(can).collect();
        let Some(first) = can.first() else { return Vec::new() };
        let with = |r: &&&ReadyEntry| {
            urgency(&r.task) == urgency(&first.task) && self.parting.together(r.attempt.id, first.attempt.id)
        };
        can.iter().filter(with).map(|r| r.attempt.id).collect()
    }

    /// The members of the next batch on `base`, from `ready` in landing order: all that is carried, or
    /// else what is urgent, or else a part of a batch that failed, or else what is new. `beside`: another
    /// batch runs already.
    /// Then those that may take the place of a member that does not fit, for what is new alone: a part and
    /// what is urgent are checked by themselves, and what is carried is all there is of it.
    fn next_batch(&self, ready: &[ReadyEntry], base: &str, beside: bool) -> (Vec<ReadyEntry>, Vec<ReadyEntry>) {
        // On a main that fails by itself the parts wait: what repairs it may be among the others, and the one
        // at fault would hide that.
        let is_part = |r: &ReadyEntry| self.parting.is_part(r.attempt.id);
        let hurry = if self.parting.carries_any() { Vec::new() } else { self.hurry(ready, base) };
        let first = if !hurry.is_empty() {
            hurry
        } else if self.red_batch.is_some() && !ready.iter().all(is_part) {
            Vec::new()
        } else {
            self.parting.next(&ready.iter().map(|r| r.attempt.id).collect::<Vec<_>>())
        };
        let new = first.is_empty();
        let mut most = if new { self.group_size } else { first.len() };
        let of = |r: &&ReadyEntry| if new { !is_part(r) } else { first.contains(&r.attempt.id) };
        let mut pool: Vec<&ReadyEntry> = ready.iter().filter(of).collect();
        // What clashed with other members on this very base lets them go first, and then leads. When
        // nothing else is left, one goes alone: the same batch would only clash again. But as long as the
        // others are checked, they may land, and it would have been checked for nothing.
        let clashed_here = |r: &&ReadyEntry| self.clashed.get(&r.attempt.id).is_some_and(|on| on == base);
        let mut spare = if new { most } else { 0 };
        if pool.iter().all(clashed_here) {
            (most, spare) = (1, 0);
            if new && beside {
                return (Vec::new(), Vec::new());
            }
        } else {
            pool.retain(|r| !clashed_here(r));
        }
        let tried = |r: &ReadyEntry| self.red_batch.as_ref().is_some_and(|red| red.tried.contains(&r.attempt.id));
        pool.sort_by_key(|r| (tried(r), !self.clashed.contains_key(&r.attempt.id)));
        let pool: Vec<ReadyEntry> = pool.into_iter().cloned().collect();
        let picks = select_batch(&pool, most.saturating_add(spare), self.gate.ctx.settings.lease_policy);
        let mut members: Vec<ReadyEntry> = picks.into_iter().filter_map(|i| pool.get(i).cloned()).collect();
        let spares = members.split_off(most.min(members.len()));
        (members, spares)
    }

    /// Creates a batch of `members` on `base`, with `spares` for those that do not fit, and spawns its
    /// runner, if a worker has room for it beside `batches`.
    async fn start_batch(
        &mut self,
        (members, spares): (&[ReadyEntry], &[ReadyEntry]),
        active: &[GateAttemptRow],
        batches: &[GateBatchRow],
        base: &str,
    ) -> Result<Lane, GateError> {
        if members.is_empty() {
            return Ok(Lane::Idle);
        }
        let run_id = self.gate.ctx.run_id;
        let tasks = self.gate.ctx.store.open_tasks(run_id).await?;
        let agents = self.gate.ctx.store.agents(run_id).await?;
        let working = self.gate.live.working_on();
        let mut workers = self.build_worker_views(active, false).await?;
        Self::seat_batches(&mut workers, batches);
        let online: HashSet<String> = workers.iter().map(|w| w.id.clone()).collect();
        let reserve = reserve_for(&tasks, &agents, &working, &online, self.gate.ctx.settings.lease_policy);
        // What is urgent takes the room that is kept for agents too.
        let hurry = members.iter().all(|r| urgent(&r.task));
        let needed = if hurry { 1 } else { reserve.saturating_add(1) };
        let avoid = self.batch_avoids.as_deref();
        let Some(worker) = group_host(&workers, needed, avoid).map(|w| w.id.clone()) else {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
            // Where every worker has a group, no slot is kept free for another one, unless it is urgent and
            // there would be room once the attempts beside that group end.
            let room = |w: &WorkerView| w.takes_group() || (hurry && w.could_take_group());
            return Ok(if workers.iter().any(room) { Lane::Waiting } else { Lane::Idle });
        };
        let new_entry = |(rank, r): (usize, &ReadyEntry)| NewGateBatchEntry {
            gate_id: r.entry.id,
            attempt_id: r.attempt.id,
            task_id: r.task.id.clone(),
            rank: u32::try_from(rank).unwrap_or(u32::MAX),
        };
        let new_entries: Vec<NewGateBatchEntry> = members.iter().enumerate().map(new_entry).collect();
        let spares: Vec<NewGateBatchEntry> = spares.iter().enumerate().map(new_entry).collect();
        let plan_fp = repo::batch_plan_fingerprint(&self.gate.ctx.settings);
        let prefix = format!("gate-batches/{}/", self.gate.project());
        let store = &self.gate.ctx.store;
        let name = repo::new_ulid();
        let made = store.create_gate_batch(run_id, base, &plan_fp, &worker, &prefix, &name, &new_entries).await?;
        let Some(batch) = made else {
            // Refused: a member moved since it was read. Another look reads it again.
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
            return Ok(Lane::Idle);
        };
        if !spares.is_empty() {
            store.gate_batch_spares(batch.id, &spares).await?;
        }
        let entries = store.gate_batch_entries(batch.id).await?;
        self.gate.metrics.record_batch_started();
        self.spawn_batch(batch, entries);
        Ok(Lane::Started)
    }

    /// Finalizes books for legacy post-CAS `checking` entries (an older controller moved main
    /// and stopped before the books): no active attempt, `commit_sha` already on main. Runs under
    /// the landing lock so a concurrent pause write orders before or after the books.
    async fn recover_legacy(&mut self) -> Result<(), GateError> {
        let _guard = self.gate.control.lock().await;
        if self.paused_now().await {
            return Ok(());
        }
        let run_id = self.gate.ctx.run_id;
        let waiting = self.gate.ctx.store.gate_waiting_entries(run_id).await?;
        for entry in waiting {
            if entry.state != GateState::Checking || entry.commit_sha.is_none() {
                continue;
            }
            let Some(task) = self.gate.ctx.store.task(&entry.task_id).await? else { continue };
            self.gate.recover_legacy_post_cas(&entry, &task).await?;
        }
        Ok(())
    }

    /// Claims waiting entries into free slots (up to the effective cap), handling entries whose
    /// task or branch is gone first without creating an attempt.
    async fn fill_slots(&mut self, kill: bool) -> Result<(), GateError> {
        if self.paused_now().await {
            return Ok(());
        }
        let run_id = self.gate.ctx.run_id;
        let project = self.gate.project().to_owned();
        let active = self.attempts_at_work().await?;
        let batches = self.gate.ctx.store.active_gate_batches(run_id).await?;
        // Running attempts and batches occupy slots; what is ready holds none (and no worker).
        // One that became ready after the landing lane looked keeps its slot until the next look:
        // the lane may need it.
        let holding = active.iter().filter(|a| a.state == AttemptState::Running || self.unseen(a)).count();
        let taken = holding.saturating_add(Self::at_work(&batches).count());
        let cap = self.places(kill, taken);
        let room = cap.saturating_sub(taken);
        if room == 0 {
            // A worker may have room for one more by then.
            self.room_retry = self.room_retry.or_else(|| Some(Instant::now() + MORE_EVERY));
            return Ok(());
        }
        let free = Self::free_slots_for(&active, taken, cap);
        if free.is_empty() {
            return Ok(());
        }
        let waiting = self.gate.ctx.store.gate_waiting_entries(run_id).await?;
        if waiting.is_empty() {
            return Ok(());
        }
        let tasks = self.gate.ctx.store.open_tasks(run_id).await?;
        let main = self.gate.ctx.repos.rev(&project, MAIN).await?;
        self.forget_red_main(main.as_deref());
        self.prechecked.retain(|id, _| waiting.iter().any(|entry| entry.id == *id));
        self.red_below.retain(|id, _| waiting.iter().any(|entry| entry.id == *id));
        let mut selectable: Vec<(GateRow, TaskRow)> = Vec::new();
        for entry in waiting {
            let Some(task) = tasks.iter().find(|t| t.id == entry.task_id).cloned() else {
                // Not among the open ones: closed meanwhile (nothing to claim), or really gone.
                if self.gate.ctx.store.task(&entry.task_id).await?.is_none() {
                    self.gate
                        .ctx
                        .store
                        .gate_update(entry.id, GateState::SentBack, &[], "the task no longer exists", None)
                        .await?;
                    self.gate.ctx.emit(RunEvent::Gate);
                }
                continue;
            };
            if below::waits(&self.gate.ctx, &task, self.red_below.get(&entry.id)).await?
                || self.ended_unclaimed(&entry, &task, main.as_deref()).await?
            {
                continue;
            }
            selectable.push((entry, task));
        }
        if selectable.is_empty() {
            return Ok(());
        }
        if self.gate.audit_away().await.is_some() {
            // Nothing tells the gate when the model is back; the maintenance pass looks again.
            return Ok(());
        }
        let agents = self.gate.ctx.store.agents(run_id).await?;
        let paused_agents = paused_ids(&agents);
        let working = self.gate.live.working_on();
        let serial = cap <= 1;
        let now = now_ms();
        let entries: Vec<GateRow> = selectable.iter().map(|(entry, _)| entry.clone()).collect();
        let promoted: HashSet<i64> = if serial { HashSet::new() } else { self.retry_promoted.clone() };
        let mut ranked = rank_waiting(&entries, &tasks, &promoted, now, !serial, self.gate.ctx.settings.lease_policy);
        // What cannot land yet takes the room that nothing else needs.
        ranked.sort_by_key(|r| ahead::waits(&r.task, &tasks));
        if serial
            && let Some(checking) = entries.iter().filter(|g| g.state == GateState::Checking).min_by_key(|g| g.id)
            && let Some(pos) = ranked.iter().position(|r| r.entry.id == checking.id)
            && pos > 0
        {
            let head = ranked.remove(pos);
            ranked.insert(0, head);
        }
        let retry_blocked: HashSet<i64> =
            self.retry_after.iter().filter(|(_, at)| **at > Instant::now()).map(|(id, _)| *id).collect();
        // An entry cooling down after a non-task failure must not head-of-line block the other
        // entries: in serial selection only the head is tried, so rotate backoff entries behind
        // the rest. When every entry is cooling down the head stays retry-blocked.
        if serial && !retry_blocked.is_empty() && ranked.len() > 1 {
            let old = std::mem::take(&mut ranked);
            let (mut eligible, cooling): (Vec<RankedEntry>, Vec<RankedEntry>) =
                old.into_iter().partition(|entry| !retry_blocked.contains(&entry.entry.id));
            if eligible.is_empty() {
                ranked = cooling;
            } else {
                eligible.extend(cooling);
                ranked = eligible;
            }
        }
        let mut workers = self.build_worker_views(&active, serial).await?;
        Self::seat_batches(&mut workers, &batches);
        let now = now_ms();
        let running: Vec<(&str, i64)> = active
            .iter()
            .filter(|a| a.state == AttemptState::Running)
            .map(|a| (a.worker_id.as_deref().unwrap_or_default(), now.saturating_sub(a.created_at)))
            .collect();
        if leave_busy(&mut workers, &running) {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
        }
        let settings = self.gate.ctx.settings.clone();
        let online: HashSet<String> = workers.iter().map(|w| w.id.clone()).collect();
        let reserve = reserve_for(&tasks, &agents, &working, &online, settings.lease_policy);
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused_agents,
            working: &working,
            policy: settings.lease_policy,
            workers: &workers,
            free_slots: &free,
            reserve,
            serial,
            retry_blocked: &retry_blocked,
            pooled: self.pooled(kill),
        };
        let outcome = select_entries(&input, |task| call_width_for(settings.done_test.as_deref(), task));
        self.gate.metrics.record_selection(&outcome.skips);
        if outcome.skips.iter().any(|(_, why)| matches!(why, SkipReason::WorkerHeadroom | SkipReason::WorkerCapacity)) {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
        }
        for pick in outcome.picks.into_iter().take(room) {
            // The pause may have been recorded while selection was running: never claim a new
            // attempt (row, branch, slot and lease) while the run is paused.
            if self.paused_now().await {
                break;
            }
            let Some(ranked_entry) = ranked.get(pick.entry_index) else { continue };
            let entry = ranked_entry.entry.clone();
            let task = ranked_entry.task.clone();
            // Its branch may have moved since it was checked: an attempt is worth one more look.
            if let Some(seen) = self.prechecked.remove(&entry.id)
                && self.gate.ctx.repos.rev(&project, &repo::task_branch(&task)).await?.as_deref() != Some(&*seen.head)
                && self.ended_unclaimed(&entry, &task, main.as_deref()).await?
            {
                continue;
            }
            let attempt_no = self.gate.ctx.store.gate_attempt_next_no(entry.id).await?;
            let ulid = repo::new_ulid();
            let dir = repo::attempt_dir(&project, entry.id, attempt_no, &ulid);
            let branch = repo::gate_branch(&task, &entry, attempt_no);
            let plan_fp = repo::plan_fingerprint(&settings, &task);
            let env_tag = self
                .gate
                .exec
                .worker_info(&pick.worker)
                .map(|w| env_from_worker(&project, &w).tag())
                .unwrap_or_default();
            let latest = self.gate.ctx.store.latest_gate_attempt(entry.id).await?;
            let carry = carry_for_next(latest.as_ref());
            let Some(attempt) = self
                .gate
                .ctx
                .store
                .claim_gate_attempt(
                    entry.id,
                    attempt_no,
                    pick.slot,
                    &pick.worker,
                    &dir,
                    &branch,
                    &plan_fp,
                    &env_tag,
                    carry,
                )
                .await?
            else {
                continue;
            };
            self.retry_promoted.remove(&entry.id);
            self.retry_after.remove(&entry.id);
            self.gate.last_worker = Some(pick.worker);
            self.gate.metrics.record_attempt_started();
            self.gate.ctx.emit(RunEvent::Gate);
            self.spawn_attempt(attempt, entry, task);
            self.began(kill, taken);
        }
        Ok(())
    }

    /// Whether a waiting entry ended without an attempt: its branch is gone, empty or merged, or
    /// its done-test is no command. The branch is not looked at again while main is where it was
    /// when the branch was found good; a claim looks once more.
    async fn ended_unclaimed(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        main: Option<&str>,
    ) -> Result<bool, GateError> {
        if self.prechecked.get(&entry.id).is_none_or(|seen| Some(seen.main.as_str()) != main) {
            self.prechecked.remove(&entry.id);
            match self.gate.precheck_waiting_branch(entry, task, &repo::task_branch(task)).await? {
                Precheck::Ended(_) => return Ok(true),
                Precheck::Open(Some(check)) => {
                    self.prechecked.insert(entry.id, check);
                }
                Precheck::Open(None) => {}
            }
        }
        self.gate.refuse_bad_done_test(entry, task).await
    }

    /// Ends the back-off of entries whose check failed on an older main: on this one it may pass.
    fn forget_red_main(&mut self, main: Option<&str>) {
        let retry_after = &mut self.retry_after;
        self.red_main.retain(|entry, red| {
            let still = Some(red.main.as_str()) == main;
            if !still {
                retry_after.remove(entry);
            }
            still
        });
    }

    /// Counts the batches at work among what their workers check.
    fn seat_batches(workers: &mut [WorkerView], batches: &[GateBatchRow]) {
        for batch in Self::at_work(batches) {
            let on = batch.worker_id.as_deref();
            if let Some(host) = workers.iter_mut().find(|w| Some(w.id.as_str()) == on) {
                host.seat_group();
            }
        }
    }

    async fn build_worker_views(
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

    async fn handle_done(&mut self, done: AttemptDone) -> Result<(), GateError> {
        let handle = done.handle;
        self.handles.remove(&handle.attempt_id);
        let Some(attempt) = self.gate.ctx.store.gate_attempt(handle.attempt_id).await? else {
            return Ok(());
        };
        if let AttemptOutcome::Told { late } = &done.outcome {
            return self.gate.told_late(&attempt, late.as_deref()).await;
        }
        if !attempt.state.is_active() {
            return Ok(());
        }
        let Some(entry) = self.gate.ctx.store.gate_row(handle.gate_id).await? else {
            self.gate
                .committer
                .supersede(&attempt, "orphaned", "the gate entry no longer exists", MoveDelta::NONE, 0)
                .await?;
            return Ok(());
        };
        let Some(task) = self.gate.ctx.store.task(&entry.task_id).await? else {
            self.gate
                .committer
                .supersede(&attempt, "orphaned", "the task no longer exists", MoveDelta::NONE, 0)
                .await?;
            return Ok(());
        };
        match done.outcome {
            AttemptOutcome::Ready { .. } => {
                let batch_active = self.gate.ctx.store.active_gate_batch(self.gate.ctx.run_id).await?.is_some();
                if self.pooled(self.last_kill) || batch_active {
                    // It lands through the landing lane, or after the batch that was running when
                    // the parallel switch was turned off.
                    self.gate.ctx.emit(RunEvent::Gate);
                } else {
                    let out = self.gate.committer.land(&attempt, &entry, &task).await?;
                    self.apply_land(&entry, &task, &attempt, out).await?;
                }
            }
            AttemptOutcome::Conflict { base, onto, files } => {
                let out = self.gate.committer.conflict((&attempt, &entry, &task), (&onto, &base), &files).await?;
                self.apply_unmerged(&entry, &task, &attempt, out).await?;
            }
            AttemptOutcome::SentBack { reason, cause, .. } => {
                let cause = super::unmerged_cause(cause);
                let out = self.gate.committer.unmerged(&attempt, &entry, &task, cause, &reason, None).await?;
                self.apply_unmerged(&entry, &task, &attempt, out).await?;
            }
            AttemptOutcome::Held { reason, .. } => {
                let out = self
                    .gate
                    .committer
                    .unmerged(&attempt, &entry, &task, UnmergedCause::AuditNoVerdict, &reason, None)
                    .await?;
                self.apply_unmerged(&entry, &task, &attempt, out).await?;
            }
            AttemptOutcome::Stale { .. } => {
                let new_main = self.gate.ctx.repos.rev(self.gate.project(), MAIN).await?.unwrap_or_default();
                let kind = self.gate.committer.classify_main(&new_main).await?;
                let (cause, reason) = move_cause(kind, &task.id, &new_main);
                self.gate.committer.supersede(&attempt, cause, &reason, MoveDelta::of(kind), 0).await?;
                self.after_move(&entry, &task, attempt.id, kind).await?;
            }
            AttemptOutcome::WorkerGone(why) => {
                let worker = attempt.worker_id.clone().unwrap_or_default();
                let prefix = super::attempt_exec_prefix(&task.id, entry.id, attempt.attempt_no);
                let _ = self.gate.exec.abandon_prefix(&worker, &prefix, &why).await;
                self.gate.committer.supersede(&attempt, "worker_gone", &why, MoveDelta::NONE, 0).await?;
            }
            AttemptOutcome::Infra(e) => {
                let why = e.to_string();
                let row = self.gate.committer.supersede(&attempt, "infra", &why, MoveDelta::NONE, 1).await?;
                let failures = row.as_ref().map_or(1, |r| r.failures);
                self.gate.metrics.record_failure_class(super::failure::FailureClass::WorkerInfra.as_str());
                self.gate
                    .event(
                        andaime_store::Level::Warn,
                        &task.id,
                        format!("The gate could not check {}", task.id),
                        why.clone(),
                    )
                    .await;
                if !self.gate.hold_after_infra(&entry, &task, failures, &why).await? {
                    self.retry_after.insert(entry.id, Instant::now() + super::RETRY_AFTER);
                }
            }
            AttemptOutcome::Wait(why) => {
                tracing::info!(%why, "the merge gate waits");
                self.retry_after.insert(entry.id, Instant::now() + super::RETRY_AFTER);
            }
            AttemptOutcome::Paused | AttemptOutcome::Stopped | AttemptOutcome::Told { .. } => {}
            AttemptOutcome::Superseded { cause, reason } => {
                let worker_fault = cause == "worker_fault" || cause == "worker_lost_checkout";
                if attempt.state.is_active() {
                    self.gate
                        .committer
                        .supersede(&attempt, cause, &reason, MoveDelta::NONE, u32::from(cause == "infra"))
                        .await?;
                }
                let class = super::failure::class_of(cause);
                self.gate.metrics.record_failure_class(class.as_str());
                if worker_fault {
                    if let Some(worker) = attempt.worker_id.as_deref().filter(|w| !w.is_empty()) {
                        let rest = self.resting.fault(worker, Instant::now());
                        tracing::warn!(
                            worker,
                            minutes = rest.as_secs() / 60,
                            cause,
                            "a worker rests from the gate's work"
                        );
                    }
                    self.retry_after.insert(entry.id, Instant::now() + super::RETRY_AFTER);
                } else if cause == "baseline_red_main" {
                    // The configured check fails on main too: never charged to the task; the entry
                    // stays in the gate and retries after a backoff.
                    self.note_red_main(&task.id, &reason).await;
                    let main = attempt.base_sha.clone().unwrap_or_default();
                    let red = self.red_main.entry(entry.id).or_insert(RedMain { main: String::new(), tries: 0 });
                    if red.main != main {
                        *red = RedMain { main, tries: 0 };
                    }
                    red.tries = red.tries.saturating_add(1);
                    self.retry_after.insert(entry.id, Instant::now() + baseline_backoff(red.tries));
                } else if cause == below::FAILS {
                    self.red_below.insert(entry.id, attempt.base_sha.clone().unwrap_or_default());
                } else if matches!(cause, "audit_unavailable" | super::chance::EVERYBODYS) {
                    self.retry_after.insert(entry.id, Instant::now() + super::RETRY_AFTER);
                } else if class == super::failure::FailureClass::Environment {
                    // A configured check/done-test whose command cannot run in the environment:
                    // not charged to the task; back off and retry once the environment is fixed.
                    if self.gate.note_fault(&format!("env:{reason}")) {
                        self.gate
                            .event(
                                andaime_store::Level::Warn,
                                &task.id,
                                "gate.environment_fault".into(),
                                reason.clone(),
                            )
                            .await;
                        self.gate.escalate("gate", format!("{}: {reason}", task.id));
                    }
                    self.retry_after.insert(entry.id, Instant::now() + super::RETRY_AFTER);
                }
            }
        }
        Ok(())
    }

    async fn apply_land(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt: &andaime_store::GateAttemptRow,
        out: LandOutcome,
    ) -> Result<(), GateError> {
        match out {
            LandOutcome::Merged { .. }
            | LandOutcome::Paused
            | LandOutcome::Superseded { .. }
            | LandOutcome::Refused { .. } => Ok(()),
            LandOutcome::Stale { kind, .. } => self.after_move(entry, task, attempt.id, kind).await,
        }
    }

    async fn apply_unmerged(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt: &andaime_store::GateAttemptRow,
        out: UnmergedOutcome,
    ) -> Result<(), GateError> {
        match out {
            UnmergedOutcome::SentBack { .. } | UnmergedOutcome::Held { .. } | UnmergedOutcome::Superseded { .. } => {
                Ok(())
            }
            UnmergedOutcome::Stale { kind, .. } => self.after_move(entry, task, attempt.id, kind).await,
        }
    }

    async fn after_move(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        attempt_id: i64,
        kind: MoveKind,
    ) -> Result<(), GateError> {
        let serial = self.effective_cap(self.last_kill) <= 1;
        let step = self.gate.after_move(entry, task, attempt_id, kind, serial).await?;
        match step {
            Some(Step::Wait(_)) => {
                self.retry_after.insert(entry.id, Instant::now() + super::RETRY_AFTER);
            }
            Some(Step::Done) => {}
            _ => {
                if kind == MoveKind::Sibling {
                    self.retry_promoted.insert(entry.id);
                }
            }
        }
        Ok(())
    }

    async fn settle_if_idle(&mut self) -> Result<SettleEnd, GateError> {
        let run_id = self.gate.ctx.run_id;
        let open = self.gate.ctx.store.gate_open_entries(run_id).await?;
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await?;
        let active_batch = self.gate.ctx.store.active_gate_batch(run_id).await?;
        if !open.is_empty()
            || !active.is_empty()
            || active_batch.is_some()
            || !self.handles.is_empty()
            || !self.running.is_empty()
            || !self.batch_running.is_empty()
        {
            // Once it is idle again it settles at once, whatever an earlier try waited for.
            self.settle_wait = None;
            self.settle_due = true;
            return Ok(SettleEnd::Continue);
        }
        if !self.settle_due && self.settle_wait.is_none_or(|at| at > Instant::now()) {
            return Ok(SettleEnd::Continue);
        }
        self.settle_due = false;
        self.settle_wait = None;
        self.gate.metrics.record_settle_attempt();
        match self.gate.settle().await? {
            Settle::Done => Ok(SettleEnd::Done),
            Settle::Stopped => Ok(SettleEnd::Stopped),
            Settle::Idle => Ok(SettleEnd::Continue),
            Settle::Wait(why) => {
                tracing::info!(%why, "the check of main waits");
                self.settle_wait = Some(Instant::now() + super::RETRY_AFTER);
                Ok(SettleEnd::Continue)
            }
        }
    }

    async fn maintenance(&mut self, _kill: bool) -> Result<(), GateError> {
        if self.gate.ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let run_id = self.gate.ctx.run_id;
        let project = self.gate.project().to_owned();
        if self.last_cleanup.elapsed() >= self.cleanup_every {
            self.last_cleanup = Instant::now();
            let cancel = self.gate.ctx.shutdown.clone();
            self.cleanup_dirs(&cancel, false).await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            self.cleanup_batch_dirs(&cancel, false).await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            self.cleanup_legacy_dirs(&cancel).await?;
        }
        if self.gate.ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let open = self.gate.ctx.store.gate_open_entries(run_id).await?;
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await?;
        let active_batch = self.gate.ctx.store.active_gate_batch(run_id).await?;
        let idle = open.is_empty()
            && active.is_empty()
            && active_batch.is_none()
            && self.handles.is_empty()
            && self.running.is_empty()
            && self.batch_running.is_empty();
        if self.last_gc.elapsed() >= self.gc_every || (idle && !self.gc_clean_idle) {
            self.last_gc = Instant::now();
            self.gc_branches(&project).await?;
            if idle {
                self.gc_clean_idle = true;
            }
        }
        if !idle {
            self.gc_clean_idle = false;
        }
        Ok(())
    }

    /// Cleans terminal attempt/audit directories of the project (across runs) and the settle
    /// checkout queue. The scheduled pass honours the grace and visits one page of rows on
    /// eligible, cleanup-capable workers; rows that fail or are busy are cooled down so they
    /// cannot fill the page. The final pass (after `Settle::Done`) drains what is left of this
    /// run and any older rows, bypassing the grace: every attempt is terminal and the run is
    /// done, so no further call can use those checkouts.
    async fn cleanup_dirs(&mut self, cancel: &CancellationToken, final_pass: bool) -> Result<(), GateError> {
        let project = self.gate.project().to_owned();
        let mut eligible;
        let now_inst = Instant::now();
        self.cleanup_retry_after.retain(|_, until| *until > now_inst);
        let grace_ms = i64::try_from(self.dir_grace.as_millis()).unwrap_or(i64::MAX);
        let cutoff = if final_pass { i64::MAX } else { now_ms().saturating_sub(grace_ms) };
        let min_age = if final_pass { 0 } else { DIR_CLEAN_MIN_AGE_SECS };
        let limit = if final_pass { FINAL_CLEANUP_PAGE } else { CLEANUP_PAGE };
        let mut pages = 0;
        // The final pass visits each row at most once: failed or skipped ids are excluded from
        // later pages so the oldest failing rows cannot fill every page and starve later rows.
        let mut final_excluded: HashSet<i64> = HashSet::new();
        loop {
            if !final_pass && cancel.is_cancelled() {
                return Ok(());
            }
            eligible = self.gate.eligible();
            let capable: Vec<String> = eligible
                .iter()
                .filter(|w| !self.cleanup_unsupported.contains(*w) && self.gate.exec.supports_cleanup(w))
                .cloned()
                .collect();
            let exclude: Vec<i64> = if final_pass {
                final_excluded.iter().copied().collect()
            } else {
                // One whose task is back already may still run its checks there.
                self.cleanup_retry_after.keys().chain(self.handles.keys()).copied().collect()
            };
            let rows = self.gate.ctx.store.gate_attempts_to_clean(&project, &capable, &exclude, cutoff, limit).await?;
            let count = rows.len();
            if count == 0 {
                break;
            }
            let mut stopped = false;
            let mut tried_any = false;
            let excluded_before = final_excluded.len();
            for row in rows {
                if !final_pass && cancel.is_cancelled() {
                    return Ok(());
                }
                if final_pass && final_excluded.contains(&row.id) {
                    continue;
                }
                let Some(worker) = row.worker_id.clone() else {
                    if final_pass {
                        final_excluded.insert(row.id);
                    }
                    continue;
                };
                if self.cleanup_unsupported.contains(&worker) || !eligible.iter().any(|w| w == &worker) {
                    if final_pass {
                        final_excluded.insert(row.id);
                    }
                    continue;
                }
                if !self.gate.exec.supports_cleanup(&worker) {
                    if self.gate.eligible().iter().any(|w| w == &worker) {
                        self.cleanup_unsupported.insert(worker);
                    } else if !final_pass {
                        self.cleanup_retry_after.insert(row.id, Instant::now() + CLEANUP_RETRY);
                    }
                    if final_pass {
                        final_excluded.insert(row.id);
                    }
                    continue;
                }
                tried_any = true;
                let audit = repo::audit_dir(&project, row.gate_id, row.attempt_no);
                let mut done = true;
                for dir in [row.checkout_dir.clone(), audit] {
                    match self.gate.exec.clean_dir(&worker, &dir, min_age, cancel).await {
                        Ok(CleanOutcome::Cleaned | CleanOutcome::Missing) => {}
                        Ok(CleanOutcome::Refused(why)) => clean_refused(&worker, &dir, &why),
                        Ok(CleanOutcome::Unsupported) => {
                            if self.gate.eligible().iter().any(|w| w == &worker) {
                                self.cleanup_unsupported.insert(worker.clone());
                            }
                            done = false;
                            break;
                        }
                        Err(GateError::Stopped) => {
                            done = false;
                            stopped = true;
                            break;
                        }
                        Err(e) => {
                            tracing::debug!(worker = %worker, dir = %dir, error = %e, "could not clean a gate directory");
                            done = false;
                            break;
                        }
                    }
                }
                if done {
                    self.gate.ctx.store.attempt_mark_dir_clean(row.id).await?;
                } else if !stopped {
                    if final_pass {
                        final_excluded.insert(row.id);
                    } else {
                        self.cleanup_retry_after.insert(row.id, Instant::now() + CLEANUP_RETRY);
                    }
                }
            }
            if stopped || !final_pass {
                break;
            }
            pages += 1;
            let progressed = tried_any || final_excluded.len() > excluded_before;
            if count < limit as usize || pages >= FINAL_CLEANUP_PAGES || !progressed {
                break;
            }
        }
        // Settle checkouts queued when their check was replaced or the run ended, across every
        // run: an older or stopped run's queue has no scheduler of its own. Those of another project
        // keep their grace in the last pass too: that project may be at work.
        let queues = settle::all_cleanup_queues(&self.gate.ctx).await?;
        for (queue_run, queue) in queues {
            if queue.is_empty() {
                continue;
            }
            let mut done = Vec::new();
            let current_dir = settle::current_check_dir_for(&self.gate.ctx, queue_run).await?;
            let run_row = self.gate.ctx.store.run_by_id(queue_run).await?;
            let last = final_pass && run_row.as_ref().is_some_and(|r| r.project == project);
            let run_done = run_row.as_ref().is_some_and(|r| r.done_at.is_some());
            // A run the owner ended (`new_run`) never resumes; its checkouts are all stale.
            let run_ended = run_row.as_ref().is_some_and(|r| r.ended_at.is_some());
            for item in queue {
                if !final_pass && cancel.is_cancelled() {
                    break;
                }
                let aged = last || now_ms().saturating_sub(item.at) >= grace_ms;
                let is_current = !run_done && !run_ended && current_dir.as_deref() == Some(item.dir.as_str());
                if !aged || is_current {
                    continue;
                }
                if !eligible.iter().any(|w| w == &item.worker) || self.cleanup_unsupported.contains(&item.worker) {
                    continue;
                }
                if !self.gate.exec.supports_cleanup(&item.worker) {
                    if self.gate.eligible().iter().any(|w| w == &item.worker) {
                        self.cleanup_unsupported.insert(item.worker.clone());
                    }
                    continue;
                }
                let min_age = if last { 0 } else { DIR_CLEAN_MIN_AGE_SECS };
                match self.gate.exec.clean_dir(&item.worker, &item.dir, min_age, cancel).await {
                    Ok(CleanOutcome::Cleaned | CleanOutcome::Missing) => done.push(item),
                    Ok(CleanOutcome::Refused(why)) => {
                        clean_refused(&item.worker, &item.dir, &why);
                        done.push(item);
                    }
                    Ok(CleanOutcome::Unsupported) => {
                        if self.gate.eligible().iter().any(|w| w == &item.worker) {
                            self.cleanup_unsupported.insert(item.worker.clone());
                        }
                    }
                    Err(GateError::Stopped) => break,
                    Err(e) => {
                        tracing::debug!(worker = %item.worker, dir = %item.dir, error = %e, "could not clean a settle directory");
                    }
                }
            }
            settle::dirs_cleaned(&self.gate.ctx, queue_run, done).await?;
        }
        Ok(())
    }

    /// Cleans terminal batch checkouts (across runs): only batches whose state is terminal
    /// (`merged`, `failed`, `superseded`) are ever listed, so an active batch's directory is
    /// never deleted by age (audit P0-11). The scheduled pass honours the grace; the final pass
    /// after `Settle::Done` drains the rest.
    async fn cleanup_batch_dirs(&mut self, cancel: &CancellationToken, final_pass: bool) -> Result<(), GateError> {
        let project = self.gate.project().to_owned();
        let now_inst = Instant::now();
        self.batch_cleanup_retry_after.retain(|_, until| *until > now_inst);
        let grace_ms = i64::try_from(self.dir_grace.as_millis()).unwrap_or(i64::MAX);
        let cutoff = if final_pass { i64::MAX } else { now_ms().saturating_sub(grace_ms) };
        let min_age = if final_pass { 0 } else { DIR_CLEAN_MIN_AGE_SECS };
        let limit = if final_pass { FINAL_CLEANUP_PAGE } else { CLEANUP_PAGE };
        let mut final_excluded: HashSet<i64> = HashSet::new();
        let mut pages = 0;
        loop {
            if !final_pass && cancel.is_cancelled() {
                return Ok(());
            }
            let eligible = self.gate.eligible();
            let capable: Vec<String> = eligible
                .iter()
                .filter(|w| !self.cleanup_unsupported.contains(*w) && self.gate.exec.supports_cleanup(w))
                .cloned()
                .collect();
            let exclude: Vec<i64> = if final_pass {
                final_excluded.iter().copied().collect()
            } else {
                self.batch_cleanup_retry_after.keys().copied().collect()
            };
            let rows = self.gate.ctx.store.gate_batches_to_clean(&project, &capable, &exclude, cutoff, limit).await?;
            let count = rows.len();
            if count == 0 {
                break;
            }
            let mut stopped = false;
            let mut tried_any = false;
            let excluded_before = final_excluded.len();
            for row in rows {
                if !final_pass && cancel.is_cancelled() {
                    return Ok(());
                }
                if final_pass && final_excluded.contains(&row.id) {
                    continue;
                }
                let Some(worker) = row.worker_id.clone() else {
                    if final_pass {
                        final_excluded.insert(row.id);
                    }
                    continue;
                };
                if self.cleanup_unsupported.contains(&worker) || !eligible.iter().any(|w| w == &worker) {
                    if final_pass {
                        final_excluded.insert(row.id);
                    }
                    continue;
                }
                if !self.gate.exec.supports_cleanup(&worker) {
                    if self.gate.eligible().iter().any(|w| w == &worker) {
                        self.cleanup_unsupported.insert(worker);
                    } else if !final_pass {
                        self.batch_cleanup_retry_after.insert(row.id, Instant::now() + CLEANUP_RETRY);
                    }
                    if final_pass {
                        final_excluded.insert(row.id);
                    }
                    continue;
                }
                tried_any = true;
                match self.gate.exec.clean_dir(&worker, &row.checkout_dir, min_age, cancel).await {
                    Ok(CleanOutcome::Cleaned | CleanOutcome::Missing) => {
                        self.gate.ctx.store.gate_batch_mark_dir_clean(row.id).await?;
                    }
                    Ok(CleanOutcome::Refused(why)) => {
                        clean_refused(&worker, &row.checkout_dir, &why);
                        self.gate.ctx.store.gate_batch_mark_dir_clean(row.id).await?;
                    }
                    Ok(CleanOutcome::Unsupported) => {
                        if self.gate.eligible().iter().any(|w| w == &worker) {
                            self.cleanup_unsupported.insert(worker);
                        }
                        if final_pass {
                            final_excluded.insert(row.id);
                        } else {
                            self.batch_cleanup_retry_after.insert(row.id, Instant::now() + CLEANUP_RETRY);
                        }
                    }
                    Err(GateError::Stopped) => {
                        stopped = true;
                        break;
                    }
                    Err(e) => {
                        tracing::debug!(worker = %worker, dir = %row.checkout_dir, error = %e, "could not clean a batch directory");
                        if final_pass {
                            final_excluded.insert(row.id);
                        } else {
                            self.batch_cleanup_retry_after.insert(row.id, Instant::now() + CLEANUP_RETRY);
                        }
                    }
                }
            }
            if stopped || !final_pass {
                break;
            }
            pages += 1;
            let progressed = tried_any || final_excluded.len() > excluded_before;
            if count < limit as usize || pages >= FINAL_CLEANUP_PAGES || !progressed {
                break;
            }
        }
        Ok(())
    }

    async fn cleanup_legacy_dirs(&mut self, cancel: &CancellationToken) -> Result<(), GateError> {
        let run_id = self.gate.ctx.run_id;
        if cancel.is_cancelled() || !self.gate.ctx.store.gate_open_entries(run_id).await?.is_empty() {
            return Ok(());
        }
        let project = self.gate.project().to_owned();
        let dir = repo::gate_dir(&project);
        for worker in self.gate.eligible() {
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
    async fn final_cleanup(&mut self) {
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

    /// Deletes orphan gate branches: stale settle branches of runs without a stored check,
    /// batch step branches only when their batch row is terminal (or absent and their run is
    /// terminal), and attempt branches of any run of the project that no active attempt owns.
    /// Never deletes a branch an active attempt or an active batch owns (audit P2-6 / P0-11).
    async fn gc_branches(&mut self, project: &str) -> Result<(), GateError> {
        let branches = self.gate.ctx.repos.branches(project, "gate/").await?;
        let batch_prefix = format!("gate/batch.{project}.");
        for branch in branches {
            // Phase 2 short batch branch: gate/b.<batch_id>.<step>.<ulid>. Batch ids are global;
            // the batch row's state decides (missing row = orphan, safe to sweep).
            if let Some(rest) = branch.strip_prefix("gate/b.")
                && let Some(batch_id) = rest.split('.').next().and_then(|b| b.parse::<i64>().ok())
            {
                let keep = self.gate.ctx.store.gate_batch(batch_id).await?.is_some_and(|row| row.state.is_active());
                if !keep {
                    self.gate.delete_branch(&branch).await;
                }
                continue;
            }
            if branch.starts_with("gate/batch.") {
                if let Some(rest) = branch.strip_prefix(&batch_prefix)
                    && let Some(batch_run) = rest.split('.').next().and_then(|r| r.parse::<i64>().ok())
                {
                    // Blueprint-shaped batch branch: a known batch row's state decides; an
                    // unknown batch row is swept only when its run is terminal (done or ended).
                    let parts: Vec<&str> = rest.split('.').collect();
                    let row = match parts.get(1).and_then(|b| b.parse::<i64>().ok()) {
                        Some(batch_id) => self.gate.ctx.store.gate_batch(batch_id).await?,
                        None => None,
                    };
                    if let Some(row) = row {
                        if !row.state.is_active() {
                            self.gate.delete_branch(&branch).await;
                        }
                    } else {
                        let run = self.gate.ctx.store.run_by_id(batch_run).await?;
                        if run.is_some_and(|r| r.done_at.is_some() || r.ended_at.is_some()) {
                            self.gate.delete_branch(&branch).await;
                        }
                    }
                }
                continue;
            }
            if let Some(rest) = branch.strip_prefix("gate/main.") {
                let parts: Vec<&str> = rest.split('.').collect();
                let keep = match parts.first().and_then(|r| r.parse::<i64>().ok()) {
                    Some(run) => match self.gate.ctx.store.meta(&format!("main_check.{run}")).await? {
                        Some(text) => serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .and_then(|v| v.get("branch").and_then(|b| b.as_str()).map(|b| b == branch))
                            .unwrap_or(false),
                        None => false,
                    },
                    None => false,
                };
                if !keep {
                    self.gate.delete_branch(&branch).await;
                }
                continue;
            }
            let Some(rest) = branch.strip_prefix("gate/") else { continue };
            let parts: Vec<&str> = rest.split('.').collect();
            if parts.len() != 4 {
                continue;
            }
            let (Some(task_id), Some(entry_id)) = (parts.first(), parts.get(1).and_then(|p| p.parse::<i64>().ok()))
            else {
                continue;
            };
            let task_id = *task_id;
            let Some(row) = self.gate.ctx.store.gate_row(entry_id).await? else { continue };
            // Sweep terminal entries of older runs too (their scheduler exited); only a branch
            // whose entry names the parsed task is considered, and never while an attempt (of
            // any run) still owns the exact branch.
            if row.task_id != task_id {
                continue;
            }
            let active = self.gate.ctx.store.gate_attempt_branch_active(&branch).await?;
            if !active {
                self.gate.delete_branch(&branch).await;
            }
        }
        Ok(())
    }

    async fn log_metrics(&mut self, kill: bool) {
        let eligible = self.eligible_count();
        let room = self.worker_room();
        let cap = Self::effective_cap_for(self.parallelism, room, kill);
        let effective_batch = if self.pooled(kill) { self.batch_size } else { 1 };
        self.gate.metrics.set_limits(self.parallelism, eligible, self.batch_size, effective_batch);
        let clamped = self.parallelism > Self::effective_cap_for(self.parallelism, room, false);
        if clamped && !self.warned_worker_clamp {
            tracing::warn!(
                configured_parallelism = self.parallelism,
                eligible_workers = eligible,
                per_worker = self.per_worker(),
                effective_cap = cap,
                "gate parallelism clamped to what the eligible workers can check"
            );
            self.warned_worker_clamp = true;
        } else if !clamped {
            self.warned_worker_clamp = false;
        }
        let version = self.gate.metrics.version();
        let due = self.last_metrics_log.elapsed() >= self.metrics_every;
        if version == self.last_metrics_version && !due {
            return;
        }
        if due {
            self.last_metrics_log = Instant::now();
        }
        self.last_metrics_version = version;
        let run_id = self.gate.ctx.run_id;
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await.unwrap_or_default();
        let open = self.gate.ctx.store.gate_open_entries(run_id).await.unwrap_or_default();
        let queued = open.iter().filter(|g| g.state == GateState::Queued).count();
        let checking = open.iter().filter(|g| g.state == GateState::Checking).count();
        let ready_to_land =
            active.iter().filter(|a| matches!(a.state, AttemptState::Ready | AttemptState::Landing)).count();
        self.gate.metrics.set_gauges(queued, checking, ready_to_land);
        // Occupancy table counts running attempts only; ready attempts are reported separately.
        let running: Vec<GateAttemptRow> =
            active.iter().filter(|a| a.state == AttemptState::Running).cloned().collect();
        let table = SlotTable::from_active(&running, cap);
        let snapshot = self.gate.metrics.snapshot(&table);
        tracing::info!(metrics = ?snapshot, "gate tick");
        if due && let Ok(stats) = attempt_stats(&self.gate.ctx.store, run_id).await {
            tracing::info!(stats = ?stats, "gate attempt stats");
        }
    }
}

/// Notes a checkout the worker never removes. The caller treats it as cleaned: the same path is
/// refused for ever, and asking again every half minute only fills the worker's log.
fn clean_refused(worker: &str, dir: &str, why: &str) {
    tracing::warn!(%worker, %dir, %why, "the worker refuses to clean this directory: it is not asked again");
}

/// The ids of the agents that are paused or stopped.
fn paused_ids(agents: &[AgentRow]) -> HashSet<String> {
    let away = |a: &&AgentRow| matches!(a.state, AgentState::Paused | AgentState::Stopped);
    agents.iter().filter(away).map(|a| a.id.clone()).collect()
}

/// How long an entry waits after its `tries`-th attempt in a row that failed on the same main.
fn baseline_backoff(tries: u32) -> Duration {
    let doubled = 2u32.saturating_pow(tries.saturating_sub(1).min(16));
    BASELINE_RETRY_AFTER.saturating_mul(doubled).min(BASELINE_RETRY_MAX)
}

/// What to say when the project's done-test runs again after a check that already ran it: a check
/// answers for the done-test only when their commands are the same.
fn repeated_done_test(settings: &RunSettings) -> Option<String> {
    let done_test = settings.done_test.as_deref().map(str::trim).filter(|c| !c.is_empty())?;
    if settings.checks.iter().any(|c| c.command.trim() == done_test) {
        return None;
    }
    let check = settings.checks.iter().find(|c| c.command.contains(done_test))?;
    Some(format!(
        "the done-test runs again after the check `{}`: give both the same command to run it once",
        check.name
    ))
}

/// Tells the owner once in a while that every group of changes is checked twice, and what ends it. Only
/// the settings can, and what is wrong with them shows nowhere else: the gate is merely slow.
async fn say_twice_the_work(ctx: &RunCtx, hint: String) {
    const TITLE: &str = "The same tests run twice before anything lands";
    const AGAIN_AFTER_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    let since = now_ms().saturating_sub(AGAIN_AFTER_MS);
    if !matches!(ctx.store.notable_events_titled("run", since, TITLE).await, Ok(0)) {
        return;
    }
    let (level, subject) = (Level::Warn, ctx.settings.project.clone());
    let event = NewEvent { level, kind: "run", subject, title: TITLE.into(), detail: hint, link: "overview" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "could not tell the owner that the tests run twice");
    }
}

/// Whether an event can change what the gate does next: the queue, a task, the plan or the run.
/// Agents say something every few seconds, and none of it moves the gate.
fn concerns_gate(event: &RunEvent) -> bool {
    matches!(event, RunEvent::Gate | RunEvent::Run | RunEvent::Task { .. } | RunEvent::Plan)
}

/// Waits for an event that [`concerns_gate`], or for ever once no more can come.
async fn gate_event(events: &mut broadcast::Receiver<RunEvent>) {
    loop {
        match events.recv().await {
            Ok(event) if !concerns_gate(&event) => {}
            Ok(_) | Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }
}

/// Waits until `changed` says so after an event about the workers, or for ever once none can come.
async fn worker_change(workers: Option<&mut broadcast::Receiver<HubEvent>>, changed: impl Fn() -> bool) {
    let Some(workers) = workers else { return std::future::pending().await };
    loop {
        match workers.recv().await {
            Ok(HubEvent::Workers) | Err(RecvError::Lagged(_)) => {
                if changed() {
                    return;
                }
            }
            Ok(_) => {}
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }
}

/// Takes the next message that is already there: `None` when there is none, `Some(None)` when the
/// receiver fell behind and some were lost.
fn drain<T: Clone>(rx: &mut broadcast::Receiver<T>) -> Option<Option<T>> {
    match rx.try_recv() {
        Ok(event) => Some(Some(event)),
        Err(TryRecvError::Lagged(_)) => Some(None),
        Err(TryRecvError::Empty | TryRecvError::Closed) => None,
    }
}

/// The workers that can host the gate now and what they can do. Their load is left out, but for
/// whether it is too much: every heartbeat changes it, and the gate looks for room by itself (see
/// [`ROOM_RETRY`]).
fn worker_set(gate: &Gate) -> Vec<(String, Option<GateWorker>)> {
    let mut set: Vec<_> = gate
        .eligible()
        .into_iter()
        .map(|id| {
            let info = gate.exec.worker_info(&id).map(|w| GateWorker { running: 0, ..w });
            (id, info)
        })
        .collect();
    set.sort_by(|a, b| a.0.cmp(&b.0));
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_more_attempts_run_than_the_eligible_workers_can_check() {
        assert_eq!(GateScheduler::effective_cap_for(4, 3, false), 3);
        assert_eq!(GateScheduler::effective_cap_for(2, 4, false), 2);
        assert_eq!(GateScheduler::effective_cap_for(4, 4, true), 1, "the parallel switch is off");
        assert_eq!(GateScheduler::effective_cap_for(4, 0, false), 1, "no worker yet");
    }

    /// Idle workers and no call that returns.
    struct IdleWorkers(usize);

    #[async_trait::async_trait]
    impl super::super::GateExec for IdleWorkers {
        fn workers(&self) -> Vec<String> {
            (1..=self.0).map(|n| format!("w-0{n}")).collect()
        }

        async fn exec(
            &self,
            _call: super::super::ExecCall,
            _cancel: &CancellationToken,
        ) -> Result<andaime_core::ToolOutput, GateError> {
            std::future::pending().await
        }
    }

    async fn scheduler(dir: &std::path::Path, settings: RunSettings) -> GateScheduler {
        let ctx = super::super::tests::test_run(dir, settings).await;
        let workers = usize::try_from(ctx.settings.gate_parallelism).unwrap();
        GateScheduler::new(Gate::new(ctx, std::sync::Arc::new(IdleWorkers(workers))))
    }

    /// Adds a task to the run and claims it, so that it is open.
    async fn open_task(s: &GateScheduler) -> String {
        let store = &s.gate.ctx.store;
        let new = andaime_store::NewTask {
            key: "a".into(),
            cluster: "build".into(),
            title: "a".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: andaime_store::TaskData::default(),
        };
        let id = store.add_tasks(s.gate.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
        assert!(store.claim_task(&id, "builder-01", andaime_store::TaskData::default()).await.unwrap());
        id
    }

    /// A deadline that passed while its entry waits for something else (a slot, a worker) must
    /// not end the next wait at once: the gate would spin until the entry is claimed.
    #[tokio::test]
    async fn a_deadline_that_passed_does_not_end_the_next_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
        let task = open_task(&s).await;
        s.gate.ctx.store.gate_enter(s.gate.ctx.run_id, &task).await.unwrap();
        let mut events = s.gate.ctx.events.subscribe();
        let past = Instant::now();
        s.last_cleanup = past;
        s.retry_after.insert(1, past);
        s.batch_cleanup_retry_after.insert(1, past);
        s.resting.fault("w-09", past - Duration::from_secs(300));
        s.batch_retry_after = Some(past);
        s.room_retry = Some(past);
        s.settle_wait = Some(past);
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(s.next_deadline().is_some_and(|at| at < Instant::now()), "the deadlines are over");
        s.begin_tick(&mut events, &mut None);
        // An entry is open: the run is not idle, and there is nothing to settle again for.
        assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
        assert_eq!(s.next_deadline(), Some(past + CLEANUP_EVERY), "only the next clean-up is left");
    }

    /// Agents say something every few seconds, and each time the gate would read the whole run
    /// again to find the same. One pass answers everything that was said before it.
    #[tokio::test]
    async fn only_what_concerns_the_gate_wakes_it_and_not_more_often_than_the_gap() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
        let ctx = s.gate.ctx.clone();
        let mut events = ctx.events.subscribe();
        s.last_cleanup = Instant::now();
        s.begin_tick(&mut events, &mut None);
        for _ in 0..20 {
            ctx.emit(RunEvent::Agent { id: "builder-01".into() });
            ctx.emit(RunEvent::Desk);
        }
        let waited = tokio::time::timeout(Duration::from_millis(600), s.wait_next(&mut events, &mut None, None)).await;
        assert!(waited.is_err(), "an agent's activity woke the gate");

        s.begin_tick(&mut events, &mut None);
        let began = Instant::now();
        for _ in 0..20 {
            ctx.emit(RunEvent::Task { id: "T-001".into() });
        }
        assert!(s.wait_next(&mut events, &mut None, None).await);
        assert!(began.elapsed() + Duration::from_millis(20) >= TICK_GAP, "{:?}", began.elapsed());
        s.begin_tick(&mut events, &mut None);
        assert!(drain(&mut events).is_none(), "one pass answers all of them");
    }

    /// A closed channel answers every receive at once: waiting on it must not become a loop.
    #[tokio::test]
    async fn a_closed_channel_is_silence_and_only_another_set_of_workers_is_news() {
        let soon = Duration::from_millis(50);
        let (tx, mut events) = broadcast::channel::<RunEvent>(4);
        drop(tx);
        assert!(tokio::time::timeout(soon, gate_event(&mut events)).await.is_err());
        let (tx, mut workers) = broadcast::channel(4);
        tx.send(HubEvent::Workers).unwrap();
        assert!(tokio::time::timeout(soon, worker_change(Some(&mut workers), || false)).await.is_err());
        tx.send(HubEvent::Workers).unwrap();
        assert!(tokio::time::timeout(soon, worker_change(Some(&mut workers), || true)).await.is_ok());
        drop(tx);
        assert!(tokio::time::timeout(soon, worker_change(Some(&mut workers), || true)).await.is_err());
    }

    /// An idle gate settles once for each thing that happened, not at every pass.
    #[tokio::test]
    async fn the_gate_settles_again_only_after_news() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
        let task = open_task(&s).await;
        let mut events = s.gate.ctx.events.subscribe();
        let settled = |s: &GateScheduler| s.gate.metrics.snapshot(&SlotTable::default()).settle_attempts;
        for _ in 0..3 {
            s.begin_tick(&mut events, &mut None);
            assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
        }
        assert_eq!(settled(&s), 1);
        s.gate.ctx.emit(RunEvent::Agent { id: "builder-01".into() });
        s.begin_tick(&mut events, &mut None);
        assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
        assert_eq!(settled(&s), 1, "an agent's activity settles nothing");
        s.gate.ctx.emit(RunEvent::Task { id: task });
        s.begin_tick(&mut events, &mut None);
        assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
        assert_eq!(settled(&s), 2);
        // A check of main that has to wait is tried again when its time comes, and not before.
        s.settle_wait = Some(Instant::now() + Duration::from_secs(60));
        assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
        assert_eq!(settled(&s), 2);
        s.settle_wait = Some(Instant::now());
        assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
        assert_eq!(settled(&s), 3);
    }

    #[tokio::test]
    async fn a_failed_batch_is_parted_and_what_clashed_goes_first_later() {
        use super::super::select::tests::{ready_entry, task};
        let dir = tempfile::tempdir().unwrap();
        let settings = RunSettings { gate_batch_size: 4, ..super::super::tests::test_settings() };
        let mut s = scheduler(dir.path(), settings).await;
        let ready: Vec<ReadyEntry> = (1..=5)
            .map(|id| ready_entry(id, &task(&format!("T-00{id}"), TaskState::Gate, &[&format!("{id}.txt")], "normal")))
            .collect();
        let batch = |s: &GateScheduler, ready: &[ReadyEntry], main: &str| {
            s.next_batch(ready, main, false).0.iter().map(|r| r.entry.id).collect::<Vec<_>>()
        };
        let spares =
            |s: &GateScheduler| s.next_batch(&ready, "m1", false).1.iter().map(|r| r.entry.id).collect::<Vec<_>>();
        assert_eq!(batch(&s, &ready, "m1"), [1, 2, 3, 4], "as many as a batch may have");
        assert_eq!(batch(&s, &[], "m1"), Vec::<i64>::new());
        assert_eq!(spares(&s), [5], "the next in line comes in for one that does not fit");

        // One of 2, 3 and 4 is at fault: each part by itself, and nobody else with it.
        s.parting.part([vec![20, 40], vec![30]], &Before::Nothing);
        assert_eq!(batch(&s, &ready, "m1"), [2, 4]);
        assert_eq!(spares(&s), Vec::<i64>::new(), "a part is checked by itself");
        assert_eq!(batch(&s, &[ready[0].clone(), ready[2].clone()], "m1"), [3], "the first part is checked now");
        // Main fails by itself: the parts would only fail there too, and hide what repairs it.
        s.red_batch = Some(RedBatch { main: "m1".into(), tries: 1, tried: [10, 20, 40].into(), until: None });
        assert_eq!(batch(&s, &ready, "m1"), [5, 1]);
        assert_eq!(batch(&s, &ready[1..4], "m1"), [2, 4], "nothing else is there");
        s.red_batch = None;
        // What passed already lands before all others, and all of it together.
        s.parting.lost_main(&[10, 30, 50]);
        assert_eq!(batch(&s, &ready, "m1"), [1, 3, 5]);
        s.parting = Parting::default();

        // 1 does not merge with the others: they go first, and then it leads.
        s.clashed.insert(10, "m1".into());
        s.clashed.insert(50, "m0".into());
        assert_eq!(batch(&s, &ready, "m1"), [5, 2, 3, 4], "5 clashed on an older main: its turn is now");
        assert_eq!(batch(&s, &ready, "m2"), [1, 5, 2, 3]);
        // With nothing else left, together they would clash for ever.
        s.clashed.insert(20, "m1".into());
        assert_eq!(batch(&s, &ready[..2], "m1"), [1]);
        assert!(s.next_batch(&ready[..2], "m1", true).0.is_empty(), "the others are checked now, and may land");
    }

    #[tokio::test]
    async fn what_is_urgent_is_checked_by_itself_and_before_the_parts_of_a_failed_batch() {
        use super::super::select::tests::{ready_entry, task};
        let dir = tempfile::tempdir().unwrap();
        let settings = RunSettings { gate_batch_size: 4, ..super::super::tests::test_settings() };
        let mut s = scheduler(dir.path(), settings).await;
        let of = |id: i64, mends: u32| {
            let mut task = task(&format!("T-00{id}"), TaskState::Gate, &[&format!("{id}.txt")], "path");
            task.data.mends = mends;
            ready_entry(id, &task)
        };
        let ready = [of(4, 3), of(5, 3), of(6, 1), of(1, 0), of(2, 0), of(3, 0)];
        let batch = |s: &GateScheduler, ready: &[ReadyEntry]| {
            s.next_batch(ready, "m1", true).0.iter().map(|r| r.entry.id).collect::<Vec<_>>()
        };
        s.parting.part([vec![10], vec![20]], &Before::Nothing);
        assert_eq!(batch(&s, &ready), [4, 5], "as urgent as each other");
        assert_eq!(batch(&s, &ready[2..]), [6]);
        assert_eq!(batch(&s, &ready[3..]), [1], "then the parts");
        // Those two failed together: each by itself.
        s.parting.part([vec![40], vec![50]], &Before::Nothing);
        assert_eq!((batch(&s, &ready), batch(&s, &ready[1..])), (vec![4], vec![5]));
        // One that must wait for others to land first is in nobody's way.
        s.clashed.insert(40, "m1".into());
        s.clashed.insert(50, "m1".into());
        assert_eq!(batch(&s, &ready), [6]);
        // Main fails by itself, with this one too. What was not tried yet may repair it.
        s.red_batch = Some(RedBatch { main: "m1".into(), tries: 1, tried: [60].into(), until: None });
        assert_eq!(batch(&s, &ready), [3, 6]);
        s.red_batch = None;
        // What passed already needs the short checks only: it lands first.
        s.parting.lost_main(&[30]);
        assert_eq!(batch(&s, &ready), [3]);
    }

    /// The landing lane looks for what is ready, and then waiting entries take the free slots. One
    /// that became ready between the two left its slot to a waiting entry, and its batch found none.
    #[tokio::test]
    async fn a_slot_left_after_the_landing_lane_looked_is_given_away_only_after_it_looks_again() {
        let dir = tempfile::tempdir().unwrap();
        let settings = RunSettings { gate_parallelism: 2, gate_batch_size: 2, ..super::super::tests::test_settings() };
        let mut s = scheduler(dir.path(), settings).await;
        let (store, run) = (s.gate.ctx.store.clone(), s.gate.ctx.run_id);
        let main = s.gate.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
        let mut attempts = Vec::new();
        for (slot, worker) in [(0, "w-01"), (1, "w-02")] {
            let gate = store.gate_enter(run, &open_task(&s).await).await.unwrap();
            let (dir, branch) = (format!("gate-attempts/demo/{slot}"), format!("gate/{slot}"));
            let carry = andaime_store::AttemptCarry::default();
            let claimed = store.claim_gate_attempt(gate, 0, slot, worker, &dir, &branch, "fp", "", carry);
            let id = claimed.await.unwrap().unwrap().id;
            assert!(store.attempt_record_candidate(id, &main, &main, &main, "tree").await.unwrap());
            attempts.push(id);
        }
        // Its branch does not exist: the gate sends it back as soon as a slot is free for it.
        let waiting = store.gate_enter(run, &open_task(&s).await).await.unwrap();
        let state = async || store.gate_row(waiting).await.unwrap().unwrap().state;
        let before = state().await;

        s.land_ready(false).await.unwrap();
        let timings = andaime_store::AttemptTimings::default();
        assert!(store.attempt_ready(attempts[1], &[], None, None, None, &timings).await.unwrap());
        s.fill_slots(false).await.unwrap();
        assert_eq!(state().await, before, "nobody asked yet whether a batch needs the slot");
        s.land_ready(false).await.unwrap();
        s.fill_slots(false).await.unwrap();
        assert_ne!(state().await, before, "no batch needs it");
    }

    #[tokio::test]
    async fn what_builds_on_open_work_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
        let (store, run) = (s.gate.ctx.store.clone(), s.gate.ctx.run_id);
        let below = open_task(&s).await;
        let task = andaime_store::NewTask {
            key: "on".into(),
            cluster: "core".into(),
            title: "The next step".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: andaime_store::TaskData { builds_on: Some(below.clone()), ..andaime_store::TaskData::default() },
        };
        let id = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
        let data = store.task(&id).await.unwrap().unwrap().data;
        assert!(store.claim_task(&id, "builder-01", data).await.unwrap());
        // Its branch does not exist: the gate sends it back as soon as it looks at it.
        let entry = store.gate_enter(run, &id).await.unwrap();
        let state = async || store.gate_row(entry).await.unwrap().unwrap().state;
        let before = state().await;
        s.fill_slots(false).await.unwrap();
        assert_eq!(state().await, before, "the work it builds on is still open");
        store.set_task_state(&below, andaime_store::TaskState::Merged, None).await.unwrap();
        s.fill_slots(false).await.unwrap();
        assert_ne!(state().await, before);
    }

    #[tokio::test]
    async fn a_red_main_is_tried_less_and_less_until_it_moves() {
        let minutes = |tries| baseline_backoff(tries).as_secs() / 60;
        assert_eq!([1, 2, 3, 4, 5, 6, 40].map(minutes), [1, 2, 4, 8, 16, 30, 30]);
        let dir = tempfile::tempdir().unwrap();
        let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
        let later = Instant::now() + Duration::from_secs(600);
        s.retry_after.insert(1, later);
        s.retry_after.insert(2, later);
        s.red_main.insert(1, RedMain { main: "aaaa".into(), tries: 4 });
        s.forget_red_main(Some("aaaa"));
        assert_eq!((s.retry_after.len(), s.red_main.len()), (2, 1), "main is still red");
        s.forget_red_main(Some("bbbb"));
        assert!(s.red_main.is_empty());
        assert_eq!(s.retry_after.keys().collect::<Vec<_>>(), [&2], "only the red main's entry is tried at once");
    }

    #[test]
    fn a_done_test_that_a_check_runs_under_another_command_is_pointed_out() {
        let with = |check: &str, done_test: Option<&str>| {
            let mut settings = super::super::tests::test_settings();
            settings.checks =
                vec![crate::run::Check { name: "ci".into(), command: check.into(), ..crate::run::Check::default() }];
            settings.done_test = done_test.map(str::to_owned);
            repeated_done_test(&settings)
        };
        let hint = with("env CI=1 sh ./ci.sh", Some("sh ./ci.sh")).unwrap();
        assert!(hint.contains("runs again after the check `ci`"), "{hint}");
        assert_eq!(with("sh ./ci.sh ", Some("sh ./ci.sh")), None, "the same command runs once");
        assert_eq!(with("cargo build", Some("sh ./ci.sh")), None);
        assert_eq!(with("cargo build", None), None);
        assert_eq!(with("cargo build", Some(" ")), None);
    }

    #[tokio::test]
    async fn the_owner_hears_once_that_the_tests_run_twice() {
        let dir = tempfile::tempdir().unwrap();
        let s = scheduler(dir.path(), super::super::tests::test_settings()).await;
        for _ in 0..3 {
            say_twice_the_work(&s.gate.ctx, "give both the same command".into()).await;
        }
        let said = s.gate.ctx.store.recent_events(20).await.unwrap();
        let said: Vec<_> = said.into_iter().filter(|e| e.title.starts_with("The same tests run twice")).collect();
        assert_eq!(said.len(), 1);
        assert_eq!((said[0].level, said[0].detail.as_str()), (Level::Warn, "give both the same command"));
    }
}
