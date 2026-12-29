//! The task that makes one plan of all documents, what follows once the plan is on main, and what the plan
//! asks the owner.

use super::paper::{self, PLAN};
use super::papers::found;
use super::state::{Asked, State, Wave};
use super::{GATHER_MS, TRIES, clusters, parts};
use crate::git::MAIN;
use crate::run::prove::look::{self, Say};
use crate::run::prove::round::Prover;
use crate::run::prove::write::{give_up, why};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{CardRow, CardState, Level, StoreError, TaskRow, TaskState};

impl Prover {
    /// Whether a question of the plan is not on the owner's desk any more though they did not answer.
    pub(super) async fn lost_card(&self, wave: &Wave) -> Result<bool, StoreError> {
        for asked in wave.asked.iter().filter(|a| a.answer.is_none()) {
            if !self.is_asked(asked).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the owner has the question before them, or answered it a moment ago.
    async fn is_asked(&self, asked: &Asked) -> Result<bool, StoreError> {
        let Some(id) = asked.card else { return Ok(false) };
        let here = |c: CardRow| c.run_id == self.ctx.run_id && matches!(c.state, CardState::Open | CardState::Answered);
        Ok(self.ctx.store.card(id).await?.is_some_and(here))
    }

    /// Has the plan made once the documents are there, and brought up to what was said since.
    pub(super) async fn see_to_plan(&self, wave: &mut Wave, tasks: &[TaskRow]) -> Result<(), StoreError> {
        if wave.lost || wave.by_hand && !wave.there {
            return Ok(());
        }
        if let Some(task) = wave.plan.task.as_deref().and_then(|id| tasks.iter().find(|t| t.id == id)) {
            match task.state {
                TaskState::Merged => return self.planned(wave).await,
                TaskState::Paused => {
                    let reason = why(task);
                    give_up(&self.ctx, task, &reason).await?;
                    wave.ended_without(&task.id, &reason);
                    // `tasks` has it as it was: the next look gives the plan to somebody else.
                    if wave.plan.tries < TRIES {
                        return Ok(());
                    }
                }
                TaskState::Replaced => {
                    if let Some(next) = task.data.replaced_by.first() {
                        wave.plan.task = Some(next.clone());
                        return Ok(());
                    }
                    wave.plan.why = format!("Its task was taken out: {}", why(task));
                    return self.no_plan(wave).await;
                }
                _ => return Ok(()),
            }
        }
        if wave.plan.tries >= TRIES {
            return self.no_plan(wave).await;
        }
        let waits = wave.count(&[State::Open, State::Written]);
        let nothing = wave.count(&[State::There]) == 0;
        if wave.there {
            // One more pass follows all late documents together.
            let late = waits == 0 && !wave.late.is_empty();
            if wave.due.is_empty() && wave.plan.what.is_empty() && !late {
                return Ok(());
            }
        } else if waits > 0 && (wave.worked < GATHER_MS || nothing) {
            return Ok(());
        } else if nothing {
            wave.plan.why = "there is no document it could be made of".into();
            return self.no_plan(wave).await;
        } else if wave.parts_under_way() > 0 {
            return Ok(());
        }
        wave.plan.what.append(&mut wave.due);
        let what = if wave.there { "the plan" } else { "the part of its area" };
        let late = wave.late.drain(..).map(|file| format!("`{file}` was finished after {what} was begun"));
        wave.plan.what.extend(late);
        let Some((_, cluster)) = clusters(&self.ctx) else { return Ok(()) };
        let mut files = vec![PLAN.to_owned(), format!("{}/**", parts::FOLDER)];
        let (title, asks) = if wave.there {
            files.extend(["docs/plan/**", "docs/research/**"].map(str::to_owned));
            ("Bring the plan up to what was said since", "The plan follows what changed since it was made.")
        } else if wave.parted {
            ("Make one map of all parts of the plan", "One map that everybody builds by.")
        } else {
            ("Make one plan of all documents", "One plan that everybody builds by.")
        };
        wave.plan.task = match found(None, PLAN, tasks) {
            Some(there) => Some(there.id.clone()),
            None => self.hand_out(title.into(), cluster, asks.into(), (files, "path")).await?,
        };
        Ok(())
    }

    /// The plan is on main.
    pub(super) async fn planned(&self, wave: &mut Wave) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let (first, mut job) = (!wave.there, std::mem::take(&mut wave.plan));
        let text = plan_on_main(ctx).await;
        if first && wave.by_hand {
            job.asks = paper::read_any_plan(&text).unwrap_or_default();
        }
        wave.there = true;
        // Before anybody writes a test: they all go by it.
        self.take_start(wave, &text).await?;
        for old in wave.asked.iter().filter(|a| a.answer.is_none() && !job.asks.contains(&a.ask)) {
            if let Some(card) = old.card {
                ctx.store.close_card(card, "the plan does not leave it open any more").await?;
                ctx.emit(RunEvent::Desk);
            }
        }
        wave.asked.retain(|a| a.answer.is_some() || job.asks.contains(&a.ask));
        for ask in job.asks {
            if !wave.asked.iter().any(|a| a.ask.asks == ask.asks) {
                wave.asked.push(Asked { ask, ..Asked::default() });
            }
        }
        // What it leaves open that somebody can find out is looked into, and it follows that later.
        let open = left_open(ctx, &text).await;
        let finds = clusters(ctx).map(|(finds, _)| finds).unwrap_or_default();
        let open = wave.take_open(open, &finds);
        let title = if first { "The plan is there" } else { "The plan follows what was said since" };
        let mut detail = match wave.count(&[State::There]) + wave.theirs_there {
            0 => format!("{PLAN}."),
            n => format!("{PLAN}, made of {n} documents."),
        };
        if open > 0 {
            detail += &format!(" Questions it leaves open that are looked into now: {open}.");
        }
        if !wave.missed.is_empty() {
            detail += &format!(" The one who checked it still misses:\n- {}", wave.missed.join("\n- "));
        }
        self.tell(Level::Note, "", title.into(), detail).await;
        Ok(())
    }

    /// Nobody could make the plan, or bring it up to date: it goes on without.
    async fn no_plan(&self, wave: &mut Wave) -> Result<(), StoreError> {
        let why = std::mem::take(&mut wave.plan).why;
        let title = if wave.there {
            "The plan could not be brought up to what was said since"
        } else {
            wave.lost = true;
            "There is no plan of the whole project: the building begins without"
        };
        self.tell(Level::Warn, "", title.into(), why).await;
        Ok(())
    }

    /// Puts before the owner what the plan leaves to them.
    pub(super) async fn ask(&self, wave: &mut Wave) -> Result<(), StoreError> {
        for asked in wave.asked.iter_mut().filter(|a| a.answer.is_none()) {
            if self.is_asked(asked).await? {
                continue;
            }
            let ask = &asked.ask;
            let options = ask.ways.iter().zip(["a", "b", "c"]).enumerate().map(|(n, (way, key))| {
                let say = Say::Plan { asks: ask.asks.clone(), option: n };
                look::option(key, &way.label, &way.means, n == 0, say)
            });
            let options: Vec<_> = options.collect();
            let default = ask.ways.first().map_or("", |w| w.label.as_str());
            let line = format!("The plan leaves it to you. Until you answer: {default}");
            asked.card = Some(look::card(&self.ctx, &ask.asks, &line, &options, ask.about.clone(), "").await?);
        }
        Ok(())
    }
}

/// The text of the plan as main has it. Empty when it cannot be read.
pub(super) async fn plan_on_main(ctx: &RunCtx) -> String {
    let (repos, project) = (&ctx.repos, &ctx.settings.project);
    let Ok(Some(main)) = repos.rev(project, MAIN).await else { return String::new() };
    repos.text(project, &main, PLAN, paper::READ_BYTES).await.ok().flatten().unwrap_or_default()
}

/// The questions that the plan on main, whose text is `plan`, and its parts leave open.
async fn left_open(ctx: &RunCtx, plan: &str) -> Vec<String> {
    let (repos, project) = (&ctx.repos, &ctx.settings.project);
    let mut open = paper::open_of_plan(plan);
    let Ok(Some(main)) = repos.rev(project, MAIN).await else { return open };
    let parts = repos.files(project, &main, parts::FOLDER, paper::READ_BYTES).await.unwrap_or_default();
    open.extend(parts.values().flat_map(|text| paper::open_of_plan(&String::from_utf8_lossy(text))));
    open
}
