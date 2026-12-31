//! Other workers help with a trial that would take too long.
//!
//! A batch waits some minutes for its trial and lands with what was tried by then. One after another the outcomes of a
//! project take eight minutes, or an hour. Seen live: in a day and a half 393 of 1,450 batches landed before all was
//! tried on them, and of 71 outcomes that main lost 53 had not been tried on the change that landed last.
//!
//! So other checkouts take from the end of the line, where those are that take longest. What works there was tried.
//! What does not is tried again in the trial's own checkout, and next: that one alone says what broke, for there main
//! is asked too. A place that does not get ready, or is lost, costs nothing but its help.

use super::Progress;
use super::book::{At, Beside, Book};
use super::room::{Room, Sort};
use super::runner::Runner;
use super::works::Kept;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, Helps};
use crate::run::prove::round::{Site, idle_first};
use crate::run::prove::{Recipe, took};
use crate::run::repo;
use andaime_store::ProofResult;
use futures::future::join_all;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

/// One more place is worth its checkout and its build for so much work.
const WORTH_MS: i64 = 4 * 60_000;
/// So many places at most, besides the trial's own.
const MOST: usize = 2;

/// How many more places are worth it for `kept`.
fn worth(kept: &[Kept]) -> usize {
    let ms: i64 = kept.iter().map(|k| k.last.run.ms.max(0)).sum();
    usize::try_from(ms / WORTH_MS).unwrap_or(0).min(MOST).min(kept.len().saturating_sub(1))
}

/// What waits for a try, by its number in the trial.
#[derive(Default)]
struct Waits {
    new: VecDeque<usize>,
    /// What did not work at another place.
    again: VecDeque<usize>,
    /// So many are tried at other places now.
    away: usize,
}

/// The line of what is tried on one batch. The trial's own checkout takes from its front.
pub(super) struct Line {
    waits: Mutex<Waits>,
    /// Another place is through with one.
    back: Notify,
}

impl Line {
    pub(super) fn new(of: usize) -> Self {
        let waits = Waits { new: (0..of).collect(), ..Waits::default() };
        Self { waits: Mutex::new(waits), back: Notify::new() }
    }

    fn waits(&self) -> MutexGuard<'_, Waits> {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next one for the trial's own checkout, and whether it failed at another place. Waits for what is still
    /// tried elsewhere. `None`: all of it was tried.
    pub(super) async fn next(&self) -> Option<(usize, bool)> {
        loop {
            {
                let mut waits = self.waits();
                let failed = waits.again.pop_front();
                if let Some(n) = failed.or_else(|| waits.new.pop_front()) {
                    return Some((n, failed.is_some()));
                }
                if waits.away == 0 {
                    return None;
                }
            }
            self.back.notified().await;
        }
    }

    /// The next one for another place.
    fn take(&self) -> Option<usize> {
        let mut waits = self.waits();
        let n = waits.new.pop_back()?;
        waits.away += 1;
        Some(n)
    }

    /// Another place is through with one, which goes where `to` puts it.
    fn done(&self, to: impl FnOnce(&mut Waits)) {
        let mut waits = self.waits();
        waits.away = waits.away.saturating_sub(1);
        to(&mut waits);
        drop(waits);
        self.back.notify_one();
    }
}

/// A place on another worker, with its seat there.
pub(super) struct Place {
    at: Beside,
    _room: Room,
}

/// What is tried at each place.
#[derive(Clone, Copy)]
pub(super) struct What<'a> {
    pub(super) recipe: &'a Recipe,
    pub(super) kept: &'a [Kept],
    pub(super) line: &'a Line,
}

impl Runner {
    /// Places beside `at` for `kept`, as many as are worth it and find room at once.
    pub(super) async fn beside(&self, at: &At, kept: &[Kept]) -> Result<Vec<Place>, GateError> {
        // Those from before a restart: what was tried there is not known.
        self.leave_beside(&at.beside).await?;
        let wanted = if self.progress.carried.load(Ordering::Relaxed) { 0 } else { worth(kept) };
        let can = |worker: &String| {
            let info = self.exec.worker_info(worker).unwrap_or_default();
            *worker != at.worker && !info.strained && !info.short_of_disk
        };
        let place = |worker: String| {
            let room = Room::on(self.ctx.run_id, &worker, Sort::Beside)?;
            let ids = format!("{}.by.{}", at.ids, repo::new_ulid());
            let dir = repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &repo::new_ulid());
            Some(Place { at: Beside { worker, dir, ids }, _room: room })
        };
        let free = if wanted == 0 { Vec::new() } else { idle_first(&self.ctx, self.exec.as_ref()) };
        let places: Vec<Place> = free.into_iter().filter(can).filter_map(place).take(wanted).collect();
        let beside: Vec<Beside> = places.iter().map(|place| place.at.clone()).collect();
        if beside != at.beside {
            Book::change(&self.ctx, |book| {
                if let Some(open) = book.open.get_mut(&self.batch) {
                    open.beside = beside;
                }
            })
            .await?;
        }
        Ok(places)
    }

    /// Nothing runs on at these places, and their checkouts go.
    pub(super) async fn leave_beside(&self, places: &[Beside]) -> Result<(), GateError> {
        for at in places {
            let prefix = format!("{}.", at.ids);
            self.exec.abandon_prefix(&at.worker, &prefix, "the trial of its batch is over").await?;
            enqueue_dir_clean(&self.ctx, &at.worker, &at.dir).await?;
        }
        Ok(())
    }

    /// Tries at `places` what nobody tried yet. It has no end of its own: the trial ends when its own checkout is through.
    pub(super) async fn elsewhere(&self, site: &Site<'_>, places: Vec<Place>, what: What<'_>) -> Infallible {
        join_all(places.iter().map(|place| self.there(site, &place.at, what))).await;
        std::future::pending().await
    }

    async fn there(&self, site: &Site<'_>, at: &Beside, what: What<'_>) {
        let (worker, line) = (at.worker.as_str(), what.line);
        let exec = &Helps(site.exec);
        let site = Site { exec, worker, dir: &at.dir, ids: &at.ids, ..*site };
        let ready = async {
            site.checkout(&self.ctx.settings.project, &self.commit).await?;
            site.build(what.recipe).await
        };
        if !matches!(ready.await, Ok(None)) {
            tracing::info!(batch = self.batch, %worker, "a place beside a trial did not get ready");
            return;
        }
        while let Some(n) = line.take() {
            let Some(k) = what.kept.get(n) else { return };
            let progress: &Progress = &self.progress;
            match self.works_there(&site, what.recipe, k).await {
                Ok(true) => {
                    progress.tried.fetch_add(1, Ordering::Relaxed);
                    line.done(|_| ());
                }
                Ok(false) => {
                    tracing::info!(batch = self.batch, %worker, outcome = %k.row.id, "an outcome fails beside a trial");
                    progress.matters.store(true, Ordering::Relaxed);
                    line.done(|waits| waits.again.push_back(n));
                }
                Err(error) => {
                    tracing::info!(batch = self.batch, %worker, outcome = %k.row.id, %error, "a place beside a trial is lost");
                    line.done(|waits| waits.new.push_front(n));
                    return;
                }
            }
        }
    }

    /// Whether `k` works at another place, or its test fails by itself, which blames nobody.
    async fn works_there(&self, site: &Site<'_>, recipe: &Recipe, k: &Kept) -> Result<bool, GateError> {
        let seen = site.prove(recipe, (k.row.id.as_str(), &k.proof, k.row.steps()), 1).await?;
        let seen = took::judged(&self.ctx, &k.row, k.version, seen).await?;
        Ok(matches!(seen.result, ProofResult::Green | ProofResult::Broken | ProofResult::TimedOut))
    }
}
