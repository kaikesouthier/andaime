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

use super::ops::{Findings, new_op, op_update};
use super::{Hub, HubEvent, WorkerOpError};
use crate::releases::Releases;
use crate::sandbox::DEFAULT_IMAGE;
use andaime_proto::{BuildInfo, ControllerMsg, SandboxCaps, UpdateOutcome, UpdateStatus, sandbox_image_version};
use andaime_release::Manifest;
use andaime_store::{ExecState, Level, NewEvent, StoreError, WorkerRow, now_ms};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The kind of a worker's operation while it is updated.
pub(super) const UPDATE: &str = "update";
/// Roll-outs in the store: this and a number that counts up.
const ROLLOUT_KEY: &str = "update.rollout.";
/// Set beside a roll-out the owner stopped.
const STOP_KEY: &str = "update.stop.";
/// How often a roll-out under way is looked at when nothing wakes it.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// What a worker that has not started says.
const WAITS: &str = "Waits for its turn";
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
    download: Duration::from_secs(10 * 60),
    install: Duration::from_secs(10 * 60),
    check: Duration::from_secs(5 * 60),
    prepare: Duration::from_secs(30 * 60),
    cancel: Duration::from_secs(30),
};

/// One release on its way to some workers, as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollout {
    pub id: String,
    pub state: RolloutState,
    pub version: String,
    pub commit: String,
    pub build: u64,
    pub sha256: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// In the order of their ids. Whose turn it is depends on what each has to do then.
    pub workers: Vec<RolloutWorker>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutState {
    Running,
    /// Asked to stop, or a worker's update failed: no other worker starts, and those under way
    /// may be past stopping.
    Stopping,
    Done,
    Stopped,
    /// A worker's update failed.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutWorker {
    pub id: String,
    pub state: WorkerUpdate,
    /// What happens now, or how it ended. Part of it can be the worker's own words.
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerUpdate {
    Waiting,
    Updating,
    Done,
    Failed,
    Skipped,
}

/// A roll-out as the store has it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Stored {
    #[serde(flatten)]
    rollout: Rollout,
    /// The workers under way. A version before this had one at most, or `null`, as `step`.
    #[serde(alias = "step", deserialize_with = "steps")]
    steps: Vec<Step>,
    /// A worker was updated to the release and works with it.
    #[serde(default)]
    proven: bool,
}

fn steps<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Step>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Steps {
        Several(Vec<Step>),
        One(Option<Step>),
    }
    Ok(match Steps::deserialize(from)? {
        Steps::Several(steps) => steps,
        Steps::One(step) => step.into_iter().collect(),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Step {
    worker: String,
    /// The id of the worker's operation, and of the update to the worker.
    request: String,
    phase: Phase,
    /// It took no work before either: that stays so.
    drained_before: bool,
    /// What its doctor found wrong before the release was installed: no fault of the release, and
    /// it was at work with it.
    #[serde(default)]
    known: Findings,
    /// Its sandboxes worked before: they have to with the release.
    #[serde(default)]
    sandboxes: bool,
}

/// In their order: a later one is further.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// The checks it runs may end; everything else goes on.
    Checks,
    /// Its running calls may end.
    Finish,
    /// Its agents have moved; what they left running may end.
    Settle,
    Download,
    Install,
    /// It runs the release, and has to be healthy.
    Check,
}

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

fn failed(reason: impl Into<String>) -> Next {
    Next::Failed { reason: reason.into(), keep_drained: false }
}

/// The part of a worker's update that lives as long as this process.
struct Live {
    request: String,
    /// When its phase began, or the worker last came further.
    since: Instant,
    /// The connection that has the offer.
    offered: Option<u64>,
    /// The connection that was asked to give the update up, and when the first one was.
    cancelled: Option<(u64, Instant)>,
    said: Option<UpdateStatus>,
    /// The agents that still ran something there when the others were last moved off.
    busy: Option<BTreeSet<String>>,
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

/// A worker that could be updated.
struct Candidate {
    row: WorkerRow,
    connected: bool,
    build: BuildInfo,
    sandbox: SandboxCaps,
}

impl Candidate {
    fn takes(&self, release: &Manifest) -> bool {
        self.build.updates && self.build.target == release.target && self.build.build < release.build
    }
}

/// `text` from a worker, as one short line.
fn one_line(text: &str) -> String {
    text.chars().take(MAX_REASON_CHARS).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

fn parse<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    serde_json::from_str(text).map_err(|_| StoreError::Encode("roll-out"))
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
        // A worker builds the sandbox image of its own version, and this controller asks for its.
        if sandbox_image_version(DEFAULT_IMAGE) != Some(release.version.as_str())
            && let Some(c) = candidates.iter().find(|c| c.sandbox.ready)
        {
            return no(format!(
                "the release is version {}, and this controller would find no sandbox for its agents on worker {} \
                 with it: update the controller to that version first",
                release.version, c.row.id
            ));
        }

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

    /// Every worker that was not revoked.
    async fn candidates(&self) -> Result<Vec<Candidate>, StoreError> {
        fn stored<T: DeserializeOwned + Default>(row: &WorkerRow, name: &str) -> T {
            row.capabilities.get(name).and_then(|v| T::deserialize(v).ok()).unwrap_or_default()
        }
        let rows = self.store.list_workers().await?;
        let conns = self.conns();
        let candidates = rows.into_iter().filter(|row| !row.revoked).map(|row| {
            if let Some(c) = conns.get(&row.id).filter(|c| c.tx.is_some()) {
                let (build, sandbox) = (c.capabilities.build.clone(), c.capabilities.sandbox.clone());
                Candidate { row, connected: true, build, sandbox }
            } else {
                let (build, sandbox) = (stored(&row, "build"), stored(&row, "sandbox"));
                Candidate { row, connected: false, build, sandbox }
            }
        });
        Ok(candidates.collect())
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

    /// Starts the update of one more worker if one may go now, and ends the roll-out once nobody
    /// is left. Returns whether anything changed.
    async fn next_worker(self: &Arc<Self>, it: &mut Stored, stop: bool) -> Result<bool, WorkerOpError> {
        // Those that came back have all the time again the next time they are away.
        self.updates.away().retain(|id, _| !self.is_connected(id));
        let waiting: Vec<String> =
            it.rollout.workers.iter().filter(|w| w.state == WorkerUpdate::Waiting).map(|w| w.id.clone()).collect();
        if waiting.is_empty() && it.steps.is_empty() {
            it.end(stop);
            self.updates.away().clear();
            self.save_rollout(it).await?;
            return Ok(true);
        }
        if stop && !waiting.is_empty() {
            let why =
                it.failed_worker().map_or_else(|| "the update was stopped".to_owned(), |id| format!("{id} failed"));
            for id in &waiting {
                it.set(id, WorkerUpdate::Skipped, &format!("Not started: {why}"));
            }
            self.save_rollout(it).await?;
            return Ok(true);
        }
        if it.steps.len() >= it.at_once() {
            return Ok(false);
        }

        let candidates = self.candidates().await?;
        let (ready, new) = self.look_at_waiting(it, &waiting, &candidates).await?;
        if new {
            self.save_rollout(it).await?;
            return Ok(true);
        }
        let mut order = Vec::with_capacity(ready.len());
        for c in ready {
            // One that is at work and has sandboxes proves the most. Of those, the one with the
            // fewest checks to end is done the soonest.
            order.push(((c.row.draining, !c.sandbox.ready, self.checks_on(&c.row.id).await?), c));
        }
        order.sort_by_key(|(rank, _)| *rank);
        let away = it.away(Phase::Checks);
        let next = order.into_iter().map(|(_, c)| c).find(|c| self.may_leave(&c.row.id, &away));
        let Some(next) = next else { return Ok(false) };

        let id = next.row.id.clone();
        let step = Step {
            known: self.findings(&id).await,
            request: format!("wup_{}", ulid::Ulid::new().to_string().to_ascii_lowercase()),
            phase: Phase::Checks,
            sandboxes: next.sandbox.ready,
            drained_before: next.row.draining,
            worker: id,
        };
        it.set(&step.worker, WorkerUpdate::Updating, "Starts");
        it.steps.push(step);
        self.save_rollout(it).await?;
        Ok(true)
    }

    /// Says of each worker of `waiting` what it waits for, or that it gets no update. Returns those
    /// that could start now, and whether anything is new.
    async fn look_at_waiting<'c>(
        &self,
        it: &mut Stored,
        waiting: &[String],
        candidates: &'c [Candidate],
    ) -> Result<(Vec<&'c Candidate>, bool), StoreError> {
        let operations = self.store.active_worker_operations().await?;
        let (mut ready, mut offline, mut new) = (Vec::new(), Vec::new(), false);
        for id in waiting {
            let (state, text) = match candidates.iter().find(|c| c.row.id == *id) {
                None => (WorkerUpdate::Skipped, "Revoked".to_owned()),
                Some(c) if !c.connected => {
                    offline.push(id);
                    continue;
                }
                Some(c) if c.build.build >= it.rollout.build => (WorkerUpdate::Done, "Runs it already".into()),
                Some(c) if !c.build.updates => (WorkerUpdate::Skipped, "Needs a manual update once".into()),
                Some(c) => {
                    if let Some((_, op)) = operations.iter().find(|(worker, _)| worker == id) {
                        let kind = op.get("kind").and_then(Value::as_str).unwrap_or("operation");
                        (WorkerUpdate::Waiting, format!("Waits for its {kind} to end"))
                    } else {
                        ready.push(c);
                        (WorkerUpdate::Waiting, WAITS.into())
                    }
                }
            };
            new |= it.set(id, state, &text);
        }
        // The turn of those comes last: until then each may come back.
        for id in offline.into_iter().filter(|_| ready.is_empty()) {
            new |= if self.updates.waits_for(id) {
                it.set(id, WorkerUpdate::Waiting, "Offline: waits for it to come back")
            } else {
                it.set(id, WorkerUpdate::Skipped, "Offline at its turn")
            };
        }
        Ok((ready, new))
    }

    /// Whether `worker` may go while the workers of `away` are: at least as many stay at work as
    /// are away then, of all of them and of those each run may use, for the agents and the checks
    /// that leave need a place there. One may always go, and so may one that takes no work anyway.
    pub(crate) fn may_leave(&self, worker: &str, away: &[&str]) -> bool {
        let enough_stay = |at_work: &[String], away_of_them: usize| {
            let stay = at_work.iter().filter(|w| *w != worker && !away.contains(&w.as_str())).count();
            away_of_them == 0 || stay > away_of_them || !at_work.iter().any(|w| w == worker)
        };
        let at_work: Vec<String> = self.live_workers().into_iter().filter(|w| !w.draining).map(|w| w.id).collect();
        enough_stay(&at_work, away.len())
            && self
                .supervisors()
                .iter()
                .all(|run| enough_stay(&run.places(), away.iter().filter(|w| run.may_use(w)).count()))
    }

    /// Runs `change` on what this process knows of the update of `step`'s worker, starting it if
    /// this is the first the process hears of it.
    fn at_turn<T>(&self, step: &Step, change: impl FnOnce(&mut Live) -> T) -> T {
        let begin = || Live {
            request: step.request.clone(),
            since: Instant::now(),
            offered: None,
            cancelled: None,
            said: None,
            busy: None,
        };
        let mut live = self.updates.live();
        let live = live.entry(step.worker.clone()).or_insert_with(begin);
        if live.request != step.request {
            *live = begin();
        }
        change(live)
    }

    /// The worker's connection, and the build at its other end.
    fn build_of(&self, worker: &str) -> Option<(u64, u64)> {
        let conns = self.conns();
        conns.get(worker).filter(|c| c.tx.is_some()).map(|c| (c.conn_id, c.capabilities.build.build))
    }

    async fn look_at(self: &Arc<Self>, step: &Step, it: &Stored, stop: bool) -> Result<Next, WorkerOpError> {
        let release = &it.rollout;
        let Some(worker) = self.store.worker(&step.worker).await?.filter(|w| !w.revoked) else {
            return Ok(failed("The worker was revoked"));
        };
        if self.store.worker_operation(&step.request).await?.is_none() {
            let detail = format!("updating to {} (build {})", release.version, release.build);
            let mut op = new_op(&step.worker, UPDATE, &detail, &json!({"sha256": release.sha256}), 1, 0);
            if let Some(op) = op.as_object_mut() {
                op.insert("id".into(), json!(step.request));
            }
            op_update(&mut op, Some("running"), Some(UPDATE), None);
            self.store.put_worker_operation(&step.worker, &op).await?;
        }
        match step.phase {
            Phase::Checks | Phase::Finish | Phase::Settle if stop => Ok(Next::Stopped),
            Phase::Checks => self.look_at_checks(step, it).await,
            Phase::Finish | Phase::Settle => {
                // Again if someone put it back to work meanwhile.
                if !worker.draining {
                    self.drain(&step.worker, true).await?;
                }
                self.look_at_calls(step).await
            }
            Phase::Download | Phase::Install => self.look_at_release(step, release, stop).await,
            Phase::Check => self.look_at_health(step, release).await,
        }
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

    async fn look_at_checks(&self, step: &Step, it: &Stored) -> Result<Next, WorkerOpError> {
        let in_time = self.at_turn(step, |live| live.since).elapsed() < self.updates.limits.checks;
        Ok(match self.checks_on(&step.worker).await? {
            1 if in_time => Next::Wait("Waits for its check to end".into()),
            checks @ 2.. if in_time => Next::Wait(format!("Waits for its {checks} checks to end")),
            // Since it started, others can have gone offline, or not be back after a restart.
            _ if !self.may_leave(&step.worker, &it.away(Phase::Finish)) => {
                Next::Wait("Waits until more workers are at work".into())
            }
            _ => Next::Phase(Phase::Finish),
        })
    }

    async fn look_at_calls(&self, step: &Step) -> Result<Next, WorkerOpError> {
        let limits = &self.updates.limits;
        let limit = if step.phase == Phase::Finish { limits.finish } else { limits.settle };
        let in_time = self.at_turn(step, |live| live.since).elapsed() < limit;
        if self.build_of(&step.worker).is_none() {
            let gone = "The worker went offline before the update";
            return Ok(if in_time { Next::Wait("Offline: waits for it to come back".into()) } else { failed(gone) });
        }
        let open = self.store.open_execs(&step.worker).await?;
        let runs: Vec<&str> =
            open.iter().filter(|e| e.state == ExecState::Sent).map(|e| e.requested_by.as_str()).collect();
        let running = runs.len();
        if running > 0 && in_time {
            // All other calls there are held until these end, which can take as long as a whole test:
            // whoever runs none of them goes on elsewhere meanwhile.
            let busy: BTreeSet<String> = runs.into_iter().map(str::to_owned).collect();
            let new = self.at_turn(step, |live| live.busy.replace(busy.clone()).as_ref() != Some(&busy));
            if new
                && step.phase == Phase::Finish
                && let Err(e) = self.evacuate_all_but(&step.worker, &busy).await
            {
                tracing::warn!(worker = step.worker, error = %e, "not all agents could leave before the last calls end");
            }
            let calls = if running == 1 { "call" } else { "calls" };
            return Ok(Next::Wait(format!("Waits for {running} running {calls} to end")));
        }
        if step.phase == Phase::Settle {
            return Ok(Next::Phase(Phase::Download));
        }
        // Without a run, nobody waits for its agents.
        if !self.runs_at_work().is_empty()
            && let Err(e) = self.evacuate(&step.worker).await
        {
            return Ok(failed(format!("Its agents could not leave it: {e}")));
        }
        Ok(Next::Phase(Phase::Settle))
    }

    async fn look_at_release(&self, step: &Step, release: &Rollout, stop: bool) -> Result<Next, WorkerOpError> {
        let connection = self.build_of(&step.worker);
        let runs_it = connection.is_some_and(|(_, build)| build == release.build);
        let (said, since, offered, cancelled) =
            self.at_turn(step, |live| (live.said.clone(), live.since, live.offered, live.cancelled));
        match said {
            Some(UpdateStatus::Refused { reason }) => return Ok(failed(one_line(&reason))),
            Some(UpdateStatus::Cancelled) if stop => return Ok(Next::Stopped),
            Some(UpdateStatus::Cancelled) => return Ok(failed("The worker gave the update up")),
            // Refused although it runs it: root was asked twice.
            Some(UpdateStatus::Ended { outcome: UpdateOutcome::Installed | UpdateOutcome::Refused, .. }) if runs_it => {
                return Ok(Next::Phase(Phase::Check));
            }
            Some(UpdateStatus::Ended { outcome, reason }) => {
                let reason = one_line(&reason);
                return Ok(failed(match outcome {
                    UpdateOutcome::Installed if connection.is_none() => {
                        // The connection that said so is gone again.
                        return Ok(self.wait_for(step, since, runs_it));
                    }
                    UpdateOutcome::Installed => {
                        "Its machine says it was installed, but the worker runs another build".into()
                    }
                    UpdateOutcome::Refused => format!("Its machine refused the release: {reason}"),
                    UpdateOutcome::RolledBack => {
                        format!("The new version was undone, the one before runs again: {reason}")
                    }
                    UpdateOutcome::Failed => format!("Its machine needs a person: {reason}"),
                }));
            }
            Some(UpdateStatus::Staged) if step.phase == Phase::Download => return Ok(Next::Phase(Phase::Install)),
            Some(UpdateStatus::Downloading { .. }) if step.phase == Phase::Install => {
                return Ok(Next::Phase(Phase::Download));
            }
            _ => {}
        }

        if stop && step.phase == Phase::Download {
            let asked = cancelled.map(|(_, at)| at);
            if asked.is_some_and(|at| at.elapsed() >= self.updates.limits.cancel) {
                return Ok(Next::Stopped);
            }
            // Offline: the time runs too, and a worker that comes back later is told then.
            let conn_id = connection.map_or(0, |(conn_id, _)| conn_id);
            if cancelled.is_none_or(|(told, _)| told != conn_id) {
                self.at_turn(step, |live| live.cancelled = Some((conn_id, asked.unwrap_or_else(Instant::now))));
                let request = step.request.clone();
                self.answer(&step.worker, conn_id, ControllerMsg::CancelUpdate { request }).await;
            }
            return Ok(Next::Wait("Stops".into()));
        }
        if let Some((conn_id, _)) = connection
            && offered != Some(conn_id)
        {
            let offer = match self.offer(&step.request, &release.sha256).await {
                Ok(offer) => offer,
                Err(e) => return Ok(failed(format!("The stored release cannot be read: {e}"))),
            };
            self.at_turn(step, |live| live.offered = Some(conn_id));
            self.answer(&step.worker, conn_id, offer).await;
        }
        Ok(self.wait_for(step, since, runs_it))
    }

    /// Waits for the worker's next word about the release, within bounds.
    fn wait_for(&self, step: &Step, since: Instant, runs_it: bool) -> Next {
        let limits = &self.updates.limits;
        let limit = if step.phase == Phase::Download { limits.download } else { limits.install };
        if since.elapsed() < limit {
            return Next::Wait(match step.phase {
                Phase::Download => "Downloading".into(),
                _ => "Installing: its machine checks the release and restarts the worker".into(),
            });
        }
        if runs_it {
            // Root would have undone it by now.
            return Next::Phase(Phase::Check);
        }
        failed(match step.phase {
            Phase::Download => format!("Nothing of the release arrived for {} minutes", limit.as_secs() / 60),
            _ => format!("The new version did not come back within {} minutes", limit.as_secs() / 60),
        })
    }

    async fn offer(&self, request: &str, sha256: &str) -> Result<ControllerMsg, String> {
        let releases = self.updates.releases.get().ok_or("the controller has no releases yet")?;
        let release = releases.get(sha256).await.map_err(|e| e.to_string())?;
        let manifest = String::from_utf8(release.manifest_bytes).map_err(|e| e.to_string())?;
        Ok(ControllerMsg::Update { request: request.to_owned(), manifest, signature: release.signature })
    }

    /// What to do while the sandboxes of `step`'s worker, which runs the release, do not work as
    /// they did before; `None` once they do. It takes no agents until then, and keeps its place in
    /// the roll-out.
    fn look_at_sandboxes(&self, step: &Step) -> Option<Next> {
        let sandbox = {
            let conns = self.conns();
            // Whether it is there at all is the health check's.
            conns.get(&step.worker).filter(|c| c.tx.is_some())?.capabilities.sandbox.clone()
        };
        if !step.sandboxes || sandbox.ready {
            return None;
        }
        let limits = &self.updates.limits;
        let limit = if sandbox.preparing { limits.prepare } else { limits.check };
        let problem = one_line(sandbox.problem.as_deref().unwrap_or("it does not say why"));
        if self.at_turn(step, |live| live.since).elapsed() < limit {
            return Some(Next::Wait(format!("Installed: gets its sandboxes ready ({problem})")));
        }
        let reason = format!("The new version runs, but its agents would have no sandbox: {problem}");
        Some(Next::Failed { reason, keep_drained: true })
    }

    async fn look_at_health(self: &Arc<Self>, step: &Step, release: &Rollout) -> Result<Next, WorkerOpError> {
        if let Some(next) = self.look_at_sandboxes(step) {
            return Ok(next);
        }
        let checked = if step.drained_before {
            self.healthy(&step.worker, &step.known).await.map(drop)
        } else {
            self.undrain_as_before(&step.worker, &step.known).await.map(drop)
        };
        let problem = match checked {
            Ok(()) => {
                let drained = if step.drained_before { "; still drained, as before" } else { "" };
                return Ok(Next::Done(format!("Runs {} (build {}){drained}", release.version, release.build)));
            }
            Err(WorkerOpError::Store(e)) => return Err(e.into()),
            Err(e) => one_line(&e.to_string()),
        };
        if self.at_turn(step, |live| live.since).elapsed() < self.updates.limits.check {
            return Ok(Next::Wait("Installed: checks that it is healthy".into()));
        }
        Ok(Next::Failed { reason: format!("The new version runs, but {problem}"), keep_drained: true })
    }

    /// Ends the update of `step`'s worker: closes its operation, and puts it back to work if
    /// `undrain`, after its doctor and once it is connected. The caller saves `it`.
    async fn end_step(
        &self,
        it: &mut Stored,
        step: &Step,
        state: WorkerUpdate,
        text: &str,
        undrain: bool,
    ) -> Result<(), WorkerOpError> {
        if state == WorkerUpdate::Failed
            && let Some((conn_id, _)) = self.build_of(&step.worker)
        {
            // It may still be at it.
            self.answer(&step.worker, conn_id, ControllerMsg::CancelUpdate { request: step.request.clone() }).await;
        }
        if let Some((_, mut op)) = self.store.worker_operation(&step.request).await? {
            let ended = if state == WorkerUpdate::Done { "done" } else { "failed" };
            op_update(&mut op, Some(ended), None, Some(text.to_owned()));
            self.store.put_worker_operation(&step.worker, &op).await?;
        }
        if undrain && !step.drained_before {
            let params = json!({"reason": "update", "known": step.known});
            match self.request_worker_operation(&step.worker, "undrain", params).await {
                Ok(_) | Err(WorkerOpError::Revoked(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.updates.live().remove(&step.worker);
        it.steps.retain(|s| s.worker != step.worker);
        it.set(&step.worker, state, text);
        Ok(())
    }
}

impl Stored {
    /// How many workers may be under way: the first goes alone, as the proof that the release
    /// works. Then it is half of all, which is half of those left, rounded up.
    fn at_once(&self) -> usize {
        if self.proven { (self.rollout.workers.len() / 2).max(1) } else { 1 }
    }

    /// The workers whose update is at `phase` or further, but for those that took no work before.
    fn away(&self, phase: Phase) -> Vec<&str> {
        self.steps.iter().filter(|s| s.phase >= phase && !s.drained_before).map(|s| s.worker.as_str()).collect()
    }

    /// The first worker of the list whose update failed, if one did.
    fn failed_worker(&self) -> Option<&str> {
        self.rollout.workers.iter().find(|w| w.state == WorkerUpdate::Failed).map(|w| w.id.as_str())
    }

    /// `stopped`: the owner asked for it, or a worker's update failed.
    fn end(&mut self, stopped: bool) {
        self.rollout.state = if self.failed_worker().is_some() {
            RolloutState::Failed
        } else if stopped {
            RolloutState::Stopped
        } else {
            RolloutState::Done
        };
        self.rollout.ended_at = Some(now_ms());
        tracing::info!(id = %self.rollout.id, state = ?self.rollout.state, "a roll-out ended");
    }

    /// Sets how `worker` stands. Returns whether that is new.
    fn set(&mut self, worker: &str, state: WorkerUpdate, text: &str) -> bool {
        let Some(w) = self.rollout.workers.iter_mut().find(|w| w.id == worker) else { return false };
        if w.state == state && w.text == text {
            return false;
        }
        w.state = state;
        text.clone_into(&mut w.text);
        true
    }
}

fn encode(it: &Stored) -> Result<String, StoreError> {
    serde_json::to_string(it).map_err(|_| StoreError::Encode("roll-out"))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{enroll_as, hub_with_worker};
    use super::*;
    use andaime_proto::Capabilities;

    #[tokio::test]
    async fn a_worker_that_builds_its_image_is_waited_for_and_takes_no_agents() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let step = Step {
            worker: id.clone(),
            request: "wup_1".into(),
            phase: Phase::Check,
            drained_before: false,
            known: Findings::default(),
            sandboxes: true,
        };
        let attach = |sandbox: SandboxCaps| hub.attach(&id, Capabilities { sandbox, ..Capabilities::default() });
        assert!(hub.look_at_sandboxes(&step).is_none(), "offline: the health check says so");
        tokio::time::pause();
        let building =
            SandboxCaps { preparing: true, problem: Some("building the image".into()), ..SandboxCaps::default() };
        let _session = attach(building);
        let text = "Installed: gets its sandboxes ready (building the image)";
        assert!(matches!(hub.look_at_sandboxes(&step), Some(Next::Wait(t)) if t == text));
        tokio::time::advance(LIMITS.prepare - Duration::from_secs(1)).await;
        assert!(matches!(hub.look_at_sandboxes(&step), Some(Next::Wait(_))));
        tokio::time::advance(Duration::from_secs(1)).await;
        let late = hub.look_at_sandboxes(&step);
        assert!(
            matches!(late, Some(Next::Failed { reason, keep_drained: true }) if reason.contains("building the image"))
        );

        // What will not mend itself is not waited for that long, nor what did not work before.
        let _session = attach(SandboxCaps { problem: Some("no Docker".into()), ..SandboxCaps::default() });
        assert!(matches!(hub.look_at_sandboxes(&step), Some(Next::Failed { .. })));
        assert!(hub.look_at_sandboxes(&Step { sandboxes: false, ..step.clone() }).is_none());
        let _session = attach(SandboxCaps { ready: true, ..SandboxCaps::default() });
        assert!(hub.look_at_sandboxes(&step).is_none());
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_worker_offline_at_its_turn_gets_time_to_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let waiting = rolling(std::slice::from_ref(&id));
        let turn = async || {
            let mut it = waiting.clone();
            fill(&hub, &mut it).await;
            let worker = hub.rollout().await.unwrap().unwrap().workers.remove(0);
            (worker.state, worker.text)
        };
        // The clock runs while the store works: paused, it would leap to whatever is due next.
        let pass = async |time| {
            tokio::time::pause();
            tokio::time::advance(time).await;
            tokio::time::resume();
        };
        let offline = "Offline: waits for it to come back".to_owned();
        assert_eq!(turn().await, (WorkerUpdate::Waiting, offline.clone()));

        // Back in time, it has its turn, and the time starts anew the next time it is away.
        pass(LIMITS.away - Duration::from_secs(20)).await;
        assert_eq!(turn().await.0, WorkerUpdate::Waiting);
        connect(&hub, &id);
        assert_eq!(turn().await.0, WorkerUpdate::Updating);
        hub.conns().clear();
        pass(Duration::from_secs(21)).await;
        assert_eq!(turn().await, (WorkerUpdate::Waiting, offline));

        pass(LIMITS.away).await;
        assert_eq!(turn().await, (WorkerUpdate::Skipped, "Offline at its turn".into()));
        hub.store.close().await;
    }

    impl Hub {
        /// Has `worker` be under way.
        pub(crate) fn begins_to_leave(&self, worker: &str) {
            self.at_turn(&step(worker, Phase::Checks), |_| ());
        }
    }

    fn old_build() -> Capabilities {
        let build = BuildInfo { build: 1, updates: true, ..BuildInfo::default() };
        Capabilities { build, ..Capabilities::default() }
    }

    fn step(worker: &str, phase: Phase) -> Step {
        Step {
            worker: worker.to_owned(),
            request: format!("wup_{worker}"),
            phase,
            drained_before: false,
            known: Findings::default(),
            sandboxes: false,
        }
    }

    /// A roll-out to `workers` that has just begun.
    fn rolling(workers: &[String]) -> Stored {
        let waiting = |id: &String| RolloutWorker { id: id.clone(), state: WorkerUpdate::Waiting, text: WAITS.into() };
        let rollout = Rollout {
            id: "000001".into(),
            state: RolloutState::Running,
            version: "0.2.0".into(),
            commit: "abc".into(),
            build: 2,
            sha256: "ab".into(),
            started_at: 1,
            ended_at: None,
            workers: workers.iter().map(waiting).collect(),
        };
        Stored { rollout, steps: Vec::new(), proven: false }
    }

    /// Starts as many workers as may go now, and says which are under way.
    async fn fill(hub: &Arc<Hub>, it: &mut Stored) -> Vec<String> {
        while it.rollout.ended_at.is_none() && hub.next_worker(it, false).await.unwrap() {}
        it.steps.iter().map(|s| s.worker.clone()).collect()
    }

    /// Connects `worker` with a healthy doctor.
    fn connect(hub: &Arc<Hub>, worker: &str) {
        let (hub, id, mut session) = (Arc::clone(hub), worker.to_owned(), hub.attach(worker, old_build()));
        tokio::spawn(async move {
            while let Some(msg) = session.recv().await {
                if let ControllerMsg::Exec { exec_id, .. } = msg {
                    let report = json!({"workspace": true, "ok": true, "problems": [], "problem_count": 0});
                    hub.answered(&id, &exec_id, andaime_core::ToolOutput::ok(report.to_string())).await;
                }
            }
        });
    }

    /// A hub with `count` workers, all connected.
    async fn fleet(dir: &std::path::Path, count: usize) -> (Arc<Hub>, Vec<String>) {
        let (hub, first) = hub_with_worker(dir).await;
        let mut ids = vec![first];
        for n in 1..count {
            ids.push(enroll_as(&hub.store, &format!("vm-{n}")).await);
        }
        for id in &ids {
            connect(&hub, id);
        }
        (hub, ids)
    }

    /// Ends the update of the one under way, as one that worked.
    fn first_is_done(it: &mut Stored) {
        let first = it.steps.remove(0).worker;
        it.set(&first, WorkerUpdate::Done, "Runs 0.2.0");
        it.proven = true;
    }

    #[tokio::test]
    async fn the_first_goes_alone_and_then_no_more_than_stay_at_work() {
        for (workers, at_once) in [(1, 0), (2, 1), (3, 1), (4, 2), (6, 3), (7, 3), (20, 10)] {
            let dir = tempfile::tempdir().unwrap();
            let (hub, ids) = fleet(dir.path(), workers).await;
            let mut it = rolling(&ids);
            assert_eq!(fill(&hub, &mut it).await, ids[..1], "{workers} workers: the first alone");
            first_is_done(&mut it);
            assert_eq!(fill(&hub, &mut it).await, ids[1..=at_once], "{workers} workers");
            hub.store.close().await;
        }
    }

    #[tokio::test]
    async fn workers_that_take_no_work_do_not_count_as_staying() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, ids) = fleet(dir.path(), 7).await;
        // Drained: the first and the second. Offline: the last. Four are at work.
        hub.drain(&ids[0], true).await.unwrap();
        hub.drain(&ids[1], true).await.unwrap();
        hub.conns().remove(&ids[6]);
        let mut it = rolling(&ids);
        assert_eq!(fill(&hub, &mut it).await, [ids[2].clone()], "one at work proves more than a drained one");
        first_is_done(&mut it);
        // A drained one takes nothing away from the work.
        assert_eq!(fill(&hub, &mut it).await, [ids[3].clone(), ids[4].clone(), ids[0].clone()]);
        assert!(it.steps[2].drained_before);
        hub.store.close().await;
    }

    #[tokio::test]
    async fn the_one_with_the_fewest_checks_goes_first() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, ids) = fleet(dir.path(), 4).await;
        let _two = [hub.keep(&ids[0]), hub.keep(&ids[0])];
        let _one = hub.keep(&ids[1]);
        let mut it = rolling(&ids);
        assert_eq!(fill(&hub, &mut it).await, [ids[2].clone()]);
        first_is_done(&mut it);
        assert_eq!(fill(&hub, &mut it).await, [ids[3].clone(), ids[1].clone()]);
        hub.store.close().await;
    }

    /// Two of four are offline once the checks of the second have ended: with it gone as well,
    /// nobody would be at work.
    #[tokio::test]
    async fn a_worker_stays_until_enough_others_are_at_work() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, ids) = fleet(dir.path(), 4).await;
        let mut it = rolling(&ids);
        it.steps = vec![step(&ids[0], Phase::Download), step(&ids[1], Phase::Checks)];
        hub.conns().retain(|id, _| ids[..2].contains(id));
        let look = async || hub.look_at(&it.steps[1], &it, false).await.unwrap();
        assert!(matches!(look().await, Next::Wait(t) if t == "Waits until more workers are at work"));
        connect(&hub, &ids[2]);
        connect(&hub, &ids[3]);
        assert!(matches!(look().await, Next::Phase(Phase::Finish)));
        hub.store.close().await;
    }

    #[test]
    fn a_roll_out_of_the_version_before_is_read() {
        let before = |step: &str| {
            format!(
                r#"{{"id":"000007","state":"running","version":"0.1.0","commit":"abc","build":2,"sha256":"ab",
                "started_at":1,"ended_at":null,"workers":[{{"id":"w-01","state":"updating","text":"Downloading"}}],
                "step":{step}}}"#
            )
        };
        let one = r#"{"worker":"w-01","request":"wup_1","phase":"download","drained_before":true,
            "known":{"problems":["a: broken"],"count":1},"sandboxes":true}"#;
        let it: Stored = parse(&before(one)).unwrap();
        assert_eq!((it.steps.len(), it.steps[0].phase, it.proven), (1, Phase::Download, false));
        assert!(it.steps[0].drained_before && it.steps[0].sandboxes && it.steps[0].known != Findings::default());
        assert!(parse::<Stored>(&before("null")).unwrap().steps.is_empty());
        assert!(parse::<Stored>(&before(r#"{"worker":"w-01"}"#)).is_err(), "what cannot be read is no empty list");

        let mut now = rolling(&["w-01".into(), "w-02".into()]);
        now.steps = vec![step("w-01", Phase::Install), step("w-02", Phase::Checks)];
        now.proven = true;
        let again: Stored = parse(&encode(&now).unwrap()).unwrap();
        assert_eq!((again.steps.len(), again.steps[1].phase, again.proven), (2, Phase::Checks, true));
    }
}
