//! One turn of the critic: it takes the verdicts that came, and has more judged while there is room.

use super::look::Look;
use super::memory::Memory;
use super::of::Of;
use super::places::Place;
use super::{AGAIN, Critic, FOR_LOOKS, PAGES_AT_ONCE, Said, TRIALS_AT_ONCE, lost, nobody};
use crate::git::MAIN;
use crate::run::gate::GateError;
use crate::run::prove::round::least_busy;
use crate::run::prove::trial;
use crate::run::prove::walk::who_shows;
use crate::run::prove::write::{give_up, why};
use crate::run::repo;
use andaime_store::{TaskRow, now_ms};
use std::sync::Arc;
use tokio::time::Instant;

/// Whether it looks at a page.
fn shows(look: &Look) -> bool {
    matches!(look.of, Of::Page(_))
}

/// Whether somebody uses the product for it.
fn uses(look: &Look) -> bool {
    look.of.hands().is_some()
}

impl Critic {
    /// Takes the verdicts that came, and has more judged if there is room.
    pub(super) async fn go(&mut self) -> Result<(), GateError> {
        self.clean_up().await?;
        self.take_all().await?;
        if nobody(&self.ctx) {
            return Ok(());
        }
        let mut open = self.ctx.store.open_tasks(self.ctx.run_id).await?;
        for task in open.extract_if(.., |t| lost(t, now_ms())) {
            give_up(&self.ctx, &task, &why(&task)).await?;
        }
        let room = self.room(&open).await;
        let Some(main) = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await? else { return Ok(()) };
        self.leave(room.is_some_and(|room| room > 0).then_some(&main)).await?;
        let Some(room) = room else { return Ok(()) };
        // With no builder free only one of the types may begin, and what they would do is looked up less often.
        let types_only = room == 0;
        if types_only && (!self.has_place() || self.again.is_some_and(|at| at.elapsed() < AGAIN)) {
            return Ok(());
        }
        self.judge_more(room, main, &open).await
    }

    /// Takes the verdicts of all looks that ended.
    async fn take_all(&mut self) -> Result<(), GateError> {
        while let Some(ended) = self.going.try_join_next_with_id() {
            let (id, said) = ended.unwrap_or_else(|error| {
                tracing::warn!(%error, "a part was not judged to the end");
                (error.id(), Said::Nothing)
            });
            if let Some(look) = self.looks.remove(&id) {
                self.take(&look, said).await?;
            }
        }
        Ok(())
    }

    /// Has judged on `main` what is due, as far as there is `room`: without any, only what the types of agents do.
    async fn judge_more(&mut self, room: usize, main: String, open: &[TaskRow]) -> Result<(), GateError> {
        let types_only = room == 0;
        let works = self.works().await?;
        let state = (main, works.len());
        if self.going.is_empty() && self.all_judged.as_ref() == Some(&state) {
            return Ok(());
        }
        let mut memory = self.memory().await?;
        let held = self.waits_to_start(&mut memory, open).await?;
        let mut due = self.due(&memory, open, &works, &state.0).await;
        due.retain(|look| !types_only || look.of.is_type());
        let again = due.len() < room.max(1) && self.again.is_none_or(|at| at.elapsed() >= AGAIN);
        if again {
            self.again = Some(Instant::now());
            let mut all = self.all(&memory, &works).await.concat();
            all.retain(|of| !types_only || of.is_type());
            due.extend(self.outdated(all, &memory, open, &state.0).await);
        }
        due.retain(|look| !held || look.of.hands().is_none());
        if types_only && due.is_empty() {
            return Ok(());
        }
        // Main moves a moment before the task that moved it ends: with one open, it is asked again.
        if again && due.is_empty() && self.going.is_empty() && open.iter().all(|t| t.data.created_by != FOR_LOOKS) {
            self.all_judged = Some(state);
            return self.leave(None).await;
        }
        // Who waits for a turn can be paused already.
        for (key, _) in due.iter().filter_map(|look| look.of.hands()) {
            trial::known(&self.ctx, &self.ctx.names.of(key)).await?;
        }
        for look in due {
            if self.has_turn(&look, room)
                && let Some(worker) = self.worker_for(&look)
            {
                self.begin(look, worker, &mut memory).await?;
            }
        }
        Ok(())
    }

    /// Whether `look` may begin now, beside those that go on.
    fn has_turn(&self, look: &Look, room: usize) -> bool {
        if self.going.len() >= room && !(look.of.is_type() && self.has_place()) {
            return false;
        }
        let full = |kind: fn(&Look) -> bool, most: usize| {
            kind(look) && self.looks.values().filter(|l| kind(l)).count() >= most
        };
        !full(shows, PAGES_AT_ONCE) && !full(uses, TRIALS_AT_ONCE)
    }

    /// The worker where `look` is done, if one can do it now.
    fn worker_for(&self, look: &Look) -> Option<String> {
        if shows(look) {
            // They are spread over the workers, for each page builds the product.
            let mine = |w: &String| self.looks.values().filter(|l| l.worker == *w).count();
            who_shows(&self.ctx, self.exec.as_ref()).into_iter().min_by_key(mine)
        } else if uses(look) {
            self.who_seals().into_iter().find(|w| !self.exec.worker_info(w).unwrap_or_default().strained)
        } else {
            least_busy(&self.ctx, self.exec.as_ref()).ok()
        }
    }

    /// Begins `look` on `worker`. What it needs there is in the `memory` before it is made.
    async fn begin(&mut self, mut look: Look, worker: String, memory: &mut Memory) -> Result<(), GateError> {
        look.ids = format!("critic.{}.{}", self.ctx.run_id, repo::new_ulid());
        self.settle(&mut look, &worker, memory);
        look.worker = worker;
        memory.going = self.looks.len() + 1;
        self.keep(memory).await?;
        let (look, ctx, exec) = (Arc::new(look), self.ctx.clone(), Arc::clone(&self.exec));
        let of = Arc::clone(&look);
        let going = self.going.spawn(async move {
            match look.go(&ctx, &exec).await {
                Ok(said) => said,
                Err(GateError::Stopped | GateError::NoWorker) => Said::Later,
                Err(error) => {
                    tracing::warn!(part = %look.of.name(), %error, "a part could not be judged");
                    Said::Nothing
                }
            }
        });
        self.looks.insert(going.id(), of);
        Ok(())
    }

    /// Gives `look` its checkouts on `worker`: two of its own if somebody uses the product, one of its own for a
    /// page, else the one that all share who only read.
    fn settle(&mut self, look: &mut Look, worker: &str, memory: &mut Memory) {
        let place = |look: &Look, dir: &str, shared: bool, made| Place {
            worker: worker.to_owned(),
            dir: dir.to_owned(),
            main: look.main.clone(),
            shared,
            made,
        };
        if uses(look) {
            (look.dir, look.court) = (self.try_dir(look), self.try_dir(look));
            for dir in [&look.dir, &look.court] {
                memory.places.push((worker.to_owned(), dir.clone()));
                self.places.push(place(look, dir, false, Arc::default()));
            }
            return;
        }
        let shared = !shows(look);
        let there = |p: &&Place| p.shared && shared && p.worker == worker && p.main == look.main;
        if let Some(place) = self.places.iter().find(there) {
            (look.dir, look.made) = (place.dir.clone(), Arc::clone(&place.made));
            return;
        }
        look.dir = repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &repo::new_ulid());
        memory.places.push((worker.to_owned(), look.dir.clone()));
        self.places.push(place(look, &look.dir, shared, Arc::clone(&look.made)));
    }
}
