//! Where a trial runs, and what is cleared away after it.

use super::LOOK;
use super::book::{At, Book};
use super::room::{InLine, Room, Sort};
use super::runner::Runner;
use super::works::Kept;
use crate::run::gate::GateError;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::prove::round::{self, idle_first};
use crate::run::repo;
use andaime_store::BatchState;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;

/// So long a trial waits for a worker that has not too much to do.
pub(super) const PICKY: Duration = Duration::from_secs(60);

impl Runner {
    /// Where the trial runs: where it did before a restart, or else on the least busy worker once there is
    /// room, and rather not where a round runs. Seen live: all workers were overloaded or about to be updated for
    /// a minute, eleven batches landed untried, and one of them broke three outcomes.
    pub(super) async fn place(&self, version: u32, kept: &[Kept]) -> Result<(At, Room), GateError> {
        let tests: BTreeMap<String, u32> = kept.iter().map(|k| (k.row.id.clone(), k.version)).collect();
        let before = Book::of(&self.ctx).await?.open.remove(&self.batch);
        let carried = self.progress.carried.load(Ordering::Relaxed);
        let (run, sort) = (self.ctx.run_id, if carried { Sort::Carried } else { Sort::Batch });
        let same = |at: &At| {
            (at.recipe, at.commit.as_str()) == (version, self.commit.as_str())
                && tests.iter().all(|(id, proof)| at.tests.get(id).is_none_or(|before| before == proof))
                && self.exec.workers().contains(&at.worker)
        };
        if let Some(at) = before {
            if same(&at) {
                loop {
                    if let Some(room) = Room::on(run, &at.worker, sort) {
                        return Ok((at, room));
                    }
                    self.progress.no_room.store(true, Ordering::Relaxed);
                    tokio::time::sleep(LOOK).await;
                }
            }
            self.end(false).await?;
        }
        let (line, since) = (InLine::new(run, sort, &self.progress), Instant::now());
        loop {
            let round = round::memory(&self.ctx.store, self.ctx.run_id).await?.round.map(|r| r.worker);
            if self.exec.workers().is_empty() {
                return Err(GateError::NoWorker);
            }
            let picky = since.elapsed() < PICKY;
            let fits = |worker: String| {
                let info = self.exec.worker_info(&worker).unwrap_or_default();
                let last = info.strained || round.as_ref() == Some(&worker);
                (!info.short_of_disk && !(picky && info.strained)).then_some((last, worker))
            };
            let workers = idle_first(&self.ctx, self.exec.as_ref()).into_iter().filter_map(fits).collect();
            if let Some((worker, room)) = line.take(workers) {
                let dir = || repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &repo::new_ulid());
                let ids = repo::batch_exec_id(self.batch, &format!("kept.{}", repo::new_ulid()));
                let commit = self.commit.clone();
                let (own, main_dir, alone_dir) = (dir(), dir(), dir());
                let beside = Vec::new();
                let at = At { worker, dir: own, main_dir, alone_dir, ids, commit, recipe: version, tests, beside };
                Book::change(&self.ctx, |book| book.open.insert(self.batch, at.clone())).await?;
                return Ok((at, room));
            }
            self.progress.no_room.store(true, Ordering::Relaxed);
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Ends the trial: nothing of it runs on, and its checkouts go. `over`: it came to its end, and broke nothing.
    pub(super) async fn end(&self, over: bool) -> Result<(), GateError> {
        let ended = |book: &mut Book| {
            if over {
                book.over.insert(self.batch, self.commit.clone());
            }
            book.open.remove(&self.batch)
        };
        match Book::change(&self.ctx, ended).await? {
            Some(at) => self.leave(&at).await,
            None => Ok(()),
        }
    }

    async fn leave(&self, at: &At) -> Result<(), GateError> {
        self.leave_beside(&at.beside).await?;
        self.exec.abandon_prefix(&at.worker, &format!("{}.", at.ids), "the trial of its batch is over").await?;
        enqueue_dir_clean(&self.ctx, &at.worker, &at.dir).await?;
        enqueue_dir_clean(&self.ctx, &at.worker, &at.main_dir).await?;
        if at.alone_dir.is_empty() {
            return Ok(());
        }
        enqueue_dir_clean(&self.ctx, &at.worker, &at.alone_dir).await
    }

    /// Ends the trials of batches that are over: the controller stopped in the middle of them.
    pub(super) async fn tidy(&self) -> Result<(), GateError> {
        let book = Book::of(&self.ctx).await?;
        let known: BTreeSet<i64> = book.open.into_keys().chain(book.over.into_keys()).collect();
        for batch in known.into_iter().filter(|batch| *batch != self.batch) {
            let row = self.ctx.store.gate_batch(batch).await?;
            if row.is_some_and(|b| matches!(b.state, BatchState::Constructing | BatchState::Checking)) {
                continue;
            }
            let gone = |book: &mut Book| {
                book.over.remove(&batch);
                book.open.remove(&batch)
            };
            if let Some(at) = Book::change(&self.ctx, gone).await? {
                self.leave(&at).await?;
            }
        }
        Ok(())
    }
}
