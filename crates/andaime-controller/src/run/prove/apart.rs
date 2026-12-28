//! Outcomes tried on main beside the rounds: those whose tests make machines of their own, and those that somebody
//! waits for.
//!
//! "Installs with one command on a fresh server" is true only on a fresh server. A test of that takes a
//! place at a service that gives machines ([`Services`](crate::services::Services)), and then minutes. In a
//! round, which tries one outcome after another, a few of them would keep all others waiting, and a batch would
//! land without its trial. So they are tried here: a few at once, each in a checkout of its own on another
//! worker, when work on them landed and else once an hour.
//!
//! A round tries all outcomes one after another, which took 11 to 30 minutes in every project looked at. An outcome
//! on which work landed meanwhile, or whose test is new, waited for the end of it and then for its turn in the next,
//! and nobody could go on with it. So it is tried here at once too, and the round leaves it out.
//!
//! What is under way is in the store before anything is asked for, so after a restart the same calls are asked
//! for again and the worker's journal answers those that ran.

use super::next::Case;
use super::round::{NOTHING_THERE, Prover, Round, Site, idle_first};
use super::script::Seen;
use super::{Recipe, look};
use crate::git::MAIN;
use crate::run::done::is_done;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec};
use crate::run::{RunCtx, repo, wait_while_paused};
use andaime_store::{ProofResult, StoreError, now_ms};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

/// How often it looks whether something is to be tried.
const LOOK: Duration = Duration::from_secs(15);
/// So many of a project that make machines are tried at once: the places are few, and agents need them too.
const AT_ONCE: usize = 2;
/// So many of the others.
const WAITED_FOR: usize = 3;
/// Main moves often; an outcome is tried again at most this often, unless work on it landed.
const EVERY_MS: i64 = 60 * 60_000;
/// After one that could not be tried: this long for each failure in a row, up to an hour.
const PAUSE: Duration = Duration::from_secs(5 * 60);

/// What is under way, by the outcome.
type Memory = BTreeMap<String, Round>;

/// What the store says is under way.
pub(super) async fn under_way(ctx: &RunCtx) -> Result<Memory, StoreError> {
    let text = ctx.store.meta(&key(ctx.run_id)).await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
}

/// What of an outcome could not be tried: how often in a row, and when it may be again.
type Failed = HashMap<String, (u32, Instant)>;

fn key(run_id: i64) -> String {
    format!("prove.apart.{run_id}")
}

/// Whether `case` is to be tried on `main` now. `landed`: work on it landed since it was tried.
fn due(case: &Case, recipe: u32, main: &str, landed: bool, now: i64) -> bool {
    match case.said(recipe) {
        None => true,
        Some(last) => last.run.commit != main && (landed || now.saturating_sub(last.at) >= EVERY_MS),
    }
}

/// Whether somebody waits to hear how `case` does on `main`: work on it `landed`, or its test is new.
fn waited_for(case: &Case, main: &str, landed: bool) -> bool {
    case.last.as_ref().is_none_or(|l| l.run.proof != case.version || (landed && l.run.commit != main))
}

pub(super) struct Apart {
    prover: Prover,
    memory: Mutex<Memory>,
}

/// Tries outcomes beside the rounds, until the run ends.
pub async fn run_apart(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    let apart = loop {
        match Apart::new(ctx.clone(), Arc::clone(&exec)).await {
            Ok(apart) => break Arc::new(apart),
            Err(error) => tracing::warn!(%error, "no outcome can be tried beside the rounds yet"),
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(LOOK) => {}
        }
    };
    let mut going: JoinSet<(String, Result<(), GateError>)> = JoinSet::new();
    let mut failed = Failed::new();
    loop {
        if is_done(&ctx).await || !wait_while_paused(&ctx, &mut events).await {
            return;
        }
        match apart.due(&failed).await {
            Ok(all) => {
                for (case, round, recipe) in all {
                    let apart = Arc::clone(&apart);
                    going.spawn(async move { (case.row.id.clone(), apart.one(&case, &round, &recipe).await) });
                }
            }
            Err(error) => tracing::warn!(%error, "could not look which outcomes are to be tried beside the rounds"),
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            Some(Ok((outcome, done))) = going.join_next() => {
                if let Err(error) = apart.ended(&outcome, done, &mut failed).await {
                    tracing::warn!(%outcome, %error, "could not end the try of an outcome");
                }
            }
            () = tokio::time::sleep(LOOK) => {}
        }
    }
}

impl Apart {
    pub(super) async fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Result<Self, StoreError> {
        // Those of before the restart are begun again by `due`, which finds none of them under way.
        let resumed =
            under_way(&ctx).await?.into_iter().map(|(id, round)| (id, Round { now: None, ..round })).collect();
        Ok(Self { prover: Prover::new(ctx, exec), memory: Mutex::new(resumed) })
    }

    fn ctx(&self) -> &RunCtx {
        &self.prover.ctx
    }

    async fn keep(&self, memory: &Memory) -> Result<(), StoreError> {
        let text = serde_json::to_string(memory).map_err(|_| StoreError::Encode("the outcomes tried apart"))?;
        self.ctx().store.set_meta(&key(self.ctx().run_id), &text).await
    }

    /// Those to begin now, noted as under way.
    pub(super) async fn due(&self, failed: &Failed) -> Result<Vec<(Case, Round, Recipe)>, GateError> {
        let ctx = self.ctx();
        let machines = super::machines(ctx);
        let makes = |case: &Case| case.proof.makes_machines(&machines);
        let from = ctx.hub.services().and_then(|all| all.place_workers(&ctx.settings.project));
        let reaches =
            |case: &Case, worker: &String| !makes(case) || from.as_ref().is_none_or(|from| from.contains(worker));
        let mut cases = self.prover.cases().await?;
        let Some((version, recipe)) = super::recipe(ctx).await? else { return Ok(Vec::new()) };
        // Taken before main is read: what lands after this is not in what is tried.
        let since = now_ms();
        let Some(main) = ctx.repos.rev(&ctx.settings.project, MAIN).await? else { return Ok(Vec::new()) };
        let landed = self.prover.landed(&cases).await?;
        let now = super::round::memory(&ctx.store, ctx.run_id).await?.round.and_then(|round| round.now);
        // First what somebody waits for, then what was not looked at for the longest.
        cases.sort_by_key(|c| (!landed.contains(&c.row.id), c.last.as_ref().map_or(0, |l| l.at), c.row.rank));

        let mut memory = self.memory.lock().await;
        let in_round = |c: &Case| now.as_ref().is_some_and(|(id, _)| *id == c.row.id);
        let waited_for = |c: &Case| waited_for(c, &main, landed.contains(&c.row.id)) && !in_round(c);
        cases.retain(|c| makes(c) || memory.contains_key(&c.row.id) || waited_for(c));
        // One that has no test any more does not go on after a restart.
        let over = |(id, round): &(&String, &Round)| round.now.is_none() && !cases.iter().any(|c| c.row.id == **id);
        let over: Vec<String> = memory.iter().filter(over).map(|(id, _)| id.clone()).collect();
        for id in over {
            if let Some(round) = memory.remove(&id) {
                self.leave(&round).await?;
            }
        }
        let (mut begin, mut nowhere) = (Vec::new(), false);
        let ones: HashSet<String> = cases.iter().filter(|c| makes(c)).map(|c| c.row.id.clone()).collect();
        for case in cases {
            let id = &case.row.id;
            if failed.get(id).is_some_and(|(_, until)| Instant::now() < *until) {
                continue;
            }
            let round = match memory.get(id) {
                // It runs, for this controller asked for it.
                Some(round) if round.now.is_some() => continue,
                Some(round)
                    if round.recipe == version
                        && reaches(&case, &round.worker)
                        && self.prover.exec.workers().contains(&round.worker) =>
                {
                    round.clone()
                }
                before => {
                    if let Some(old) = before.cloned() {
                        memory.remove(id);
                        self.leave(&old).await?;
                    }
                    let machine = makes(&case);
                    let going = memory.keys().filter(|id| ones.contains(*id) == machine).count();
                    let go = match machine {
                        true => going < AT_ONCE && due(&case, version, &main, landed.contains(id), since),
                        false => going < WAITED_FOR && waited_for(&case),
                    };
                    if !go {
                        continue;
                    }
                    let used = |w: &String| memory.values().any(|r| r.worker == *w);
                    let mut workers = idle_first(ctx, self.prover.exec.as_ref());
                    workers.retain(|w| reaches(&case, w));
                    workers.sort_by_key(used);
                    let Some(worker) = workers.into_iter().next() else {
                        nowhere = true;
                        continue;
                    };
                    let ulid = repo::new_ulid();
                    Round {
                        commit: main.clone(),
                        worker,
                        dir: repo::settle_dir(&ctx.settings.project, ctx.run_id, 0, &ulid),
                        ids: format!("prove.{}.{ulid}", ctx.run_id),
                        recipe: version,
                        since,
                        now: None,
                    }
                }
            };
            let round = Round { now: Some((id.clone(), now_ms())), ..round };
            memory.insert(id.clone(), round.clone());
            begin.push((case, round, recipe.clone()));
        }
        if !begin.is_empty() {
            self.keep(&memory).await?;
        } else if nowhere {
            return Err(GateError::NoWorker);
        }
        Ok(begin)
    }

    /// Tries `case` in a checkout of its own and stores what came of it.
    pub(super) async fn one(&self, case: &Case, round: &Round, recipe: &Recipe) -> Result<(), GateError> {
        let (ctx, exec) = (self.ctx(), self.prover.exec.as_ref());
        let _kept = exec.keep(&round.worker);
        let began = Instant::now();
        let site = Site { exec, cancel: &ctx.shutdown, worker: &round.worker, dir: &round.dir, ids: &round.ids };
        tracing::info!(outcome = %case.row.id, worker = %round.worker, "an outcome is tried on main beside the rounds");
        let seen = if look::bare(ctx).await {
            Seen::none(ProofResult::NotStarted, NOTHING_THERE.to_owned(), String::new())
        } else {
            site.checkout(&ctx.settings.project, &round.commit).await?;
            match site.build(recipe).await? {
                Some(unbuilt) => unbuilt,
                None => site.tried(recipe, round.recipe, case).await?,
            }
        };
        let (worker, seen) = match case.proof.makes_machines(&super::machines(ctx)) {
            true => (round.worker.clone(), seen),
            false => self.prover.believed_alone(case, round, recipe, seen).await?,
        };
        let ms = i64::try_from(began.elapsed().as_millis()).unwrap_or(i64::MAX);
        Ok(self.prover.found(case, &Round { worker, ..round.clone() }, ms, seen).await?)
    }

    /// Ends the try of `outcome`: its checkout goes, and one that could not be tried waits before the next.
    pub(super) async fn ended(
        &self,
        outcome: &str,
        done: Result<(), GateError>,
        failed: &mut Failed,
    ) -> Result<(), GateError> {
        if matches!(done, Err(GateError::Stopped)) {
            return Ok(()); // it goes on after the restart
        }
        let mut memory = self.memory.lock().await;
        if let Some(round) = memory.remove(outcome) {
            self.keep(&memory).await?;
            self.leave(&round).await?;
        }
        match done {
            Ok(()) => drop(failed.remove(outcome)),
            Err(error) => {
                let times = failed.get(outcome).map_or(0, |(times, _)| *times).saturating_add(1);
                failed.insert(outcome.to_owned(), (times, Instant::now() + PAUSE.saturating_mul(times.min(12))));
                tracing::warn!(%outcome, times, %error, "an outcome could not be tried on main beside the rounds");
            }
        }
        Ok(())
    }

    /// Nothing of `round` runs on, and its checkout goes.
    async fn leave(&self, round: &Round) -> Result<(), GateError> {
        let exec = self.prover.exec.as_ref();
        exec.abandon_prefix(&round.worker, &format!("{}.", round.ids), "the try of its outcome is over").await?;
        enqueue_dir_clean(self.ctx(), &round.worker, &round.dir).await
    }
}

#[cfg(test)]
#[path = "apart_tests.rs"]
pub(super) mod tests;
