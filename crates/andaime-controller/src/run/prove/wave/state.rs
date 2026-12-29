//! How the first wave of a project stands, and how that is kept with the project: its documents, the
//! plan, and what the plan asks the owner.

use super::lenses::{self, LENSES};
use super::paper::{self, Ask, PLAN};
use super::parts::Part;
use super::slice::Piece;
use super::{DEEP, GATHER_MS, LINE_CHARS, TITLE_CHARS, TRIES, told};
use crate::brief::Brief;
use crate::run::prove::Recipe;
use andaime_store::{Store, StoreError};
use serde::{Deserialize, Serialize};

/// The most that counts between two looks.
pub(super) const STEP_MS: i64 = 5 * 60_000;

/// How a document stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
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
pub(super) struct Doc {
    pub(super) file: String,
    pub(super) title: String,
    pub(super) asks: String,
    /// The cluster whose agents write it.
    pub(super) cluster: String,
    /// The document that left the question open, and how far that is from the first ones.
    pub(super) from: Option<String>,
    pub(super) depth: u32,
    pub(super) task: Option<String>,
    /// The tasks that ended without it, and what the last one said.
    pub(super) tries: u32,
    pub(super) why: String,
    pub(super) state: State,
    /// The questions it leaves open, until they were seen to.
    pub(super) leads: Vec<String>,
    /// How long it is, with the files beside it that belong to it.
    pub(super) chars: usize,
    /// Its writer was told that a file of it is long.
    pub(super) remarked: bool,
}

impl Doc {
    /// Its task ended without it.
    pub(super) fn ended_without(&mut self, reason: String) {
        (self.task, self.why, self.leads) = (None, reason, Vec::new());
        self.tries += 1;
        self.state = if self.tries < TRIES { State::Open } else { State::Without };
    }
}

/// The making of the plan, or one more pass over it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Job {
    /// What it has to follow that the documents do not say.
    pub(super) what: Vec<String>,
    pub(super) task: Option<String>,
    pub(super) tries: u32,
    pub(super) why: String,
    pub(super) reviews: u32,
    pub(super) remarked: bool,
    /// What the plan asks the owner.
    pub(super) asks: Vec<Ask>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Asked {
    pub(super) ask: Ask,
    pub(super) answer: Option<usize>,
    pub(super) card: Option<i64>,
}

impl Asked {
    /// The question with what holds now.
    pub(super) fn holds(&self) -> String {
        let label = self.ask.ways.get(self.answer.unwrap_or(0)).map_or("", |w| w.label.as_str());
        let by = if self.answer.is_some() { "the owner decided" } else { "until the owner answers" };
        format!("{} {label} ({by})", self.ask.asks)
    }
}

/// The first wave of a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Wave {
    pub(super) began: i64,
    /// The brief it follows.
    pub(super) version: u32,
    /// The most documents it writes.
    pub(super) most: u32,
    /// How long it went on, and when it was looked at last.
    pub(super) worked: i64,
    pub(super) seen: i64,
    pub(super) docs: Vec<Doc>,
    /// Questions nobody looks into.
    pub(super) left: Vec<String>,
    /// What was said since that the plan does not follow yet.
    pub(super) due: Vec<String>,
    /// The documents that were finished after the plan was begun. It follows them when none is waited for.
    pub(super) late: Vec<String>,
    /// How many times the questions of the plan became documents.
    pub(super) rounds: u32,
    /// The documents are too many for one agent: several join them, each a part of the plan ([`parts`](super::parts)).
    pub(super) parted: bool,
    pub(super) parts: Vec<Part>,
    pub(super) plan: Job,
    /// The plan is on main.
    pub(super) there: bool,
    /// The building does not wait for it any more.
    pub(super) free: bool,
    /// Nobody could make a plan.
    pub(super) lost: bool,
    /// What the auditor still missed in the plan.
    pub(super) missed: Vec<String>,
    pub(super) asked: Vec<Asked>,
    /// The project's recipe as it came from the plan. Tests add to it later.
    pub(super) starts: Option<Recipe>,
    /// The plan was to be brought up to the form that says how the product starts and what its parts are.
    pub(super) form_asked: bool,
    /// The first slice was cut into its pieces, or there was nothing to cut any more.
    pub(super) cut: bool,
    /// It was seen whether goals that were begun before the plan got anywhere.
    pub(super) looked_back: bool,
    pub(super) pieces: Vec<Piece>,
    /// Somebody made the tasks for the documents and the plan by hand ([`by_hand`](super::by_hand)): so many documents,
    /// and so many of them are there.
    pub(super) by_hand: bool,
    pub(super) theirs: usize,
    pub(super) theirs_there: usize,
}

pub(super) fn key(project: &str) -> String {
    format!("wave.{project}")
}

/// The key of the brief's text that the wave follows.
pub(super) fn brief_key(project: &str) -> String {
    format!("wave-brief.{project}")
}

pub(super) async fn load(store: &Store, project: &str) -> Result<Option<Wave>, StoreError> {
    let Some(text) = store.meta(&key(project)).await? else { return Ok(None) };
    serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("the first wave"))
}

pub(super) async fn save(store: &Store, project: &str, wave: &Wave) -> Result<(), StoreError> {
    let text = serde_json::to_string(wave).map_err(|_| StoreError::Encode("the first wave"))?;
    store.set_meta(&key(project), &text).await
}

impl Wave {
    /// A wave that begins now, with `finds` and `plans` as the clusters for its first documents.
    pub(super) fn new(version: u32, most: u32, (finds, plans): (&str, &str), now: i64) -> Self {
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
    pub(super) fn holds(&self) -> bool {
        !(self.there || self.free || self.lost)
    }

    /// Whether nothing is left to do for now.
    pub(super) fn rests(&self, brief: &Brief) -> bool {
        let answered = |a: &Asked| a.answer.is_some() || a.card.is_some();
        let followed = self.due.is_empty() && self.late.is_empty() && self.plan == Job::default();
        let over = self.lost || self.there && followed && self.is_cut();
        let docs = |d: &Doc| !matches!(d.state, State::Open | State::Written) && d.leads.is_empty();
        over && self.version == brief.version && self.docs.iter().all(docs) && self.asked.iter().all(answered)
    }

    pub(super) fn count(&self, states: &[State]) -> usize {
        self.docs.iter().filter(|d| states.contains(&d.state)).count()
    }

    /// The time since the last look counts, unless no model could be used.
    pub(super) fn tick(&mut self, now: i64, can_work: bool) {
        if can_work && self.holds() {
            self.worked = self.worked.saturating_add(now.saturating_sub(self.seen).clamp(0, STEP_MS));
        }
        self.seen = now;
    }

    /// `task` ended without what it was for.
    pub(super) fn ended_without(&mut self, task: &str, reason: &str) {
        let reason: String = reason.trim().chars().take(LINE_CHARS).collect();
        if let Some(doc) = self.written_by(task) {
            doc.ended_without(reason);
        } else if self.plan.task.as_deref() == Some(task) {
            (self.plan.task, self.plan.why, self.plan.asks) = (None, reason, Vec::new());
            self.plan.tries += 1;
        }
    }

    /// The document or the part of the plan that `task` writes.
    pub(super) fn written_by(&mut self, task: &str) -> Option<&mut Doc> {
        let parts = self.parts.iter_mut().map(|p| &mut p.doc);
        self.docs.iter_mut().chain(parts).find(|d| d.task.as_deref() == Some(task))
    }

    /// The questions that documents left open become documents of their own.
    pub(super) fn take_leads(&mut self) {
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
    pub(super) fn take_open(&mut self, open: Vec<String>, cluster: &str) -> usize {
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
    pub(super) fn look_into(&mut self, question: String, from: String, depth: u32, cluster: String) {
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
    pub(super) fn owner(&self) -> impl Iterator<Item = String> + '_ {
        self.asked.iter().map(Asked::holds)
    }

    /// The documents that are written, and all that are to be.
    pub(super) fn documents(&self) -> (usize, usize) {
        let mine = self.docs.len() - self.count(&[State::Out, State::Without]);
        (self.count(&[State::Written, State::There]) + self.theirs_there, mine + self.theirs)
    }

    /// Whether one plan is being made of the documents.
    pub(super) fn is_joined(&self) -> bool {
        let written = self.count(&[State::Open, State::Written]) == 0;
        self.plan.task.is_some() || self.parted && written || self.by_hand && self.theirs_there == self.theirs
    }

    /// How it stands, in one line.
    pub(super) fn line(&self) -> String {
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
