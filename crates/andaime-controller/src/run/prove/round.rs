//! Rounds: the proofs run on main, one after another in one clean checkout.
//!
//! A round is kept in the store before anything of it is asked for, so after a restart the same
//! calls are asked for again and the worker's journal answers those that ran. Only a worker that
//! went away or gave no answer makes a new round.

mod believe;
mod due;
mod found;
mod site;
mod state;

use self::believe::{Down, Elsewhere};
pub(super) use self::due::order;
use self::due::{due, with_what_broke};
pub(super) use self::site::Site;
pub(crate) use self::state::{Memory, Round, ask_now, memory};
use self::state::{TimedOut, asked_key, key};
use super::apart;
use super::doubt::Looking;
use super::look;
use super::next::Case;
use super::places;
use super::script::Seen;
use super::shaky;
use super::{Recipe, Standing, Tally, standing};
use crate::git::MAIN;
use crate::run::done::{is_done, short};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec};
use crate::run::repo;
use crate::run::{RunCtx, RunEvent, run_paused, wait_while_paused};
use andaime_store::{Level, ProofResult, ProofRunRow, StoreError, now_ms};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the prover looks.
const LOOK: Duration = Duration::from_secs(15);
/// A round starts no further proof after this long. The next round goes on with the oldest.
const ROUND_MS: i64 = 25 * 60_000;
/// After a round that could not run: this long for each failure in a row.
const PAUSE: Duration = Duration::from_secs(60);
/// So many rounds in a row that could not run, and the owner is told.
const TELL_AFTER: u32 = 3;

/// What every outcome finds while main holds nothing but the brief and documents.
pub(super) const NOTHING_THERE: &str = "Nothing of the product is on main yet.";

/// Proves a run's outcomes and hands out the work they need, until the run ends.
pub async fn run_prover(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    let mut prover = Prover::new(ctx, exec);
    if let Err(error) = places::clear(&prover.ctx).await {
        tracing::warn!(%error, "what an earlier search for a cause left on the workers could not be cleared");
    }
    loop {
        if is_done(&prover.ctx).await || !wait_while_paused(&prover.ctx, &mut events).await {
            return;
        }
        if let Err(error) = prover.look().await {
            tracing::warn!(%error, "the outcomes could not be looked at");
        }
        tokio::select! {
            () = prover.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(LOOK) => {}
        }
    }
}

/// How long the prover lets something be before it does more about it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Patience {
    /// A paused piece of work that other outcomes wait for, in milliseconds. Whatever takes up paused work
    /// had its turn by then.
    pub paused: i64,
    /// The same for one that a builder is at.
    pub slow: i64,
    /// All that is not part of a round, while one goes on.
    pub round: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self { paused: 10 * 60_000, slow: 60 * 60_000, round: Duration::from_secs(60) }
    }
}

pub(super) struct Prover {
    pub ctx: RunCtx,
    pub exec: Arc<dyn GateExec>,
    pub patience: Patience,
    /// Rounds in a row that could not run.
    failures: u32,
    not_before: Instant,
    /// The tests the auditor compares with the product now, by their outcome.
    pub looking: HashMap<String, Looking>,
}

/// The workers that can take a checkout of main, the least busy first.
pub(super) fn idle_first(ctx: &RunCtx, exec: &dyn GateExec) -> Vec<String> {
    let away = &ctx.settings.exclude_workers;
    let mut online: Vec<String> = exec.workers().into_iter().filter(|w| !away.contains(w) && exec.stays(w)).collect();
    online.sort_by_cached_key(|w| {
        let load = exec.worker_capacity(w).map_or(0, |c| c.running * 100 / c.capacity.max(1));
        let info = exec.worker_info(w).unwrap_or_default();
        (info.strained || info.short_of_disk, info.pressure / 50, load, w.clone())
    });
    online
}

/// The least busy worker that can take a checkout of main.
pub(super) fn least_busy(ctx: &RunCtx, exec: &dyn GateExec) -> Result<String, GateError> {
    idle_first(ctx, exec).into_iter().next().ok_or(GateError::NoWorker)
}

impl Prover {
    pub(super) fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Self {
        let patience = Patience::default();
        Self { ctx, exec, patience, failures: 0, not_before: Instant::now(), looking: HashMap::new() }
    }

    /// The outcomes that can be tried, in order.
    pub(super) async fn cases(&self) -> Result<Vec<Case>, StoreError> {
        let mut cases = Vec::new();
        for (row, last) in super::list(&self.ctx).await? {
            if let Some((version, proof)) = super::proof(&self.ctx, &row.id).await? {
                cases.push(Case { row, last, version, proof });
            }
        }
        Ok(cases)
    }

    /// Has the brief read and the tests written that are missing, tries the outcomes when they are
    /// due, then sees to those that do not work, and last to those that were given up. Until the first
    /// wave has a plan, nothing new is begun on an outcome.
    pub(super) async fn look(&mut self) -> Result<(), GateError> {
        self.read_brief().await?;
        self.take_off().await?;
        let waits = Box::pin(self.wave()).await?;
        self.clear_cards().await?;
        shaky::mend(&self.ctx, now_ms()).await?;
        if waits {
            return Box::pin(self.on_main(false)).await.map(drop);
        }
        let writing = self.write().await?;
        let tried = Box::pin(self.on_main(true)).await?;
        let again = self.take_up().await?;
        let Some((mut memory, rests)) = tried else { return Ok(()) };
        let rests = rests && !writing && !again;
        if rests != memory.rests {
            memory.rests = rests;
            self.keep(&memory).await?;
            if rests {
                self.say_rest().await?;
            }
        }
        Ok(())
    }

    /// Tries the outcomes on main when they are due, and hands out what those that do not work need, if
    /// they are to be worked on (`go`). Returns whether nothing can be done about any of them; `None`
    /// while there is nothing to try.
    async fn on_main(&mut self, go: bool) -> Result<Option<(Memory, bool)>, GateError> {
        let mut cases = self.cases().await?;
        if cases.is_empty() {
            return Ok(None);
        }
        let Some((version, recipe)) = super::recipe(&self.ctx).await? else { return Ok(None) };
        // Taken before main is read: what lands after this is not in what is tried.
        let since = now_ms();
        let Some(main) = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await? else { return Ok(None) };
        let mut memory = memory(&self.ctx.store, self.ctx.run_id).await?;
        if memory.main != main {
            memory.main.clone_from(&main);
            self.keep(&memory).await?;
        }
        // Those that make machines are tried beside the rounds, by `run_apart`, and so is what somebody waits for.
        let (machines, beside) = (super::machines(&self.ctx), apart::under_way(&self.ctx).await?);
        let ours = |c: &&Case| !c.proof.makes_machines(&machines) && !beside.contains_key(&c.row.id);
        let mut here: Vec<Case> = cases.iter().filter(ours).cloned().collect();
        if Instant::now() >= self.not_before && !here.is_empty() {
            let asked = self.ctx.store.meta(&asked_key(self.ctx.run_id)).await?.is_some();
            let mut landed = self.landed(&cases).await?;
            landed.retain(|id| here.iter().any(|c| c.row.id == *id));
            let timed_out = memory.timed_out.as_ref().filter(|t| t.commit == main && t.recipe == version).map(|t| t.at);
            let due = asked || due(&here, version, &main, memory.last, !landed.is_empty(), timed_out, now_ms());
            if due || memory.round.is_some() {
                with_what_broke(&here, &mut landed);
                order(&mut here, &landed);
                let done = self.round(&mut memory, (&main, since), (version, &recipe), (&here, go)).await;
                self.after(&mut memory, done, asked).await?;
                cases = self.cases().await?;
            }
        }
        let rests = go && self.next(&cases, version, &main).await?;
        Ok(Some((memory, rests)))
    }

    /// Says once that no outcome is worked on, and what each of those that do not work waits for.
    async fn say_rest(&self) -> Result<(), StoreError> {
        let all = super::list(&self.ctx).await?;
        let works = |last: Option<&ProofRunRow>, row| standing(row, last) == Standing::Works;
        if all.iter().all(|(row, last)| row.data.is_approval() || works(last.as_ref(), row)) {
            return Ok(()); // the merge gate ends the run
        }
        let mut detail = String::new();
        for (row, last) in &all {
            let why = match standing(row, last.as_ref()) {
                Standing::Works => continue,
                Standing::Stuck => "stuck, and tried again after a pause",
                Standing::Waits => "waits for you",
                Standing::Untested => "has no test yet",
                Standing::Broke | Standing::ToDo => "needs one of the others first, or its test has to be mended",
            };
            detail += &format!("{}: {why}. {}\n", row.id, row.data.says);
        }
        let title = format!("Nothing is worked on for now: {}", Tally::of(&all));
        self.tell(Level::Warn, "", title, detail).await;
        Ok(())
    }

    /// All that is no part of a round, while one goes on: tests are begun, and work is handed out on what the
    /// outcomes showed so far. A round takes up to half an hour.
    async fn meanwhile(&mut self) -> Result<(), GateError> {
        self.take_off().await?;
        self.write().await?;
        let cases = self.cases().await?;
        let Some((recipe, _)) = super::recipe(&self.ctx).await? else { return Ok(()) };
        let Some(main) = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await? else { return Ok(()) };
        self.next(&cases, recipe, &main).await?;
        Ok(())
    }

    async fn keep(&self, memory: &Memory) -> Result<(), StoreError> {
        let text = serde_json::to_string(memory).map_err(|_| StoreError::Encode("the prover's round"))?;
        self.ctx.store.set_meta(&key(self.ctx.run_id), &text).await?;
        // The panel shows what is tried now.
        self.ctx.emit(RunEvent::Run);
        Ok(())
    }

    async fn round(
        &mut self,
        memory: &mut Memory,
        (main, since): (&str, i64),
        (version, recipe): (u32, &Recipe),
        cases: (&[Case], bool),
    ) -> Result<(), GateError> {
        let project = self.ctx.settings.project.clone();
        let stands = |r: &Round| r.recipe == version && self.exec.workers().contains(&r.worker);
        let mut round = match memory.round.take() {
            Some(round) if stands(&round) => round,
            old => {
                if let Some(old) = old {
                    enqueue_dir_clean(&self.ctx, &old.worker, &old.dir).await?;
                }
                let ulid = repo::new_ulid();
                memory.last = since;
                memory.timed_out = None;
                Round {
                    commit: main.to_owned(),
                    worker: least_busy(&self.ctx, self.exec.as_ref())?,
                    dir: repo::settle_dir(&project, self.ctx.run_id, 0, &ulid),
                    ids: format!("prove.{}.{ulid}", self.ctx.run_id),
                    recipe: version,
                    since,
                    now: None,
                }
            }
        };
        let mut elsewhere = None;
        let done = self.tried_all(memory, &mut round, recipe, cases, &mut elsewhere).await;
        if let Some(Elsewhere { round, .. }) = elsewhere {
            enqueue_dir_clean(&self.ctx, &round.worker, &round.dir).await?;
        }
        done
    }

    /// Tries the outcomes `cases` in `round`, in their order. `go`: they are to be worked on, which does not
    /// wait for the end of the round. `elsewhere`: the checkout on another worker, once one is asked.
    async fn tried_all(
        &mut self,
        memory: &mut Memory,
        round: &mut Round,
        recipe: &Recipe,
        (cases, go): (&[Case], bool),
        elsewhere: &mut Option<Elsewhere>,
    ) -> Result<(), GateError> {
        let project = self.ctx.settings.project.clone();
        memory.round = Some(round.clone());
        self.keep(memory).await?;
        let _kept = self.exec.keep(&round.worker);
        tracing::info!(commit = %short(&round.commit), worker = %round.worker, "the outcomes are tried on main");
        let exec = Arc::clone(&self.exec);
        let cancel = self.ctx.shutdown.clone();
        let at = round.clone();
        let site = Site { exec: exec.as_ref(), cancel: &cancel, worker: &at.worker, dir: &at.dir, ids: &at.ids };
        // Before anything is built, a try finds no fault in the product and none in the test. A test that
        // falls over there would be mended for nothing, and one that passes there says nothing either.
        let unbuilt = if look::bare(&self.ctx).await {
            // What is said to have worked did so with a stand-in alone, or is gone.
            self.ctx.store.outcomes_begin_anew(&project).await?;
            Some(Seen::none(ProofResult::NotStarted, NOTHING_THERE.to_owned(), String::new()))
        } else {
            site.checkout(&project, &at.commit).await?;
            site.build(recipe).await?
        };
        // A build that did not end in time says nothing about any outcome: try it again after a pause.
        if let Some(seen) = unbuilt.as_ref().filter(|seen| seen.result == ProofResult::TimedOut) {
            memory.timed_out = Some(TimedOut { commit: at.commit.clone(), recipe: at.recipe, at: now_ms() });
            tracing::warn!(commit = %short(&at.commit), worker = %at.worker, detail = %seen.detail,
                "the product was not built in time on main");
            return Ok(());
        }
        // One that cannot be tried does not keep the others from it; two in a row are the worker's fault.
        let mut failed = None;
        let mut in_a_row = false;
        let (mut down, mut before) = (Down::default(), Instant::now());
        // Whether others were tried in this checkout before.
        let mut others = false;
        for case in cases {
            if case.last.as_ref().is_some_and(|l| l.run.began == at.since) {
                others = true;
                continue; // it was tried before the restart
            }
            if self.tried_beside(&case.row.id, at.since).await? {
                continue; // on a main at least as new
            }
            if now_ms().saturating_sub(at.since) > ROUND_MS || run_paused(&self.ctx).await {
                break;
            }
            if go && before.elapsed() >= self.patience.round {
                Box::pin(self.meanwhile()).await?;
                before = Instant::now();
            }
            let began = Instant::now();
            round.now = Some((case.row.id.clone(), now_ms()));
            memory.round = Some(round.clone());
            self.keep(memory).await?;
            let seen = if let Some(seen) = unbuilt.as_ref().or(down.known()) {
                Ok(seen.clone())
            } else {
                let mut tried = Box::pin(site.tried(recipe, at.recipe, case));
                loop {
                    tokio::select! {
                        biased;
                        seen = &mut tried => break seen,
                        // One test can take ten minutes, and nobody is to wait for work as long.
                        () = tokio::time::sleep(self.patience.round), if go => {
                            if let Err(error) = Box::pin(self.meanwhile()).await {
                                tracing::warn!(%error, "no work could be handed out while an outcome is tried");
                            }
                            before = Instant::now();
                        }
                    }
                }
            };
            if let Ok(seen) = &seen {
                down.saw(seen);
            }
            let (worker, seen) = match seen {
                Ok(seen) => self.believed((case, others), &at, recipe, seen, elsewhere).await?,
                Err(GateError::Worker(why)) if !in_a_row => {
                    tracing::warn!(outcome = %case.row.id, %why, "an outcome could not be tried on main");
                    failed = Some(GateError::Worker(why));
                    in_a_row = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            in_a_row = false;
            others = true;
            let ms = i64::try_from(began.elapsed().as_millis()).unwrap_or(i64::MAX);
            self.found(case, &Round { worker, ..at.clone() }, ms, seen).await?;
        }
        failed.map_or(Ok(()), Err)
    }

    /// Whether the outcome `id` is tried beside the round that began at `since`, or was since then.
    async fn tried_beside(&self, id: &str, since: i64) -> Result<bool, StoreError> {
        Ok(apart::under_way(&self.ctx).await?.contains_key(id) || self.newer(id, since).await?)
    }

    /// Ends a round: its checkout goes, and one that could not run is tried again after a pause.
    async fn after(&mut self, memory: &mut Memory, done: Result<(), GateError>, asked: bool) -> Result<(), StoreError> {
        if matches!(done, Err(GateError::Stopped)) {
            return Ok(()); // it goes on after the restart
        }
        if let Some(round) = memory.round.take() {
            let clean = enqueue_dir_clean(&self.ctx, &round.worker, &round.dir).await;
            if let Err(error) = clean {
                tracing::warn!(%error, "could not queue the outcomes' checkout for cleanup");
            }
        }
        self.keep(memory).await?;
        let Err(error) = done else {
            self.failures = 0;
            if asked {
                self.ctx.store.take_meta(&asked_key(self.ctx.run_id)).await?;
            }
            return Ok(());
        };
        self.failures = self.failures.saturating_add(1);
        self.not_before = Instant::now() + PAUSE.saturating_mul(self.failures.min(10));
        tracing::warn!(failures = self.failures, %error, "the outcomes could not be tried on main");
        if self.failures == TELL_AFTER {
            let title = "The finished product could not be tried".to_owned();
            self.tell(Level::Warn, "", title, format!("{TELL_AFTER} times in a row; the last time: {error}")).await;
        }
        Ok(())
    }
}
