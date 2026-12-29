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

mod attempts;
mod batches;
mod cleanup;
mod done;
mod fill;
mod landing;
mod pass;
mod room;
mod upkeep;
mod wake;

use super::batch::BatchOutcome;
use super::clash::Clashes;
use super::parting::Parting;
use super::rest::Resting;
use super::select::ReadyEntry;
use super::{AttemptOutcome, BranchCheck, Gate, GateWorker};
use crate::run::{RunCtx, RunSettings};
use andaime_store::{GateBatchEntryRow, Level, NewEvent, now_ms};
use pass::After;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::task::{AbortHandle, Id as TaskId, JoinSet};
use tokio::time::Instant;
use upkeep::METRICS_EVERY;

/// How long a terminal attempt's directory waits before cleanup.
const DIR_GRACE: Duration = Duration::from_millis(60_000);

/// How often terminal attempt directories are cleaned.
const CLEANUP_EVERY: Duration = Duration::from_secs(30);

/// How often orphan gate branches are collected.
const GC_EVERY: Duration = Duration::from_secs(300);

/// How long an entry waits after an attempt that failed because the check fails on main too. It
/// doubles with every such attempt while main stays where it is, up to the second value: the same
/// check on the same main fails again, but it may hang on something outside the repository.
const BASELINE_RETRY_AFTER: Duration = Duration::from_secs(60);
const BASELINE_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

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
    /// It was said that the run is paused.
    told_paused: bool,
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
            told_paused: false,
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

    /// Something was begun while `taken` were at work: where that is one more than the settings say, the next waits.
    fn began(&mut self, kill: bool, taken: usize) {
        if taken >= self.effective_cap(kill) {
            tracing::info!(taken, "the gate checks one more than its settings say: a worker has room");
            self.more_at = Some(Instant::now());
        }
    }

    /// Runs the scheduler until shutdown or the run is settled (done or stopped).
    pub async fn run(mut self) {
        let mut events = self.gate.ctx.events.subscribe();
        let mut workers = self.gate.exec.changes();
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
            let goes_on = match self.pass().await {
                After::Again => true,
                After::Wait(until) => self.wait_next(&mut events, &mut workers, until).await,
                After::Paused => self.wait_paused(&mut events).await,
                After::End => false,
            };
            if !goes_on {
                return;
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

#[cfg(test)]
mod tests;
