//! The first wave: many agents find things out and plan at once before the project is built.
//!
//! As soon as a project with a brief starts, twenty tasks begin beside the one that lists its goals:
//! ten that find something out and ten that plan ([`lenses`]), the same subjects for every kind of
//! project, each fitted to it by the agent that gets it. Each writes one document. The open questions
//! at the end of a document become further tasks, without doubles and up to
//! [`FlowSettings::wave_tasks`](crate::run::FlowSettings) documents. Then one agent makes one plan of
//! all of it, `docs/PLAN.md`; code checks its form, the auditor compares it with the brief and the
//! documents, and what only the owner can decide goes to their desk. Where the documents are too many
//! for one agent, several join them first, each one area, and the plan is a map of these parts
//! ([`parts`]). Nothing of all that is refused for being long.
//!
//! Until the plan is on main no test is written and nothing is built, but at most for [`HOLD_MS`]: then
//! the building begins beside it. Every later task is told where the plan is ([`pointer`]). The questions
//! the plan leaves open become documents too, and it is brought up to them by one more task, as it is to
//! what the owner says later, in the brief or on a card. With the plan there all begin at once ([`slice`]):
//! it says how the product starts, and what each part gives the first slice.
//!
//! All of it is kept with the project ([`Wave`]), so a restart in the middle goes on where it was. A
//! project that was begun without a wave can have one as long as it is not being built ([`start`]). One
//! whose documents and plan are written by tasks somebody made by hand gets none; what follows a plan
//! holds for it too ([`by_hand`]).

mod by_hand;
mod check;
mod lenses;
mod packet;
mod paper;
mod papers;
mod parts;
mod plan;
mod shown;
mod slice;
mod state;
mod told;

use super::look;
use super::round::Prover;
use super::write::{HandIn, end_without, give_up, staffed};
use super::{Standing, standing};
use crate::brief::{self, Brief};
use crate::config::{PLANNING, WAVE_TASKS};
use crate::git::MAIN;
use crate::run::{Caller, ModelRole, RunCtx, RunEvent};
use andaime_store::{Level, NewEvent, StoreError, TaskRow, TaskState, now_ms};
pub(crate) use check::check;
pub(crate) use packet::{lay, pointer, tell};
use paper::PLAN;
use plan::plan_on_main;
pub use shown::{Shown, Whole, shown, whole};
use slice::Piece;
pub(in crate::run::prove) use slice::says_start;
pub(in crate::run) use slice::{Ground, Slices, ground};
use state::{Doc, State, Wave, brief_key, load, save};

/// The plan, for the texts of others.
pub(in crate::run::prove) const PLAN_FILE: &str = PLAN;
/// The building waits for the plan at most so long. Only time in which the wave could go on counts:
/// not a pause, not a stopped controller, not a day on which no model can be used.
const HOLD_MS: i64 = 60 * 60_000;
/// After so long the plan is made of the documents that are there.
const GATHER_MS: i64 = 40 * 60_000;
/// So many tasks for one document, or for the plan, may end without it.
const TRIES: u32 = 3;
/// A question that comes from an answer to a question, and so on: so deep. And so many times the
/// questions of a plan are looked into.
const DEEP: u32 = 3;
/// The most of one line of the brief, or of one reason, that is told on.
const LINE_CHARS: usize = 400;
/// The most characters of a question that are the title of its task.
const TITLE_CHARS: usize = 100;
/// The most lines of a changed brief that are named one by one.
const NAMED: usize = 40;

/// The wave of a project is read and written by one at a time.
static WAVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The clusters whose agents find things out and plan. `None`: nobody can do either.
fn clusters(ctx: &RunCtx) -> Option<(String, String)> {
    let finds = staffed(ctx)?;
    let plans = ctx.settings.clusters.iter().find(|c| c.id == PLANNING && c.is_light() && c.agents > 0);
    Some((finds.clone(), plans.map_or(finds, |c| c.id.clone())))
}

/// The lines of `new` that `old` lacks, and those of `old` that are gone, each cut to one line.
fn changes(old: &str, new: &str) -> (Vec<String>, Vec<String>) {
    let lines = |text: &str| -> Vec<String> {
        let line = |l: &str| l.split_whitespace().collect::<Vec<_>>().join(" ");
        text.lines().map(line).filter(|l| !l.is_empty()).collect()
    };
    let (old, new) = (lines(old), lines(new));
    let short = |l: &String| l.chars().take(LINE_CHARS).collect::<String>();
    let only = |all: &[String], other: &[String]| all.iter().filter(|l| !other.contains(l)).map(short).collect();
    (only(&new, &old), only(&old, &new))
}

impl Prover {
    /// Sees to the first wave: begins it for a project that has one, hands out its documents and then
    /// the plan, and follows what the owner says. Returns whether tests and building wait for it.
    pub(super) async fn wave(&self) -> Result<bool, StoreError> {
        let ctx = &self.ctx;
        let (store, project) = (&ctx.store, &ctx.settings.project);
        let Some(brief) = brief::of(store, project).await? else { return Ok(false) };
        let _one = WAVE.lock().await;
        let mut kept = load(store, project).await?;
        if kept.is_none() {
            let begins = ctx.settings.flow.wave_tasks != 0 && look::is_new(store, project).await?;
            kept = by_hand::take_up(ctx, &brief, most(ctx), begins).await?;
            if kept.is_none() && begins {
                kept = begin(ctx, &brief, most(ctx)).await?;
            }
        }
        let Some(mut wave) = kept else { return Ok(false) };
        if ctx.settings.flow.wave_tasks != 0 {
            // The owner may allow more while it goes on.
            wave.most = ctx.settings.flow.wave_tasks;
        }
        if wave.was_passed_over() && look::bare(ctx).await {
            wave.looked_back = false;
        }
        if wave.rests(&brief) && !self.lost_card(&wave).await? {
            return Ok(false);
        }
        let before = wave.clone();
        let can_work = ctx.models.capacity(ModelRole::Worker).available;
        wave.tick(now_ms(), can_work);
        if !can_work {
            // Whatever stands still now is no fault of the agent that has it.
            save(store, project, &wave).await?;
            return Ok(wave.holds());
        }
        self.follow(&mut wave, &brief).await?;
        let tasks = store.tasks(ctx.run_id).await?;
        if wave.by_hand && !wave.there && by_hand::follow(ctx, &mut wave, &tasks).await {
            self.planned(&mut wave).await?;
        }
        // What a document or the plan leaves open is handed out in the same look.
        let seen = self.see_to_docs(&mut wave, 0, &tasks).await?;
        wave.take_leads();
        let seen = self.see_to_docs(&mut wave, seen, &tasks).await?;
        self.see_to_parts(&mut wave, &tasks).await?;
        self.see_to_slice(&mut wave, &tasks).await?;
        let there = wave.there;
        self.see_to_plan(&mut wave, &tasks).await?;
        if wave.there && !there {
            // Before the tests are handed out in this very look: they would take every builder.
            self.see_to_slice(&mut wave, &tasks).await?;
        }
        self.see_to_docs(&mut wave, seen, &tasks).await?;
        self.ask(&mut wave).await?;
        if wave.holds() && wave.worked >= HOLD_MS {
            wave.free = true;
            let detail = format!("{}. It goes on, and the plan is followed once it is there.", wave.line());
            self.tell(Level::Warn, "", "The plan takes too long: the building begins beside it".into(), detail).await;
        }
        save(store, project, &wave).await?;
        if (Wave { seen: before.seen, worked: before.worked, ..wave.clone() }) != before {
            ctx.emit(RunEvent::Run);
        }
        Ok(wave.holds())
    }

    /// Takes up a brief that the owner replaced: what the documents and the plan have to follow. One of
    /// which little is left as it was is another project: then all is asked anew.
    async fn follow(&self, wave: &mut Wave, brief: &Brief) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let (store, project) = (&ctx.store, &ctx.settings.project);
        if wave.version == brief.version || wave.lost {
            wave.version = brief.version;
            return Ok(());
        }
        let old = store.meta(&brief_key(project)).await?.unwrap_or_default();
        let (new, gone) = changes(&old, &brief.text);
        let all = |text: &str| text.lines().filter(|l| !l.trim().is_empty()).count();
        let another = (new.len() + gone.len()) * 2 > all(&old) + all(&brief.text);
        // Who asked for documents by hand asks for others by hand too.
        if another && !wave.by_hand {
            for task in store.open_tasks(ctx.run_id).await?.iter().filter(|t| t.plans()) {
                give_up(ctx, task, "the owner wrote another brief").await?;
            }
            for card in wave.asked.iter().filter(|a| a.answer.is_none()).filter_map(|a| a.card) {
                store.close_card(card, "the owner wrote another brief").await?;
                ctx.emit(RunEvent::Desk);
            }
            // What is built already is not stopped for it.
            let free = !wave.holds();
            if let Some(again) = begin(ctx, brief, wave.most).await? {
                *wave = Wave { free, ..again };
            }
            return Ok(());
        }
        let list =
            |lines: &[String]| lines.iter().take(NAMED).map(|l| format!("\"{l}\"")).collect::<Vec<_>>().join(" ");
        if !new.is_empty() {
            wave.due.push(format!("The owner's brief says now: {}", list(&new)));
        }
        if !gone.is_empty() {
            wave.due.push(format!("The owner's brief does not say any more: {}", list(&gone)));
        }
        wave.version = brief.version;
        store.set_meta(&brief_key(project), &brief.text).await
    }
}

/// The most documents a wave of the project may write.
fn most(ctx: &RunCtx) -> u32 {
    if ctx.settings.flow.wave_tasks == 0 { WAVE_TASKS } else { ctx.settings.flow.wave_tasks }
}

/// Keeps a new wave for `brief` with at most `most` documents. `None`: no agent could write one.
async fn begin(ctx: &RunCtx, brief: &Brief, most: u32) -> Result<Option<Wave>, StoreError> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let Some((finds, plans)) = clusters(ctx) else { return Ok(None) };
    let wave = Wave::new(brief.version, most, (&finds, &plans), now_ms());
    store.set_meta(&brief_key(project), &brief.text).await?;
    save(store, project, &wave).await?;
    let event = NewEvent {
        level: Level::Note,
        kind: "outcome",
        subject: String::new(),
        title: format!("{} agents find things out and plan at once", wave.docs.len()),
        detail: format!("Each writes one document. Then one plan is made of them, {PLAN}, and the building begins."),
        link: "tasks",
    };
    store.add_event(event).await?;
    ctx.emit(RunEvent::Run);
    Ok(Some(wave))
}

/// Whether work on a goal has landed, or a goal works: then the project is being built.
async fn is_built(ctx: &RunCtx) -> Result<bool, StoreError> {
    let works = super::list(ctx)
        .await?
        .iter()
        .any(|(row, last)| row.best > 0 || standing(row, last.as_ref()) == Standing::Works);
    let landed = |t: &TaskRow| t.state == TaskState::Merged && t.data.outcome.is_some() && t.kind != "research";
    Ok(works || ctx.store.tasks(ctx.run_id).await?.iter().any(landed))
}

/// Begins the wave of a project that has none, because the owner wants it: also of one that was started
/// without. `anyway`: though the project is being built, or has a plan.
///
/// # Errors
/// The store failed. A wave that cannot begin is `Ok(Err(..))` with the reason.
pub(crate) async fn start(ctx: &RunCtx, anyway: bool) -> Result<Result<Whole, String>, StoreError> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let no = |why: &str| Ok(Err(why.to_owned()));
    let Some(brief) = brief::of(store, project).await? else {
        return no("the project has no brief: there is nothing to plan yet");
    };
    let _one = WAVE.lock().await;
    let mut old = match load(store, project).await? {
        Some(old) => Some(old),
        None => by_hand::take_up(ctx, &brief, most(ctx), true).await?,
    };
    if let Some(old) = old.as_mut().filter(|old| old.by_hand && !old.there) {
        old.there = by_hand::follow(ctx, old, &store.tasks(ctx.run_id).await?).await;
    }
    if let Some(old) = &old
        && !old.there
        && !old.lost
    {
        return Ok(Err(format!("it is on already ({})", old.line())));
    }
    if !anyway && (old.as_ref().is_some_and(|old| old.there) || is_there(ctx, PLAN).await) {
        return no("the project has a plan already; send `anyway` to have all of it asked and planned again");
    }
    if !anyway && is_built(ctx).await? {
        return no("work on the goals has landed already; send `anyway` to plan all the same");
    }
    for task in store.open_tasks(ctx.run_id).await?.iter().filter(|t| t.plans()) {
        give_up(ctx, task, "all of it is planned again").await?;
    }
    Ok(match begin(ctx, &brief, most(ctx)).await? {
        Some(wave) => Ok(Whole::of(&wave)),
        None => Err("the project has no agents that could do it".to_owned()),
    })
}

/// Does what the owner decided on a question of the plan.
///
/// # Errors
/// The store failed.
pub(super) async fn said(ctx: &RunCtx, asks: &str, option: usize) -> Result<(), StoreError> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let _one = WAVE.lock().await;
    let Some(mut wave) = load(store, project).await? else { return Ok(()) };
    let Some(asked) = wave.asked.iter_mut().find(|a| a.ask.asks == asks) else { return Ok(()) };
    let Some(way) = asked.ask.ways.get(option) else { return Ok(()) };
    let changes = asked.answer.unwrap_or(0) != option;
    let said = format!("The owner decided on \"{asks}\": {} ({})", way.label, way.means);
    asked.answer = Some(option);
    if changes {
        wave.due.push(said);
    }
    save(store, project, &wave).await?;
    ctx.emit(RunEvent::Run);
    Ok(())
}

/// Whether the file or folder `name` is on main.
async fn is_there(ctx: &RunCtx, name: &str) -> bool {
    let project = &ctx.settings.project;
    let Ok(Some(main)) = ctx.repos.rev(project, MAIN).await else { return false };
    ctx.repos.present(project, &main, &[name.to_owned()]).await.is_ok_and(|there| !there.is_empty())
}

/// Ends a task of the wave whose agent says that it cannot do it.
///
/// # Errors
/// The store failed.
pub(crate) async fn blocked(ctx: &RunCtx, caller: &Caller, task: &TaskRow, reason: &str) -> Result<HandIn, StoreError> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let _one = WAVE.lock().await;
    if let Some(mut wave) = load(store, project).await? {
        wave.ended_without(&task.id, reason);
        save(store, project, &wave).await?;
    }
    end_without(ctx, caller, task, reason).await
}

#[cfg(test)]
#[path = "wave_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "wide_tests.rs"]
mod wide_tests;
