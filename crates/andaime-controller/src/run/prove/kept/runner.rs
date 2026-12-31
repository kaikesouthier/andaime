//! The trial itself: what works on main is tried on the batch, one after another, and what fails is tried
//! again before it is believed.

mod once;

use self::once::Once;
use super::Progress;
use super::base::Main;
use super::book::{At, Book};
use super::claims::claims;
use super::works::{Kept, on_main};
use crate::run::gate::{GateError, GateExec, checked_before};
use crate::run::prove::round::Site;
use crate::run::prove::script::Seen;
use crate::run::prove::{Recipe, left, shaky, stop, took};
use crate::run::{RunCtx, repo};
use andaime_store::{ProofResult, StoreError, now_ms};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// What is carried is tried with the outcomes that take so long together, the quickest first, and one at least.
const QUICK_MS: i64 = 60_000;

/// An outcome that takes longer is tried after those that do not: the time for one of them is enough for ten others.
const LONG_MS: i64 = 60_000;

/// An outcome that a batch broke is tried first for so long: the change that did it is still on its way.
const LATELY_MS: i64 = 2 * 3_600_000;
/// An outcome that stopped at the same place on main within this, and worked again since, is tried so often on
/// a batch before the batch is at fault.
const STUMBLED_MS: i64 = 24 * 3_600_000;
const TRIES: u32 = 4;
/// A trial begins so often at most, when the recipe or a test changes in the middle of it.
const TRIALS: usize = 3;

/// What a trial came to.
enum Found {
    /// What was tried works.
    Nothing,
    /// Something broke, in words for the members.
    Broke(String),
    /// Something broke, but the recipe or its test is another one by now.
    Outdated,
}

/// What a trial needs to know of its batch.
pub(super) struct Runner {
    pub(super) ctx: RunCtx,
    pub(super) exec: Arc<dyn GateExec>,
    pub(super) batch: i64,
    /// The main it is built on.
    pub(super) base: String,
    /// Main with all its members.
    pub(super) commit: String,
    pub(super) tasks: Vec<String>,
    pub(super) progress: Arc<Progress>,
}

impl Runner {
    pub(super) async fn run(self, carried: bool, stop: CancellationToken) -> Option<String> {
        let found = tokio::select! {
            biased;
            () = stop.cancelled() => Ok(None),
            found = Box::pin(self.go(carried)) => found,
        };
        if self.ctx.shutdown.is_cancelled() {
            return None; // it goes on after the restart
        }
        let over = matches!(found, Ok(None)) && !stop.is_cancelled();
        if let Err(error) = self.end(over).await {
            tracing::warn!(batch = self.batch, %error, "could not clear up after the trial of a batch");
        }
        found.unwrap_or_else(|error| {
            tracing::warn!(batch = self.batch, %error, "what works on main could not be tried on a batch: it lands on its checks");
            None
        })
    }

    fn matters(&self, does: bool) {
        self.progress.matters.store(does, Ordering::Relaxed);
    }

    /// The outcomes that do not hold this batch: those its members are for, and those whose test has to change
    /// for one of them.
    async fn free(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut free = BTreeSet::new();
        for id in &self.tasks {
            let Some(task) = self.ctx.store.task(id).await? else { continue };
            free.extend(claims(&task).into_iter().map(|(outcome, _)| outcome));
            free.extend(task.data.outcome);
        }
        Ok(free)
    }

    async fn go(&self, carried: bool) -> Result<Option<String>, GateError> {
        self.tidy().await?;
        if Book::of(&self.ctx).await?.over.get(&self.batch) == Some(&self.commit) {
            return Ok(None);
        }
        let carried = carried && !checked_before(&self.ctx, self.batch).await?;
        self.progress.carried.store(carried, Ordering::Relaxed);
        let mut before = None;
        for _ in 0..TRIALS {
            match Box::pin(self.once(&mut before)).await? {
                Found::Nothing => return Ok(None),
                Found::Broke(told) => return Ok(Some(told)),
                Found::Outdated => {
                    tracing::info!(
                        batch = self.batch,
                        "the recipe or a test changed, so the trial of a batch begins again"
                    );
                }
            }
        }
        tracing::warn!(
            batch = self.batch,
            "a batch lands on its checks: what works on main is tried in another way each time"
        );
        Ok(None)
    }

    /// Tries what works on main now. `before`: what broke in the trial that this one takes the place of.
    async fn once(&self, before: &mut Option<BTreeSet<String>>) -> Result<Found, GateError> {
        let free = self.free().await?;
        let Some((version, recipe, mut kept)) = on_main(&self.ctx, &free).await? else { return Ok(Found::Nothing) };
        let (book, now) = (Book::of(&self.ctx).await?, now_ms());
        let again = before.take();
        kept.retain(|k| book.said(&self.base, version, (&k.row.id, k.version)) != Some(false));
        let first = self.sort(&mut kept, |k| {
            again.as_ref().is_some_and(|broke| broke.contains(&k.row.id))
                || book.broke.get(&k.row.id).is_some_and(|at| now.saturating_sub(*at) < LATELY_MS)
        });
        self.progress.of.store(kept.len(), Ordering::Relaxed);
        self.progress.tried.store(0, Ordering::Relaxed);
        self.matters(first > 0 || again.is_some());
        if kept.is_empty() {
            return Ok(Found::Nothing);
        }

        let (at, _room) = self.place(version, &kept).await?;
        self.progress.no_room.store(false, Ordering::Relaxed);
        let _ = self.progress.room.set(Instant::now());
        let _here = self.exec.keep(&at.worker);
        let (exec, cancel, main_ids) = (self.exec.as_ref(), &self.ctx.shutdown, format!("{}.main", at.ids));
        let site = Site { exec, cancel, worker: &at.worker, dir: &at.dir, ids: &at.ids };
        let main = Site { exec, cancel, worker: &at.worker, dir: &at.main_dir, ids: &main_ids };
        let tried = kept.iter().any(|k| k.last.run.commit == self.base && k.last.run.recipe == version);
        let mut main = Main { runner: self, site: main, recipe: &recipe, version, tried, builds: None, stops: false };
        let began = Instant::now();
        let once =
            Once { runner: self, at: &at, site, version, recipe: &recipe, free: &free, kept: &kept, first, began };
        once.go(&mut main, before).await
    }

    /// Puts what is tried in the order it is tried in, and says how many of the first are what `lately` broke. Of
    /// what is carried only the quickest stay.
    fn sort(&self, kept: &mut Vec<Kept>, lately: impl Fn(&Kept) -> bool) -> usize {
        let turn = |k: &Kept| repo::fingerprint(&format!("{} {}", self.batch, k.row.id));
        kept.sort_by_cached_key(|k| (!lately(k), k.last.run.ms > LONG_MS, turn(k)));
        if !self.progress.carried.load(Ordering::Relaxed) {
            return kept.iter().filter(|k| lately(k)).count();
        }
        kept.sort_by_key(|k| k.last.run.ms);
        let mut left = QUICK_MS;
        kept.retain(|k| {
            let fits = left > 0;
            left = left.saturating_sub(k.last.run.ms.max(1));
            fits
        });
        0
    }

    /// Whether main stopped lately where `k` stopped on the batch now, and worked again after that.
    async fn stumbles(&self, k: &Kept, seen: &Seen) -> Result<bool, StoreError> {
        let since = now_ms().saturating_sub(STUMBLED_MS);
        let runs = self.ctx.store.proof_runs_on_main(&k.row.project, &k.row.id, since).await?;
        Ok(stop::known(&runs, seen.green, &seen.detail))
    }

    /// What the test of `k` sees on the batch, if it fails there each time and works on `main`.
    async fn breaks(&self, site: &Site<'_>, main: &mut Main<'_>, k: &Kept) -> Result<Option<Seen>, GateError> {
        let what = (k.row.id.as_str(), &k.proof, k.row.steps());
        let mut tries = 2;
        let mut failed: Option<Seen> = None;
        for turn in 1..=TRIES {
            let seen = site.prove(main.recipe, what, turn).await?;
            let seen = took::judged(&self.ctx, &k.row, k.version, seen).await?;
            if matches!(seen.result, ProofResult::Green | ProofResult::Broken | ProofResult::TimedOut) {
                if turn > 1 || seen.result == ProofResult::Broken {
                    tracing::info!(batch = self.batch, outcome = %k.row.id, result = %seen.result, turn,
                        "an outcome failed on a batch by chance, or its test did by itself");
                }
                if let Some(chance) = failed.filter(|_| seen.result == ProofResult::Green) {
                    shaky::note(&self.ctx, &k.row.id, &chance).await?;
                }
                return Ok(None);
            }
            if turn == 1 {
                self.matters(true);
            }
            if turn == 2 && self.stumbles(k, &seen).await? {
                tries = TRIES;
            }
            if turn == tries {
                if main.passes(k).await? {
                    return Ok(Some(seen));
                }
                break;
            }
            failed = Some(seen);
        }
        tracing::info!(batch = self.batch, outcome = %k.row.id, "an outcome fails on a batch, and on main as well");
        Ok(None)
    }

    /// What the test of `k` sees on a batch that surely broke another outcome, if it stops there too. One try is
    /// enough: the batch goes back either way, and this only spares it to come back for one after another.
    ///
    /// Seen live: of 231 changes sent back for an outcome 6 heard of more than one. One was sent back eight times
    /// for seven outcomes that all began with the form it had changed, and each time cost it about an hour.
    async fn once_more(&self, site: &Site<'_>, recipe: &Recipe, k: &Kept) -> Result<Option<Seen>, GateError> {
        let seen = site.prove(recipe, (k.row.id.as_str(), &k.proof, k.row.steps()), 1).await?;
        let seen = took::judged(&self.ctx, &k.row, k.version, seen).await?;
        Ok((!matches!(seen.result, ProofResult::Green | ProofResult::Broken | ProofResult::TimedOut)).then_some(seen))
    }

    /// What the test of `k` sees in a checkout of its own, if it fails there too. It failed as `seen` says where
    /// others had been tried before, and works on main, where none had: what those left there is not the batch's.
    async fn alone(
        &self,
        site: &Site<'_>,
        at: &At,
        recipe: &Recipe,
        k: &Kept,
        seen: Seen,
    ) -> Result<Option<Seen>, GateError> {
        let id = k.row.id.as_str();
        let ids = format!("{}.{id}.alone", at.ids);
        let own = Site { dir: &at.alone_dir, ids: &ids, ..*site };
        own.checkout(&self.ctx.settings.project, &self.commit).await?;
        match own.build(recipe).await? {
            Some(seen) if seen.result == ProofResult::TimedOut => return Ok(None),
            Some(_) => return Ok(Some(seen)),
            None => {}
        }
        let again = own.prove(recipe, (id, &k.proof, k.row.steps()), 1).await?;
        let again = took::judged(&self.ctx, &k.row, k.version, again).await?;
        match again.result {
            ProofResult::Green => {
                let left = left::behind(site, &format!("{id}.left")).await;
                tracing::info!(batch = self.batch, outcome = %id, %left, "an outcome fails on a batch only after others");
                shaky::note(&self.ctx, id, &Seen { left, ..seen }).await?;
                Ok(None)
            }
            ProofResult::Broken | ProofResult::TimedOut => Ok(None),
            _ => Ok(Some(again)),
        }
    }

    /// Whether what `broke`, or a build that failed, still counts: its test or the recipe may have changed meanwhile.
    pub(super) async fn holds(
        &self,
        version: u32,
        free: &BTreeSet<String>,
        broke: Option<&Kept>,
    ) -> Result<bool, StoreError> {
        let Some((now, _, kept)) = on_main(&self.ctx, free).await? else { return Ok(false) };
        let same = |k: &Kept| kept.iter().any(|now| now.row.id == k.row.id && now.version == k.version);
        Ok(now == version && broke.is_none_or(same))
    }
}
