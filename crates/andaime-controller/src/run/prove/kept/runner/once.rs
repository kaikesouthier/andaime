//! One go at what works on main, in the place that was found for it.

use super::{Found, LATELY_MS, Runner};
use crate::run::gate::GateError;
use crate::run::prove::Recipe;
use crate::run::prove::kept::base::Main;
use crate::run::prove::kept::book::{At, Book};
use crate::run::prove::kept::works::Kept;
use crate::run::prove::kept::{MORE, TOTAL};
use crate::run::prove::round::Site;
use crate::run::prove::script::Seen;
use crate::run::run_paused;
use andaime_store::now_ms;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use tokio::time::Instant;

/// One go at all that is tried on a batch.
pub(super) struct Once<'a> {
    pub(super) runner: &'a Runner,
    pub(super) at: &'a At,
    /// The checkout of the batch there.
    pub(super) site: Site<'a>,
    /// The recipe's version.
    pub(super) version: u32,
    pub(super) recipe: &'a Recipe,
    /// The outcomes that do not hold this batch.
    pub(super) free: &'a BTreeSet<String>,
    /// What is tried, in this order.
    pub(super) kept: &'a [Kept],
    /// So many of the first broke lately.
    pub(super) first: usize,
    pub(super) began: Instant,
}

/// What stopped on the batch.
struct Stopped<'a> {
    /// The first: it fails there each time, and works on main.
    broke: Option<(&'a Kept, Seen)>,
    /// What stopped after that, tried once each, and since when it is looked for.
    also: Vec<(&'a Kept, Seen)>,
    since: Instant,
}

impl<'a> Once<'a> {
    /// Builds the batch and tries all of it. `before` gets what broke, if that is no answer any more.
    pub(super) async fn go(
        &self,
        main: &mut Main<'_>,
        before: &mut Option<BTreeSet<String>>,
    ) -> Result<Found, GateError> {
        let runner = self.runner;
        tracing::info!(batch = runner.batch, worker = %self.at.worker, outcomes = self.kept.len(), "what works on main is tried on a batch");
        self.site.checkout(&runner.ctx.settings.project, &runner.commit).await?;
        if let Some(seen) = self.site.build(self.recipe).await? {
            return self.unbuilt(&seen, main, before).await;
        }
        let stopped = self.each(main).await?;
        let ms = self.began.elapsed().as_millis();
        tracing::info!(
            batch = runner.batch,
            tried = runner.progress.tried.load(Ordering::Relaxed),
            broke = usize::from(stopped.broke.is_some()) + stopped.also.len(),
            ms,
            "what works on main was tried on a batch"
        );
        self.settle(stopped, before).await
    }

    /// What it means that the batch could not be built, as `seen` says.
    async fn unbuilt(
        &self,
        seen: &Seen,
        main: &mut Main<'_>,
        before: &mut Option<BTreeSet<String>>,
    ) -> Result<Found, GateError> {
        self.runner.matters(true);
        if !main.builds().await? {
            return Ok(Found::Nothing);
        }
        if self.runner.holds(self.version, self.free, None).await? {
            return Ok(Found::Broke(self.runner.unbuilt(self.recipe, seen)));
        }
        *before = Some(BTreeSet::new());
        Ok(Found::Outdated)
    }

    /// Tries one after another, until the time is over or enough is known.
    async fn each(&self, main: &mut Main<'_>) -> Result<Stopped<'a>, GateError> {
        let (runner, progress) = (self.runner, &self.runner.progress);
        let mut all = Stopped { broke: None, also: Vec::new(), since: Instant::now() };
        // One that cannot be tried does not keep the others from it; two in a row are the worker's fault.
        let mut in_a_row = false;
        for (n, k) in self.kept.iter().enumerate() {
            runner.matters(n < self.first || all.broke.is_some());
            if main.stops && k.last.run.recipe != self.version {
                continue; // the next round tells what the new recipe still lacks
            }
            let enough = all.broke.is_some() && all.since.elapsed() > MORE;
            if enough || self.began.elapsed() > TOTAL || run_paused(&runner.ctx).await {
                break;
            }
            if all.broke.is_some() {
                match runner.once_more(&self.site, self.recipe, k).await {
                    Ok(None) => {}
                    Ok(Some(seen)) => all.also.push((k, seen)),
                    Err(GateError::Stopped) => return Err(GateError::Stopped),
                    Err(_) => break, // what is known is enough
                }
                progress.tried.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            match self.fails(main, k, n > 0).await {
                Ok(None) => {}
                Ok(Some(seen)) => {
                    progress.broke.store(true, Ordering::Relaxed);
                    (all.broke, all.since) = (Some((k, seen)), Instant::now());
                }
                Err(GateError::Worker(why)) if !in_a_row => {
                    tracing::warn!(batch = runner.batch, outcome = %k.row.id, %why, "an outcome could not be tried on a batch");
                    in_a_row = true;
                    continue;
                }
                Err(error) => return Err(error),
            }
            in_a_row = false;
            progress.tried.fetch_add(1, Ordering::Relaxed);
            // Who is at fault is asked of smaller batches. The one at fault hears of all it stops.
            if all.broke.is_some() && runner.tasks.len() > 1 {
                break;
            }
        }
        Ok(all)
    }

    /// What the test of `k` sees if the batch breaks it. `after`: others were tried in the checkout before, so what
    /// fails there is tried in one of its own too.
    async fn fails(&self, main: &mut Main<'_>, k: &Kept, after: bool) -> Result<Option<Seen>, GateError> {
        match self.runner.breaks(&self.site, main, k).await? {
            Some(seen) if after && !self.at.alone_dir.is_empty() => {
                self.runner.alone(&self.site, self.at, self.recipe, k, seen).await
            }
            seen => Ok(seen),
        }
    }

    /// What the batch hears of what stopped, if that still counts. Else `before` gets it, for the next go.
    async fn settle(&self, stopped: Stopped<'_>, before: &mut Option<BTreeSet<String>>) -> Result<Found, GateError> {
        let (runner, also) = (self.runner, stopped.also);
        let Some(broke) = stopped.broke else { return Ok(Found::Nothing) };
        let ids: BTreeSet<String> = also.iter().chain([&broke]).map(|(k, _)| k.row.id.clone()).collect();
        if !runner.holds(self.version, self.free, Some(broke.0)).await? {
            runner.progress.broke.store(false, Ordering::Relaxed);
            *before = Some(ids);
            return Ok(Found::Outdated);
        }
        Book::change(&runner.ctx, |book| {
            book.broke.retain(|_, at| now_ms().saturating_sub(*at) < LATELY_MS);
            book.broke.extend(ids.into_iter().map(|id| (id, now_ms())));
        })
        .await?;
        Ok(Found::Broke(runner.told((broke.0, &broke.1), &also, self.at, self.recipe)))
    }
}
