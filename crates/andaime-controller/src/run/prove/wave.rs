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
mod lenses;
mod paper;
mod parts;
mod slice;
mod told;

use super::look::{self, Say};
use super::round::Prover;
use super::script;
use super::write::{HandIn, Reading, Stop, end_without, give_up, read_by_auditor, staffed, why};
use super::{Recipe, Standing, standing};
use crate::brief::{self, Brief};
use crate::config::{PLANNING, WAVE_TASKS};
use crate::git::{GitError, MAIN};
use crate::run::host::WorkerLink;
use crate::run::{Caller, ModelRole, RunCtx, RunEvent};
use andaime_store::{
    CardRow, CardState, FOR_PLAN, Level, NewEvent, NewTask, Store, StoreError, TaskData, TaskRow, TaskState, now_ms,
};
use lenses::LENSES;
use paper::{Ask, PLAN};
use parts::Part;
use serde::{Deserialize, Serialize};
use slice::Piece;
pub(in crate::run::prove) use slice::says_start;
pub(in crate::run) use slice::{Ground, Slices, ground};
use std::collections::BTreeMap;
use std::sync::Arc;
use told::Wish;

/// The plan, for the texts of others.
pub(in crate::run::prove) const PLAN_FILE: &str = PLAN;
/// The building waits for the plan at most so long. Only time in which the wave could go on counts:
/// not a pause, not a stopped controller, not a day on which no model can be used.
const HOLD_MS: i64 = 60 * 60_000;
/// After so long the plan is made of the documents that are there.
const GATHER_MS: i64 = 40 * 60_000;
/// The most that counts between two looks.
const STEP_MS: i64 = 5 * 60_000;
/// So many tasks for one document, or for the plan, may end without it.
const TRIES: u32 = 3;
/// So many times the auditor may send a plan back. Then it is taken as it is, with what is missed.
const REVIEWS: u32 = 2;
/// A question that comes from an answer to a question, and so on: so deep. And so many times the
/// questions of a plan are looked into.
const DEEP: u32 = 3;
/// So many questions that the plan left open are looked into at once. The plan holds without the answers,
/// and all agents share the turns the models have: thirty of them made every builder wait.
const BESIDE_BUILDING: usize = 4;
/// The most of one line of the brief, or of one reason, that is told on.
const LINE_CHARS: usize = 400;
/// The most characters of a question that are the title of its task.
const TITLE_CHARS: usize = 100;
/// The most lines of a changed brief that are named one by one.
const NAMED: usize = 40;

/// The wave of a project is read and written by one at a time.
static WAVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How a document stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// It is to be written, or somebody writes it.
    #[default]
    Open,
    /// It is written and on its way to main.
    Written,
    There,
    /// Nobody brought it.
    Without,
    /// The owner does not want it.
    Out,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Doc {
    file: String,
    title: String,
    asks: String,
    /// The cluster whose agents write it.
    cluster: String,
    /// The document that left the question open, and how far that is from the first ones.
    from: Option<String>,
    depth: u32,
    task: Option<String>,
    /// The tasks that ended without it, and what the last one said.
    tries: u32,
    why: String,
    state: State,
    /// The questions it leaves open, until they were seen to.
    leads: Vec<String>,
    /// How long it is, with the files beside it that belong to it.
    chars: usize,
    /// Its writer was told that a file of it is long.
    remarked: bool,
}

impl Doc {
    /// Its task ended without it.
    fn ended_without(&mut self, reason: String) {
        (self.task, self.why, self.leads) = (None, reason, Vec::new());
        self.tries += 1;
        self.state = if self.tries < TRIES { State::Open } else { State::Without };
    }
}

/// The making of the plan, or one more pass over it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Job {
    /// What it has to follow that the documents do not say.
    what: Vec<String>,
    task: Option<String>,
    tries: u32,
    why: String,
    reviews: u32,
    remarked: bool,
    /// What the plan asks the owner.
    asks: Vec<Ask>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Asked {
    ask: Ask,
    answer: Option<usize>,
    card: Option<i64>,
}

impl Asked {
    /// The question with what holds now.
    fn holds(&self) -> String {
        let label = self.ask.ways.get(self.answer.unwrap_or(0)).map_or("", |w| w.label.as_str());
        let by = if self.answer.is_some() { "the owner decided" } else { "until the owner answers" };
        format!("{} {label} ({by})", self.ask.asks)
    }
}

/// The first wave of a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Wave {
    began: i64,
    /// The brief it follows.
    version: u32,
    /// The most documents it writes.
    most: u32,
    /// How long it went on, and when it was looked at last.
    worked: i64,
    seen: i64,
    docs: Vec<Doc>,
    /// Questions nobody looks into.
    left: Vec<String>,
    /// What was said since that the plan does not follow yet.
    due: Vec<String>,
    /// The documents that were finished after the plan was begun. It follows them when none is waited for.
    late: Vec<String>,
    /// How many times the questions of the plan became documents.
    rounds: u32,
    /// The documents are too many for one agent: several join them, each a part of the plan ([`parts`]).
    parted: bool,
    parts: Vec<Part>,
    plan: Job,
    /// The plan is on main.
    there: bool,
    /// The building does not wait for it any more.
    free: bool,
    /// Nobody could make a plan.
    lost: bool,
    /// What the auditor still missed in the plan.
    missed: Vec<String>,
    asked: Vec<Asked>,
    /// The project's recipe as it came from the plan. Tests add to it later.
    starts: Option<Recipe>,
    /// The plan was to be brought up to the form that says how the product starts and what its parts are.
    form_asked: bool,
    /// The first slice was cut into its pieces, or there was nothing to cut any more.
    cut: bool,
    /// It was seen whether goals that were begun before the plan got anywhere.
    looked_back: bool,
    pieces: Vec<Piece>,
    /// Somebody made the tasks for the documents and the plan by hand ([`by_hand`]): so many documents,
    /// and so many of them are there.
    by_hand: bool,
    theirs: usize,
    theirs_there: usize,
}

fn key(project: &str) -> String {
    format!("wave.{project}")
}

/// The key of the brief's text that the wave follows.
fn brief_key(project: &str) -> String {
    format!("wave-brief.{project}")
}

async fn load(store: &Store, project: &str) -> Result<Option<Wave>, StoreError> {
    let Some(text) = store.meta(&key(project)).await? else { return Ok(None) };
    serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("the first wave"))
}

async fn save(store: &Store, project: &str, wave: &Wave) -> Result<(), StoreError> {
    let text = serde_json::to_string(wave).map_err(|_| StoreError::Encode("the first wave"))?;
    store.set_meta(&key(project), &text).await
}

impl Wave {
    /// A wave that begins now, with `finds` and `plans` as the clusters for its first documents.
    fn new(version: u32, most: u32, (finds, plans): (&str, &str), now: i64) -> Self {
        let doc = |lens: &lenses::Lens| Doc {
            file: lens.file.into(),
            title: lens.title.into(),
            asks: lens.asks.into(),
            cluster: if lens.plans { plans } else { finds }.to_owned(),
            ..Doc::default()
        };
        Self { began: now, seen: now, version, most, docs: LENSES.iter().map(doc).collect(), ..Self::default() }
    }

    /// Whether tests and building wait for the plan.
    fn holds(&self) -> bool {
        !(self.there || self.free || self.lost)
    }

    /// Whether nothing is left to do for now.
    fn rests(&self, brief: &Brief) -> bool {
        let answered = |a: &Asked| a.answer.is_some() || a.card.is_some();
        let followed = self.due.is_empty() && self.late.is_empty() && self.plan == Job::default();
        let over = self.lost || self.there && followed && self.is_cut();
        let docs = |d: &Doc| !matches!(d.state, State::Open | State::Written) && d.leads.is_empty();
        over && self.version == brief.version && self.docs.iter().all(docs) && self.asked.iter().all(answered)
    }

    fn count(&self, states: &[State]) -> usize {
        self.docs.iter().filter(|d| states.contains(&d.state)).count()
    }

    /// The time since the last look counts, unless no model could be used.
    fn tick(&mut self, now: i64, can_work: bool) {
        if can_work && self.holds() {
            self.worked = self.worked.saturating_add(now.saturating_sub(self.seen).clamp(0, STEP_MS));
        }
        self.seen = now;
    }

    /// `task` ended without what it was for.
    fn ended_without(&mut self, task: &str, reason: &str) {
        let reason: String = reason.trim().chars().take(LINE_CHARS).collect();
        if let Some(doc) = self.written_by(task) {
            doc.ended_without(reason);
        } else if self.plan.task.as_deref() == Some(task) {
            (self.plan.task, self.plan.why, self.plan.asks) = (None, reason, Vec::new());
            self.plan.tries += 1;
        }
    }

    /// The document or the part of the plan that `task` writes.
    fn written_by(&mut self, task: &str) -> Option<&mut Doc> {
        let parts = self.parts.iter_mut().map(|p| &mut p.doc);
        self.docs.iter_mut().chain(parts).find(|d| d.task.as_deref() == Some(task))
    }

    /// The questions that documents left open become documents of their own.
    fn take_leads(&mut self) {
        if self.there && self.plan.task.is_some() {
            // The plan is being brought up to something: after that.
            return;
        }
        // Once the first plan is being made of what is there, no more is begun.
        let closed = self.lost || !self.there && (self.plan.task.is_some() || self.worked >= GATHER_MS);
        let mut leads = Vec::new();
        for doc in self.docs.iter_mut().filter(|d| matches!(d.state, State::Written | State::There)) {
            let (from, depth, cluster) = (doc.file.clone(), doc.depth + 1, doc.cluster.clone());
            let depth = |n: usize| if n < paper::MAX_OPEN { depth } else { u32::MAX };
            let asked = doc.leads.drain(..).enumerate();
            leads.extend(asked.map(|(n, q)| (q, from.clone(), depth(n), cluster.clone())));
        }
        for (question, from, depth, cluster) in leads {
            self.look_into(question, from, if closed { u32::MAX } else { depth }, cluster);
        }
    }

    /// The questions that the plan leaves `open` become documents too. Returns how many.
    fn take_open(&mut self, open: Vec<String>, cluster: &str) -> usize {
        let before = self.docs.len();
        for question in open {
            let room = self.rounds < DEEP && self.docs.len() - before < paper::MAX_OPEN_OF_PLAN;
            self.look_into(question, PLAN.to_owned(), if room { 1 } else { u32::MAX }, cluster.to_owned());
        }
        let more = self.docs.len() - before;
        self.rounds += u32::from(more > 0);
        more
    }

    /// `question`, which `from` left open, becomes a document as far as it is new and there is room.
    fn look_into(&mut self, question: String, from: String, depth: u32, cluster: String) {
        let known = |d: &Doc| paper::same(&d.asks, &question) || paper::same(&d.title, &question);
        if self.docs.iter().any(known) || self.left.iter().any(|l| paper::same(l, &question)) {
            return;
        }
        if depth > DEEP || self.docs.len() >= usize::try_from(self.most).unwrap_or(usize::MAX) {
            self.left.push(question);
            return;
        }
        let file = paper::file_for(&question, &|file| self.docs.iter().any(|d| d.file == file));
        let (title, asks) = (told::cut(&question, TITLE_CHARS), question);
        self.docs.push(Doc { file, title, asks, cluster, depth, from: Some(from), ..Doc::default() });
    }

    /// What the owner was asked by the plan, each with what holds.
    fn owner(&self) -> impl Iterator<Item = String> + '_ {
        self.asked.iter().map(Asked::holds)
    }

    /// The documents that are written, and all that are to be.
    fn documents(&self) -> (usize, usize) {
        let mine = self.docs.len() - self.count(&[State::Out, State::Without]);
        (self.count(&[State::Written, State::There]) + self.theirs_there, mine + self.theirs)
    }

    /// Whether one plan is being made of the documents.
    fn is_joined(&self) -> bool {
        let written = self.count(&[State::Open, State::Written]) == 0;
        self.plan.task.is_some() || self.parted && written || self.by_hand && self.theirs_there == self.theirs
    }

    /// How it stands, in one line.
    fn line(&self) -> String {
        let (written, total) = self.documents();
        let open = self.count(&[State::Open, State::Written]);
        let built = self.pieces.iter().filter(|p| p.state == State::There).count();
        match (self.there, self.is_joined()) {
            (true, _) if !self.is_cut() && !self.pieces.is_empty() => {
                format!(
                    "the plan is there: {PLAN}; {built} of {} pieces of the first slice are built",
                    self.pieces.len()
                )
            }
            (true, _) if open > 0 => format!("the plan is there: {PLAN}; its open questions are looked into: {open}"),
            (true, _) => format!("the plan is there: {PLAN}"),
            (false, true) if self.parts_under_way() > 0 => {
                let (all, there) = (self.parts.len(), self.parts.len() - self.parts_under_way());
                format!("planning: {written} documents are joined in {all} parts, {there} of them there")
            }
            (false, true) => format!("planning: one agent makes one plan of {written} documents"),
            (false, false) => format!("planning: {written} of {total} documents"),
        }
    }
}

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

    /// Whether a question of the plan is not on the owner's desk any more though they did not answer.
    async fn lost_card(&self, wave: &Wave) -> Result<bool, StoreError> {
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

    /// Looks at the tasks of the documents from the one at `from` on. Returns how many documents there are.
    async fn see_to_docs(&self, wave: &mut Wave, from: usize, tasks: &[TaskRow]) -> Result<usize, StoreError> {
        for n in from..wave.docs.len() {
            let Some(mut doc) = wave.docs.get(n).cloned() else { break };
            let late = wave.plan.task.is_some() || wave.there || wave.is_past(&doc);
            let on = |d: &&Doc| d.task.is_some() && d.state == State::Open;
            if wave.there && doc.task.is_none() && wave.docs.iter().filter(on).count() >= BESIDE_BUILDING {
                continue; // it waits for one of those
            }
            let files = vec![doc.file.clone(), parts::beside(&doc.file)];
            // Once there is a plan, whoever builds by it goes first.
            let priority = if wave.there { "normal" } else { "path" };
            if self.see_to_paper(&mut doc, (files, priority), tasks).await? && late {
                wave.late.push(doc.file.clone());
            }
            if let Some(there) = wave.docs.get_mut(n) {
                *there = doc;
            }
        }
        Ok(wave.docs.len())
    }

    /// Begins the parts of the plan whose documents are there, and looks at their tasks.
    async fn see_to_parts(&self, wave: &mut Wave, tasks: &[TaskRow]) -> Result<(), StoreError> {
        if let Some((_, cluster)) = clusters(&self.ctx) {
            wave.begin_parts(&cluster);
        }
        for part in &mut wave.parts {
            let files = part.files();
            self.see_to_paper(&mut part.doc, (files, "path"), tasks).await?;
        }
        Ok(())
    }

    /// Looks at the task that writes `doc` and may change `files`, and gives it to the next agent when it
    /// ended without. Returns whether the document came to main just now.
    async fn see_to_paper(
        &self,
        doc: &mut Doc,
        (files, priority): (Vec<String>, &str),
        tasks: &[TaskRow],
    ) -> Result<bool, StoreError> {
        if !matches!(doc.state, State::Open | State::Written) {
            return Ok(false);
        }
        let Some(task) = found(doc.task.as_deref(), &doc.file, tasks) else {
            // It was not handed out yet, or in a run that is over.
            (doc.task, doc.state) = (None, State::Open);
            doc.task =
                self.hand_out(doc.title.clone(), doc.cluster.clone(), doc.asks.clone(), (files, priority)).await?;
            return Ok(false);
        };
        doc.task = Some(task.id.clone());
        match task.state {
            TaskState::Merged => {
                doc.state = State::There;
                return Ok(true);
            }
            TaskState::Gate => doc.state = State::Written,
            TaskState::Paused => {
                let reason = why(task);
                give_up(&self.ctx, task, &reason).await?;
                doc.ended_without(told::cut(reason.trim(), LINE_CHARS));
            }
            TaskState::Replaced => {
                if let Some(next) = task.data.replaced_by.first() {
                    doc.task = Some(next.clone());
                } else {
                    (doc.state, doc.why) = (State::Out, why(task));
                }
            }
            _ => doc.state = State::Open,
        }
        Ok(false)
    }

    /// Has the plan made once the documents are there, and brought up to what was said since.
    async fn see_to_plan(&self, wave: &mut Wave, tasks: &[TaskRow]) -> Result<(), StoreError> {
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
    async fn planned(&self, wave: &mut Wave) -> Result<(), StoreError> {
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

    /// Adds a task of the wave that writes `files`. Returns its id.
    async fn hand_out(
        &self,
        title: String,
        cluster: String,
        description: String,
        (files, priority): (Vec<String>, &str),
    ) -> Result<Option<String>, StoreError> {
        // The cluster it was meant for may have no agents any more.
        let there = |c: &&crate::run::Cluster| c.id == cluster && c.agents > 0;
        let Some(cluster) = self.ctx.settings.clusters.iter().find(there).map(|c| c.id.clone()).or(staffed(&self.ctx))
        else {
            return Ok(None);
        };
        let task = NewTask {
            key: "wave".into(),
            cluster,
            title,
            kind: "research".into(),
            priority: priority.into(),
            deps: Vec::new(),
            data: TaskData { description, files, created_by: FOR_PLAN.into(), ..TaskData::default() },
        };
        super::added(&self.ctx, task).await
    }

    /// Puts before the owner what the plan leaves to them.
    async fn ask(&self, wave: &mut Wave) -> Result<(), StoreError> {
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
async fn plan_on_main(ctx: &RunCtx) -> String {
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

/// The most documents a wave of the project may write.
fn most(ctx: &RunCtx) -> u32 {
    if ctx.settings.flow.wave_tasks == 0 { WAVE_TASKS } else { ctx.settings.flow.wave_tasks }
}

/// The task `id`, or an open one of the wave for `file` that the controller did not get to write down.
fn found<'a>(id: Option<&str>, file: &str, tasks: &'a [TaskRow]) -> Option<&'a TaskRow> {
    match id {
        Some(id) => tasks.iter().find(|t| t.id == id),
        None => {
            tasks.iter().find(|t| t.plans() && t.state.is_open() && t.data.files.first().is_some_and(|f| f == file))
        }
    }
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

/// The folder and the file of a brief that is not in the repository, in an agent's checkout.
const BESIDE: &str = ".andaime";
const BRIEF_BESIDE: &str = "brief.md";

/// What the packet of a task of the wave says.
///
/// # Errors
/// The store failed.
pub(crate) async fn tell(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    if task.builds_slice() {
        return slice::tell(ctx, task).await;
    }
    if !task.plans() {
        return Ok(None);
    }
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let (Some(wave), Some(brief)) = (load(store, project).await?, brief::of(store, project).await?) else {
        return Ok(None);
    };
    let mut asked = look::asked(store, project).await?;
    asked.extend(wave.owner());
    let beside = format!("{BESIDE}/{BRIEF_BESIDE}");
    let file = if brief.laid && !brief.outside { brief::FILE } else { beside.as_str() };
    let wish = Wish { brief: &brief.text, file, asked: &asked };
    let Some(name) = task.data.files.first() else { return Ok(None) };
    let there = is_there(ctx, name).await;
    if name == PLAN {
        return Ok(Some(told::for_planner(&wave, &wish, there)));
    }
    if let Some(part) = wave.parts.iter().find(|p| p.doc.file == *name) {
        return Ok(Some(told::for_joiner(&wave, part, &wish, there)));
    }
    let doc = wave.docs.iter().find(|d| d.file == *name);
    Ok(doc.map(|doc| told::for_writer(&wave, doc, &wish, there)))
}

/// The commands that lay the brief into the checkout of a task of the wave, where the repository has
/// none.
///
/// # Errors
/// The store failed.
pub(crate) async fn lay(ctx: &RunCtx, task: &TaskRow) -> Result<Vec<String>, StoreError> {
    let brief = if task.plans() { brief::of(&ctx.store, &ctx.settings.project).await? } else { None };
    let Some(brief) = brief.filter(|b| !b.laid || b.outside) else { return Ok(Vec::new()) };
    let mut parts = script::split(BRIEF_BESIDE, &brief.text);
    // The folder ignores itself: no commit takes it.
    parts.push((".gitignore".into(), "*\n".into()));
    Ok(parts.into_iter().map(|part| script::lay_over(BESIDE, &BTreeMap::from([part]))).collect())
}

/// Where every other task finds what was planned and found out. `None`: there is nothing yet, or `task`
/// is one of those that write it.
///
/// # Errors
/// The store failed.
pub(crate) async fn pointer(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let writes = task.plans() || by_hand::writes(task);
    let Some(wave) = load(&ctx.store, &ctx.settings.project).await?.filter(|_| !writes) else { return Ok(None) };
    if wave.there {
        let plan = plan_on_main(ctx).await;
        let mut part = parts::part_for(&plan, &task.data.files);
        if let Some(file) = &part
            && !is_there(ctx, file).await
        {
            part = None;
        }
        return Ok(Some(parts::where_to_read(&plan, part.as_deref())));
    }
    let any = wave.count(&[State::There]) + wave.theirs_there > 0;
    Ok(any.then(|| {
        format!(
            "What others found out and planned for the whole project is in `docs/research/` and `docs/plan/`, and one \
             plan is made of it: `{PLAN}`, as soon as it is there. Read what your task touches before you begin."
        )
    }))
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

/// Looks through what a task of the wave committed, before it may go to main. `Err`: what its agent has
/// to mend first.
///
/// # Errors
/// The store failed.
pub(crate) async fn check(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (sha, worker): (&str, &str),
) -> Result<Result<(), String>, StoreError> {
    match check_file(link, ctx, (caller, exec_id), task, (sha, worker)).await {
        Ok(()) => Ok(Ok(())),
        Err(Stop::Tell(why)) => Ok(Err(why)),
        Err(Stop::Store(error)) => Err(error),
    }
}

async fn check_file(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (sha, worker): (&str, &str),
) -> Result<(), Stop> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let Some(file) = task.data.files.first() else { return Ok(()) };
    let unread = |file: &str, error: GitError| Stop::Tell(format!("`{file}` could not be read: {error}"));
    let text = match ctx.repos.text(project, sha, file, paper::READ_BYTES).await {
        Ok(Some(text)) => text,
        Ok(None) => return Err(Stop::Tell(format!("`{file}` is not there: write it, then finish again"))),
        Err(error) => return Err(unread(file, error)),
    };
    let Some(wave) = load(store, project).await? else { return Ok(()) };
    let is_plan = wave.plan.task.as_deref() == Some(task.id.as_str());
    // What needed more room than one file: each has its line in the document it belongs to.
    let folder = if is_plan { parts::FOLDER } else { file.trim_end_matches(".md") };
    let beside = ctx.repos.files(project, sha, folder, paper::READ_BYTES).await.map_err(|e| unread(folder, e))?;
    let (read, own) = if is_plan {
        let asks = if wave.by_hand { paper::read_any_plan(&text) } else { paper::read_plan(&text, wave.parted) };
        (asks.map(|asks| (asks, Vec::new())), !wave.by_hand)
    } else if wave.parts.iter().any(|p| p.doc.file == *file) {
        (paper::read_part(&text).map(|()| Default::default()), true)
    } else {
        (paper::read_doc(&text).map(|leads| (Vec::new(), leads)), true)
    };
    let mut wrong = read.as_ref().err().cloned().unwrap_or_default();
    // Everybody begins by it at once. A plan from before that is asked for it where it still helps.
    if is_plan && (!wave.there || wave.form_asked && !wave.cut) {
        wrong.extend(paper::read_form(&text).err().unwrap_or_default());
        if paper::read_start(&text).is_none() {
            // Whoever began before the form was asked for was not told of it.
            wrong.push(told::lacks_form(wave.parted || parts::is_map(&text)));
        }
    }
    let unnamed = beside.keys().filter(|name| own && !text.contains(name.as_str()));
    wrong.extend(unnamed.map(|name| {
        format!(
            "it does not name `{folder}/{name}`: add a line that says what is in it, or delete the file if it is old"
        )
    }));
    let (Ok((asks, leads)), true) = (read, wrong.is_empty()) else {
        let wrong = wrong.join("\n- ");
        return Err(Stop::Tell(format!("`{file}` is not right yet:\n- {wrong}\nMend all of it, then finish again.")));
    };
    let mut sizes = vec![(file.clone(), text.chars().count())];
    if !is_plan {
        let size = |(name, text): (&String, &Vec<u8>)| {
            (format!("{folder}/{name}"), String::from_utf8_lossy(text).chars().count())
        };
        sizes.extend(beside.iter().map(size));
    }
    let remark = paper::remark(&sizes, folder).filter(|_| own);
    {
        let _one = WAVE.lock().await;
        let Some(mut wave) = load(store, project).await? else { return Ok(()) };
        let told = if is_plan {
            &mut wave.plan.remarked
        } else {
            let Some(doc) = wave.written_by(&task.id) else { return Ok(()) };
            (doc.leads, doc.chars) = (leads, sizes.iter().map(|(_, chars)| chars).sum());
            &mut doc.remarked
        };
        // It is said once: whoever wrote it knows best.
        let remark = remark.filter(|_| !std::mem::replace(told, true));
        save(store, project, &wave).await?;
        if let Some(remark) = remark {
            return Err(Stop::Tell(remark));
        }
    }
    if is_plan { check_plan(link, ctx, (caller, exec_id), task, (sha, worker), (&text, asks)).await } else { Ok(()) }
}

/// Has the auditor compare the plan `text` with the brief and what it was made of. `asks`: what it leaves
/// to the owner.
async fn check_plan(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (sha, worker): (&str, &str),
    (text, asks): (&str, Vec<Ask>),
) -> Result<(), Stop> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let of_task = |wave: &Wave| wave.plan.task.as_deref() == Some(task.id.as_str());
    let Some(wave) = load(store, project).await?.filter(of_task) else { return Ok(()) };
    let brief = brief::of(store, project).await?.unwrap_or_default();
    let reading = Reading {
        what: "the plan of the whole project".to_owned(),
        asked: told::for_reviewer(&wave, &brief.text, text),
        worker: worker.to_owned(),
        files: None,
        web: false,
        // Main has the plan as it was, and the documents before they were mended with it.
        commit: Some(sha.to_owned()),
    };
    // It was sent back often enough: it is taken as it is.
    let missed = match wave.plan.reviews < REVIEWS {
        true => read_by_auditor(link, ctx, (caller, exec_id), task, reading).await?.err().unwrap_or_default(),
        false => wave.missed,
    };
    let _one = WAVE.lock().await;
    let Some(mut wave) = load(store, project).await?.filter(of_task) else { return Ok(()) };
    let again = !missed.is_empty() && wave.plan.reviews < REVIEWS;
    wave.plan.reviews += u32::from(again);
    (wave.plan.asks, wave.missed) = (asks, missed);
    save(store, project, &wave).await?;
    if again {
        return Err(Stop::Tell(format!(
            "another agent compared the plan with the brief and the documents, and sends it back:\n- {}\nMend that, \
             then finish again.",
            wave.missed.join("\n- ")
        )));
    }
    Ok(())
}

/// The first wave while the building waits for it, for the Overview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// `documents` while they are written, then `plan`.
    pub state: &'static str,
    /// "planning: 14 of 20 documents".
    pub line: String,
    pub done: usize,
    pub total: usize,
    pub since: i64,
    /// The task that makes the plan of them.
    pub task: Option<String>,
    /// Whether tests and building wait for it.
    pub holds: bool,
    /// Somebody made its tasks by hand: the machine only looks on.
    #[serde(skip)]
    pub by_hand: bool,
}

impl Shown {
    fn of(wave: &Wave) -> Option<Self> {
        if wave.there || wave.lost {
            return None;
        }
        let (done, total) = wave.documents();
        Some(Self {
            state: if wave.is_joined() { "plan" } else { "documents" },
            line: wave.line(),
            done,
            total,
            since: wave.began,
            task: wave.plan.task.clone(),
            holds: wave.holds(),
            by_hand: wave.by_hand,
        })
    }
}

/// How far the first wave of `project` is. `None`: it has none, or its plan is there.
///
/// # Errors
/// The store failed.
pub async fn shown(store: &Store, project: &str) -> Result<Option<Shown>, StoreError> {
    Ok(load(store, project).await?.as_ref().and_then(Shown::of))
}

/// All of a first wave, for whoever asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Whole {
    line: String,
    /// Tests and building wait for the plan.
    holds: bool,
    /// The plan, once it is on main.
    plan: Option<&'static str>,
    /// Somebody made the tasks for the documents and the plan by hand. `documents` has only those that
    /// answer what their plan left open.
    by_hand: bool,
    /// The most documents it writes.
    most: u32,
    worked_minutes: i64,
    documents: Vec<Paper>,
    /// What joins the documents where they are too many for one agent. The plan is a map of these.
    parts: Vec<Paper>,
    /// Open questions nobody looked into.
    left: Vec<String>,
    /// What the plan does not follow yet.
    due: Vec<String>,
    /// What the auditor still missed in the plan.
    missed: Vec<String>,
    /// What the plan asks the owner, each with what holds.
    questions: Vec<String>,
    /// The pieces of the first slice that are built at the same time.
    pieces: Vec<Paper>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Paper {
    file: String,
    title: String,
    state: State,
    task: Option<String>,
    why: String,
}

impl Whole {
    fn of(wave: &Wave) -> Self {
        let paper = |d: &Doc| Paper {
            file: d.file.clone(),
            title: d.title.clone(),
            state: d.state,
            task: d.task.clone(),
            why: d.why.clone(),
        };
        let piece = |p: &Piece| Paper {
            file: p.folders.join(", "),
            title: format!("{}: {}", p.name, p.says),
            state: p.state,
            task: p.task.clone(),
            why: p.why.clone(),
        };
        Self {
            line: wave.line(),
            holds: wave.holds(),
            plan: wave.there.then_some(PLAN),
            by_hand: wave.by_hand,
            most: wave.most,
            worked_minutes: wave.worked / 60_000,
            documents: wave.docs.iter().map(paper).collect(),
            parts: wave.parts.iter().map(|p| paper(&p.doc)).collect(),
            left: wave.left.clone(),
            due: wave.due.clone(),
            missed: wave.missed.clone(),
            questions: wave.owner().collect(),
            pieces: wave.pieces.iter().map(piece).collect(),
        }
    }
}

/// All of the first wave of `project`, if it has one.
///
/// # Errors
/// The store failed.
pub async fn whole(store: &Store, project: &str) -> Result<Option<Whole>, StoreError> {
    Ok(load(store, project).await?.as_ref().map(Whole::of))
}

#[cfg(test)]
#[path = "wave_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "wide_tests.rs"]
mod wide_tests;
