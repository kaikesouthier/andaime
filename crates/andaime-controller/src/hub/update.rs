//! Rolling a signed release out to workers, over the connections they opened themselves.
//!
//! A worker at its turn gets no new checks and ends those it has, then it takes no new
//! work at all, what it runs may end, its agents move to other workers, and only then is the
//! release offered. Its root installs it and undoes it if the new
//! version does not come back (`andaime_release`). The worker takes work again once its doctor is
//! healthy and its sandboxes work, for which it may first have to build their image, and then its
//! place is the next one's.
//!
//! The first worker goes alone: a release that does not work costs one worker a restart. Then
//! several are under way at once ([`Stored::at_once`]), as long as no fewer stay at work
//! ([`Hub::may_leave`]). After the first failure no other worker starts, and those under way stop
//! if their root does not have the release yet. It never starts by itself: the owner asks for it.
//!
//! A roll-out is stored ([`Stored`]) before anything is done, and after every step of each worker,
//! by one task alone, so it goes on after a controller restart. How far a worker is with the
//! release is not stored: the offer is repeated on each of its connections, and the answer says it
//! ([`Live`]). Meanwhile the worker also has an operation of kind [`UPDATE`], which keeps others
//! away from it.

mod look;
mod rollout;
#[cfg(test)]
mod testkit;
mod turn;

pub use rollout::{Rollout, RolloutState, RolloutWorker, WorkerUpdate};

use super::ops::WorkerOpError;
use super::{Hub, HubEvent};
use crate::releases::Releases;
use andaime_proto::{ControllerMsg, UpdateStatus};
use andaime_release::Manifest;
use andaime_store::{Level, NewEvent, StoreError, now_ms};
use rollout::{Live, Phase, Step, Stored, encode, parse};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;
use turn::{Candidate, WAITS};

/// The kind of a worker's operation while it is updated.
pub(super) const UPDATE: &str = "update";
/// Roll-outs in the store: this and a number that counts up.
const ROLLOUT_KEY: &str = "update.rollout.";
/// Set beside a roll-out the owner stopped.
const STOP_KEY: &str = "update.stop.";
/// How often a roll-out under way is looked at when nothing wakes it.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// The longest text of a worker that is kept.
const MAX_REASON_CHARS: usize = 400;

/// How long each phase may take. A controller restart gives the current one its time again.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// For a worker that is offline at its turn to come back: twice what one waits at most between
    /// two tries, as after a controller restart.
    away: Duration,
    /// For its checks of changes and of main to end. One is many calls, and on another worker it
    /// starts over.
    checks: Duration,
    /// For running calls to end, before the agents move and after.
    finish: Duration,
    settle: Duration,
    /// Beyond that, for a project that is just being stopped or started again.
    restart: Duration,
    /// Without a byte arriving.
    download: Duration,
    /// Root's own limits, 3 minutes for the new version and as long for undoing it, fit in.
    install: Duration,
    /// For the worker to be healthy with the new version.
    check: Duration,
    /// For it to build the sandbox image of the new version.
    prepare: Duration,
    /// For the worker to answer that it gave an update up.
    cancel: Duration,
}

const LIMITS: Limits = Limits {
    away: Duration::from_secs(90),
    checks: Duration::from_secs(30 * 60),
    finish: Duration::from_secs(15 * 60),
    settle: Duration::from_secs(5 * 60),
    restart: Duration::from_secs(2 * 60),
    download: Duration::from_secs(10 * 60),
    install: Duration::from_secs(10 * 60),
    check: Duration::from_secs(5 * 60),
    prepare: Duration::from_secs(30 * 60),
    cancel: Duration::from_secs(30),
};

/// What a look at a worker under way comes to.
enum Next {
    /// Nothing to do yet: what to say meanwhile.
    Wait(String),
    Phase(Phase),
    Done(String),
    Failed {
        reason: String,
        /// The worker is not fit for work.
        keep_drained: bool,
    },
    /// It was stopped in time.
    Stopped,
}

/// The hub's side of updates.
pub(super) struct Updates {
    /// Set once, when the controller has started.
    releases: OnceLock<Releases>,
    /// By worker.
    live: Mutex<BTreeMap<String, Live>>,
    /// The workers whose turn it is while they are offline, and since when.
    away: Mutex<BTreeMap<String, Instant>>,
    /// What the controller does on each worker in many calls, counted by the copies that are out.
    kept: Mutex<BTreeMap<String, Arc<()>>>,
    wake: Arc<Notify>,
    limits: Limits,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            releases: OnceLock::new(),
            live: Mutex::default(),
            away: Mutex::default(),
            kept: Mutex::default(),
            wake: Arc::default(),
            limits: LIMITS,
        }
    }
}

impl Updates {
    fn live(&self) -> MutexGuard<'_, BTreeMap<String, Live>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn away(&self) -> MutexGuard<'_, BTreeMap<String, Instant>> {
        self.away.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether to wait for `worker`, whose turn it is, because it is offline and may come back.
    fn waits_for(&self, worker: &str) -> bool {
        self.away().entry(worker.to_owned()).or_insert_with(Instant::now).elapsed() < self.limits.away
    }
}

/// `text` from a worker, as one short line.
fn one_line(text: &str) -> String {
    text.chars().take(MAX_REASON_CHARS).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

impl Hub {
    /// Gives the hub the releases it may roll out, once, and starts the task that does. Call it
    /// when a run that goes on after a restart has its supervisor back.
    pub fn set_releases(self: &Arc<Self>, releases: Releases) {
        if self.updates.releases.set(releases).is_err() {
            return;
        }
        let (weak, stop, wake) = (Arc::downgrade(self), self.ops_stop.clone(), Arc::clone(&self.updates.wake));
        tokio::spawn(async move {
            let mut look = tokio::time::interval(LOOK_EVERY);
            look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = look.tick() => {}
                    () = wake.notified() => {}
                }
                let Some(hub) = weak.upgrade() else { break };
                while !stop.is_cancelled() {
                    match hub.update_step().await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(e) => {
                            tracing::warn!(error = %e, "a roll-out could not go on; it tries again");
                            break;
                        }
                    }
                }
            }
        });
    }

    /// The releases, newest first, and whether the controller can take any.
    pub async fn releases(&self) -> (bool, Vec<Manifest>) {
        match self.updates.releases.get() {
            Some(releases) => (releases.has_key(), releases.list().await),
            None => (false, Vec::new()),
        }
    }

    /// The latest roll-out, as it stands.
    ///
    /// # Errors
    /// The store failed.
    pub async fn rollout(&self) -> Result<Option<Rollout>, StoreError> {
        let Some(mut it) = self.latest_rollout().await? else { return Ok(None) };
        if it.rollout.ended_at.is_none() && (it.failed_worker().is_some() || self.is_stopping(&it.rollout).await?) {
            it.rollout.state = RolloutState::Stopping;
        }
        let live = self.updates.live();
        for step in &it.steps {
            // Too short-lived to store.
            if let Some(Live { request, said: Some(UpdateStatus::Downloading { received, total }), .. }) =
                live.get(&step.worker)
                && *request == step.request
                && let Some(worker) = it.rollout.workers.iter_mut().find(|w| w.id == step.worker)
            {
                worker.text = format!("Downloading: {} of {} MB", megabytes(*received), megabytes(*total));
            }
        }
        Ok(Some(it.rollout))
    }

    /// Starts a roll-out: of the stored release with this sha256, or the newest that fits; to
    /// `worker`, or to every worker that takes it.
    ///
    /// # Errors
    /// One is under way, there is nothing to update, or the store failed.
    pub async fn start_update(&self, worker: Option<&str>, sha256: Option<&str>) -> Result<Rollout, WorkerOpError> {
        let no = |why: String| Err(WorkerOpError::Failed(why));
        let latest = self.latest_rollout().await?;
        if latest.as_ref().is_some_and(|l| l.rollout.ended_at.is_none()) {
            return no("an update is under way: wait for it to end, or stop it".into());
        }
        let mut candidates = self.candidates().await?;
        if let Some(id) = worker {
            candidates.retain(|c| c.row.id == id);
            let Some(only) = candidates.first() else {
                return Err(match self.store.worker(id).await? {
                    Some(_) => WorkerOpError::Revoked(id.to_owned()),
                    None => WorkerOpError::NoSuchWorker(id.to_owned()),
                });
            };
            if !only.connected {
                return Err(WorkerOpError::NotConnected(id.to_owned()));
            }
            if !only.build.updates {
                return no(format!(
                    "worker {id} needs a manual update once: run install-worker.sh with --release-key on it"
                ));
            }
        }
        let (_, stored) = self.releases().await;
        let fits = |m: &&Manifest| sha256.is_none_or(|s| s == m.sha256) && candidates.iter().any(|c| c.takes(m));
        let Some(release) = stored.iter().find(fits) else {
            let whom = worker.map_or_else(|| "any worker".to_owned(), |id| format!("worker {id}"));
            return no(if stored.is_empty() {
                "no signed release is stored: add one with `andaime release add`".into()
            } else {
                format!("no stored release is an update for {whom}")
            });
        };
        candidates.retain(|c| c.takes(release));

        let number: u64 = latest.and_then(|l| l.rollout.id.parse().ok()).unwrap_or(0) + 1;
        let waiting =
            |c: &Candidate| RolloutWorker { id: c.row.id.clone(), state: WorkerUpdate::Waiting, text: WAITS.into() };
        let rollout = Rollout {
            // As long as the others, so that they sort by number.
            id: format!("{number:06}"),
            state: RolloutState::Running,
            version: release.version.clone(),
            commit: release.commit.clone(),
            build: release.build,
            sha256: release.sha256.clone(),
            started_at: now_ms(),
            ended_at: None,
            workers: candidates.iter().map(waiting).collect(),
        };
        let stored = Stored { rollout, steps: Vec::new(), proven: false };
        // Written only if nobody else took the number: of two that start at once, one does.
        let key = format!("{ROLLOUT_KEY}{}", stored.rollout.id);
        if !self.store.set_meta_once(&key, &encode(&stored)?).await? {
            return no("another update has just started".into());
        }
        tracing::info!(version = %stored.rollout.version, build = stored.rollout.build, "a roll-out starts");
        self.updates.wake.notify_one();
        self.emit(HubEvent::Workers);
        Ok(stored.rollout)
    }

    /// Ends the roll-out under way: no other worker starts, and those under way stop if their root
    /// does not have the release yet.
    ///
    /// # Errors
    /// None is under way, or the store failed.
    pub async fn stop_update(&self) -> Result<Rollout, WorkerOpError> {
        let open = self.latest_rollout().await?.filter(|l| l.rollout.ended_at.is_none());
        let Some(Stored { mut rollout, .. }) = open else {
            return Err(WorkerOpError::Failed("no update is under way".into()));
        };
        self.store.set_meta_once(&format!("{STOP_KEY}{}", rollout.id), "1").await?;
        self.updates.wake.notify_one();
        self.emit(HubEvent::Workers);
        rollout.state = RolloutState::Stopping;
        Ok(rollout)
    }

    /// The stored binary with this sha256, if `worker` is being updated to it now.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn release_for(&self, worker: &str, sha256: &str) -> Result<Option<PathBuf>, StoreError> {
        let Some(Stored { rollout, steps, .. }) = self.latest_rollout().await? else { return Ok(None) };
        let gets_it = |s: &Step| s.worker == worker && matches!(s.phase, Phase::Download | Phase::Install);
        if !steps.iter().any(gets_it) || rollout.sha256 != sha256 {
            return Ok(None);
        }
        Ok(self.updates.releases.get().and_then(|r| r.binary(sha256)))
    }

    /// What a worker says about an update, on session `conn_id`.
    pub(super) async fn update_said(&self, worker_id: &str, conn_id: u64, request: String, status: UpdateStatus) {
        {
            let mut live = self.updates.live();
            if let Some(live) = live.get_mut(worker_id).filter(|l| l.request == request) {
                if live.said.as_ref() == Some(&status) {
                    return;
                }
                let progress = matches!(status, UpdateStatus::Downloading { .. });
                live.since = Instant::now();
                live.said = Some(status);
                if !progress {
                    self.updates.wake.notify_one();
                }
                self.emit(HubEvent::Workers);
                return;
            }
        }
        if !matches!(status, UpdateStatus::Downloading { .. } | UpdateStatus::Staged) {
            return;
        }
        match self.latest_rollout().await {
            // This controller has only just started, and asks for it in a moment.
            Ok(Some(it)) if it.steps.iter().any(|s| s.request == request) => {}
            Ok(_) => {
                tracing::info!(worker = %worker_id, %request, "a worker is at an update that was given up");
                self.answer(worker_id, conn_id, ControllerMsg::CancelUpdate { request }).await;
            }
            Err(e) => tracing::warn!(error = %e, "could not read the roll-out"),
        }
    }

    // ---- the store's rows -----------------------------------------------------------------------

    async fn latest_rollout(&self) -> Result<Option<Stored>, StoreError> {
        self.store.meta_with_prefix(ROLLOUT_KEY).await?.last().map(|(_, text)| parse(text)).transpose()
    }

    async fn save_rollout(&self, it: &Stored) -> Result<(), StoreError> {
        self.store.set_meta(&format!("{ROLLOUT_KEY}{}", it.rollout.id), &encode(it)?).await?;
        self.emit(HubEvent::Workers);
        Ok(())
    }

    async fn is_stopping(&self, rollout: &Rollout) -> Result<bool, StoreError> {
        Ok(self.store.meta(&format!("{STOP_KEY}{}", rollout.id)).await?.is_some())
    }

    // ---- the task -------------------------------------------------------------------------------

    /// Takes the roll-out under way one step further. Returns whether there may be more to do at
    /// once. Each step may be repeated: after a crash, the stored one is.
    async fn update_step(self: &Arc<Self>) -> Result<bool, WorkerOpError> {
        let Some(mut it) = self.latest_rollout().await?.filter(|l| l.rollout.ended_at.is_none()) else {
            return Ok(false);
        };
        for step in &it.steps {
            // Before anyone's agents move: none goes to a worker that leaves as well.
            self.at_turn(step, |_| ());
        }
        let stop = self.is_stopping(&it.rollout).await? || it.failed_worker().is_some();
        if self.next_worker(&mut it, stop).await? {
            return Ok(true);
        }
        // The furthest first, and all again after each that came further: moving one's agents can
        // take minutes, and a worker that has none left does not stand idle meanwhile.
        let mut steps = it.steps.clone();
        steps.sort_by_key(|s| Reverse(s.phase));
        let mut error = None;
        for step in steps {
            match self.look_at(&step, &it, stop).await {
                Ok(next) => {
                    if self.take_step(&mut it, step, next).await? {
                        return Ok(true);
                    }
                }
                // The others go on.
                Err(e) => error = Some(e),
            }
        }
        error.map_or(Ok(false), Err)
    }

    /// Does what a look at `step`'s worker came to. Returns whether the worker came further.
    async fn take_step(self: &Arc<Self>, it: &mut Stored, step: Step, next: Next) -> Result<bool, WorkerOpError> {
        match next {
            Next::Wait(text) => {
                if it.set(&step.worker, WorkerUpdate::Updating, &text) {
                    self.save_rollout(it).await?;
                }
                return Ok(false);
            }
            Next::Phase(phase) => {
                tracing::info!(worker = %step.worker, ?phase, "a worker's update goes on");
                self.at_turn(&step, |live| live.since = Instant::now());
                // Its calls have ended: from here on only the update changes anything.
                let ended = (step.phase, phase) == (Phase::Settle, Phase::Download);
                let known = if ended { self.findings(&step.worker).await } else { step.known };
                if let Some(stored) = it.steps.iter_mut().find(|s| s.worker == step.worker) {
                    (stored.phase, stored.known) = (phase, known);
                }
                self.save_rollout(it).await?;
            }
            Next::Done(text) => {
                self.end_step(it, &step, WorkerUpdate::Done, &text, false).await?;
                it.proven = true;
                self.save_rollout(it).await?;
                let title = format!("Worker {} was updated", step.worker);
                self.update_event(Level::Info, &step.worker, title, text).await;
            }
            Next::Stopped => {
                let mut text = "Stopped before it was installed".to_owned();
                if let Some(failed) = it.failed_worker() {
                    text = format!("{text}: {failed} failed");
                }
                self.end_step(it, &step, WorkerUpdate::Skipped, &text, true).await?;
                self.save_rollout(it).await?;
            }
            Next::Failed { reason, keep_drained } => {
                self.end_step(it, &step, WorkerUpdate::Failed, &reason, !keep_drained).await?;
                self.save_rollout(it).await?;
                tracing::warn!(worker = %step.worker, %reason, "a worker's update failed");
                let title = format!("The update of worker {} failed", step.worker);
                let detail = format!("{reason}. No other worker starts.");
                self.update_event(Level::Warn, &step.worker, title, detail).await;
            }
        }
        Ok(true)
    }

    async fn update_event(&self, level: Level, worker: &str, title: String, detail: String) {
        self.event(NewEvent { level, kind: "worker", subject: worker.to_owned(), title, detail, link: "fleet" }).await;
    }

    /// Whether `worker` is away because its machine installs a release. Should it not come back, the update says so.
    pub(super) async fn installs(&self, worker: &str) -> bool {
        // It may be gone before the roll-out took note that root has the release.
        let staged = self.updates.live().get(worker).is_some_and(|live| live.said == Some(UpdateStatus::Staged));
        let installs = |it: &Stored| {
            it.rollout.ended_at.is_none()
                && it.steps.iter().any(|step| step.worker == worker && step.phase == Phase::Install)
        };
        staged || self.latest_rollout().await.is_ok_and(|it| it.as_ref().is_some_and(installs))
    }

    /// Whether an update is about to take `worker` out of service: nothing long starts there.
    pub(crate) fn leaves(&self, worker: &str) -> bool {
        self.updates.live().contains_key(worker)
    }

    /// An update of `worker` waits until what this returns is dropped, within its time.
    pub(crate) fn keep(&self, worker: &str) -> Arc<()> {
        let mut kept = self.updates.kept.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(kept.entry(worker.to_owned()).or_default())
    }

    fn kept(&self, worker: &str) -> usize {
        let kept = self.updates.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.get(worker).map_or(0, |k| Arc::strong_count(k).saturating_sub(1))
    }

    /// How many checks of changes and of main `worker` runs.
    async fn checks_on(&self, worker: &str) -> Result<usize, StoreError> {
        Ok(self.store.gate_work_on(worker).await? as usize + self.kept(worker))
    }
}
