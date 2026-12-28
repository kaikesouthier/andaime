//! The first look: how the owner's brief becomes the project's outcomes, and how the list follows
//! when the owner says something new.
//!
//! The prover adds a task for it like any other ([`TaskRow::writes_list`]): an agent reads the
//! brief and writes the list as files in a folder of its own. At `finish` code checks it
//! ([`list`]), the auditor compares it with the brief, and it is kept: from then on the prover works
//! through it. Nothing waits for the owner, who sees what was understood and answers what the brief
//! left open when they like. The same way is gone again when the owner replaces the brief or answers
//! a question otherwise than was taken for granted: then only what rests on that may change.
//!
//! All of it is kept with the project ([`Look`]), so a restart in the middle goes on where it was.

mod list;
mod passages;
mod told;

use super::round::Prover;
use super::script;
use super::write::{HandIn, Reading as Read, Stop, end_without, give_up, read_by_auditor, staffed, why};
use super::{Standing, standing, wave};
use crate::brief::{self, Brief};
use crate::git::MAIN;
use crate::run::desk::{Action, CardOption};
use crate::run::host::WorkerLink;
use crate::run::tools::{Committed, commit_work};
use crate::run::{Caller, RunCtx, RunEvent};
use andaime_store::{
    CardKind, CardRow, CardState, FOR_OUTCOMES, Level, Matter, NewCard, NewEvent, NewTask, OutcomeData, OutcomeRow,
    OutcomeState, OutcomeStep, Store, StoreError, TaskData, TaskRow, TaskState, now_ms,
};
use list::{Aside, Item, List, Now, Question, words};
use passages::Passages;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use told::Again;

/// So many tasks that brought no list, and the owner is asked.
const TRIES: usize = 3;
/// So many times the auditor may send a list back. Then the best one is kept, and the owner reads
/// what is still open.
const REVIEWS: usize = 3;
/// Why outcomes wait that the owner wants to see before they are worked on.
pub(super) const WAITS_FOR_YES: &str = "it waits until you say yes to the list";
/// Why an outcome waits that only a person can judge.
pub(super) const WAITS_FOR_EYES: &str = "you look at it when there is something to see";

/// What was made of the brief is read and written by one at a time.
static LOOK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What was made of a project's brief.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Look {
    /// The version of the brief the list follows. 0: there is no list yet.
    read: u32,
    /// The passages of that brief, and what became of each.
    lines: Vec<Line>,
    questions: Vec<Asked>,
    reading: Option<Reading>,
    keeping: Option<Keeping>,
    /// What the auditor still missed in the list that holds.
    missed: Vec<String>,
    /// Nobody could make a list, and the owner was asked.
    stuck: bool,
    /// Whether the owner said yes to the whole list. `None`: nothing waits for that.
    agreed: Option<bool>,
    /// How often the owner was shown the list: at first, and when its first outcome works.
    shown: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Line {
    text: String,
    /// The outcomes that come from it.
    by: Vec<String>,
    /// Why it leads to none.
    why: String,
    /// The questions it leaves open.
    asks: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Asked {
    question: Question,
    /// The option the owner took.
    answer: Option<usize>,
    /// The list follows that answer.
    followed: bool,
    card: Option<i64>,
}

impl Asked {
    /// The question with what holds now.
    fn holds(&self) -> String {
        let label = self.question.options.get(self.answer.unwrap_or(0)).map_or("", |o| o.label.as_str());
        self.question.with(label, self.answer.is_some())
    }
}

/// The list is being made, or changed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Reading {
    /// The version of the brief that is read.
    version: u32,
    since: i64,
    /// The questions whose answers it follows.
    answers: Vec<String>,
    reviews: usize,
    /// The best list so far, and what the auditor missed in it.
    best: Option<(List, Vec<String>)>,
}

/// A list that takes the place of the one before. It is written down first: a restart in the middle
/// goes on with it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Keeping {
    list: List,
    missed: Vec<String>,
    version: u32,
    answers: Vec<String>,
}

/// What the owner says about what was made of their brief.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum Say {
    /// Yes to the whole list.
    Agree,
    /// Only the first outcome, until they say yes.
    Hold,
    /// Read the brief again after nobody could make a list from it.
    Again,
    /// Leave it at that.
    Leave,
    /// The answer to a question the brief left open.
    Answer { asks: String, option: usize },
    /// The answer to a question the plan of the whole project leaves to them ([`wave`]).
    Plan { asks: String, option: usize },
}

impl Say {
    /// What a click does, for the panel.
    pub(crate) fn does(&self) -> String {
        match self {
            Self::Agree => "Works on the whole list".into(),
            Self::Hold => "Works on the first goal only".into(),
            Self::Again => "Has the brief read again".into(),
            Self::Leave => "Leaves it as it is".into(),
            Self::Answer { option: 0, .. } | Self::Plan { option: 0, .. } => "Keeps what was taken for granted".into(),
            Self::Plan { .. } => "Has the plan changed to it".into(),
            Self::Answer { .. } => "Changes the goals that depend on it".into(),
        }
    }
}

fn key(project: &str) -> String {
    format!("first-look.{project}")
}

async fn load(store: &Store, project: &str) -> Result<Look, StoreError> {
    let Some(text) = store.meta(&key(project)).await? else { return Ok(Look::default()) };
    serde_json::from_str(&text).map_err(|_| StoreError::Encode("what was made of the brief"))
}

async fn save(store: &Store, project: &str, look: &Look) -> Result<(), StoreError> {
    let text = serde_json::to_string(look).map_err(|_| StoreError::Encode("what was made of the brief"))?;
    store.set_meta(&key(project), &text).await
}

/// The outcomes of the project that count, in order.
async fn rows(store: &Store, project: &str) -> Result<Vec<OutcomeRow>, StoreError> {
    let mut rows = store.outcomes(project).await?;
    rows.retain(|o| o.state != OutcomeState::Retired);
    rows.sort_by(|a, b| (a.rank, &a.id).cmp(&(b.rank, &b.id)));
    Ok(rows)
}

impl Look {
    /// Whether the list does not follow what the owner said last.
    fn due(&self, brief: &Brief) -> bool {
        self.read != brief.version || self.questions.iter().any(|q| q.answer.is_some() && !q.followed)
    }

    /// The questions the owner has not answered.
    fn open(&self) -> impl Iterator<Item = &Asked> {
        self.questions.iter().filter(|q| q.answer.is_none())
    }

    /// The list that holds with the numbers of `passages`, what of it may change for the new brief
    /// and `answers`, and what its writer is told about that. `None`: there is no list yet.
    fn again(&self, rows: &[OutcomeRow], passages: &Passages, answers: &[String]) -> Option<(List, Now, Again)> {
        if self.read == 0 {
            return None;
        }
        let mut at: HashMap<&str, VecDeque<usize>> = HashMap::new();
        for (n, text) in passages.list.iter().enumerate() {
            at.entry(text).or_default().push_back(n + 1);
        }
        let counts = |id: &String| rows.iter().any(|r| r.id == *id);
        let mut list = List::default();
        let mut from: HashMap<&str, BTreeSet<usize>> = HashMap::new();
        let mut asked: HashMap<&str, BTreeSet<usize>> = HashMap::new();
        let mut same = BTreeSet::new();
        let (mut again, mut now) = (Again::default(), Now::default());
        for line in &self.lines {
            let by: Vec<String> = line.by.iter().filter(|id| counts(id)).cloned().collect();
            let Some(n) = at.get_mut(line.text.as_str()).and_then(VecDeque::pop_front) else {
                now.touched.extend(by.iter().cloned());
                again.gone.push((line.text.clone(), by));
                continue;
            };
            same.insert(n);
            for id in &line.by {
                from.entry(id).or_default().insert(n);
            }
            for asks in &line.asks {
                asked.entry(asks).or_default().insert(n);
            }
            if !line.why.is_empty() {
                match list.aside.iter_mut().find(|a| a.why == line.why) {
                    Some(aside) => drop(aside.lines.insert(n)),
                    None => list.aside.push(Aside { lines: [n].into(), why: line.why.clone() }),
                }
            }
        }
        for row in rows {
            let from = from.remove(row.id.as_str()).unwrap_or_default();
            list.items.push(Item { id: row.id.clone(), rank: row.rank, data: row.data.clone(), from });
            now.outcomes.insert(row.id.clone(), row.data.clone());
        }
        for q in &self.questions {
            if q.answer.is_none() {
                let lines = asked.remove(q.question.asks.as_str()).unwrap_or_default();
                let outcomes = q.question.outcomes.iter().filter(|id| counts(id)).cloned().collect();
                list.questions.push(Question { lines, outcomes, ..q.question.clone() });
                continue;
            }
            now.decided.push(q.question.asks.clone());
            if answers.contains(&q.question.asks) {
                now.touched.extend(q.question.outcomes.iter().cloned());
                again.answers.push((q.holds(), q.question.outcomes.clone()));
            } else {
                again.decided.push(q.holds());
            }
        }
        now.fresh = (1..=passages.list.len()).filter(|n| !same.contains(n)).collect();
        again.fresh.clone_from(&now.fresh);
        let named: BTreeSet<usize> = list
            .items
            .iter()
            .flat_map(|i| &i.from)
            .chain(list.aside.iter().flat_map(|a| &a.lines))
            .chain(list.questions.iter().flat_map(|q| &q.lines))
            .copied()
            .collect();
        now.settled = same.difference(&named).copied().collect();
        now.files = list.files();
        again.had.clone_from(&now.outcomes);
        Some((list, now, again))
    }

    /// What became of every passage in `list`.
    fn lines_of(passages: &Passages, list: &List) -> Vec<Line> {
        let line = |(n, text): (usize, &String)| {
            let n = n + 1;
            Line {
                text: text.clone(),
                by: list.items.iter().filter(|i| i.from.contains(&n)).map(|i| i.id.clone()).collect(),
                why: list.aside.iter().find(|a| a.lines.contains(&n)).map_or_else(String::new, |a| a.why.clone()),
                asks: list.questions.iter().filter(|q| q.lines.contains(&n)).map(|q| q.asks.clone()).collect(),
            }
        };
        passages.list.iter().enumerate().map(line).collect()
    }
}

impl Prover {
    /// Sees to the list of outcomes: has it made from the brief when there is none, and changed when
    /// the owner said something new. A project without a brief has none of this.
    pub(super) async fn read_brief(&self) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let (store, project) = (&ctx.store, &ctx.settings.project);
        let Some(brief) = brief::of(store, project).await? else { return Ok(()) };
        let _one = LOOK.lock().await;
        let mut look = load(store, project).await?;
        if look.keeping.is_some() {
            replace(ctx, &brief, &mut look).await?;
        }
        let rows = rows(store, project).await?;
        if look.read == 0 && look.reading.is_none() && !rows.is_empty() {
            // The owner made the list by hand. Only what they change in the brief from now on is new.
            look.read = brief.version;
            look.lines = Look::lines_of(&Passages::of(&brief.text), &List::default());
            return save(store, project, &look).await;
        }
        self.ask_owner(&mut look, &rows).await?;
        let due = look.due(&brief);
        for task in store.open_tasks(ctx.run_id).await?.iter().filter(|t| t.writes_list()) {
            let stale = !due || look.reading.as_ref().is_none_or(|r| r.version != brief.version);
            if task.state != TaskState::Paused && !stale {
                return Ok(());
            }
            let reason = if stale { "the owner changed the brief meanwhile".to_owned() } else { why(task) };
            give_up(ctx, task, &reason).await?;
        }
        if !due || (look.stuck && look.reading.as_ref().is_some_and(|r| r.version == brief.version)) {
            return Ok(());
        }
        let answers = || look.questions.iter().filter(|q| q.answer.is_some() && !q.followed);
        let answers: Vec<String> = answers().map(|q| q.question.asks.clone()).collect();
        let reading = match look.reading.take().filter(|r| r.version == brief.version) {
            Some(reading) => reading,
            None => Reading { version: brief.version, since: now_ms(), answers, ..Reading::default() },
        };
        look.stuck = false;
        let since = reading.since;
        look.reading = Some(reading);
        save(store, project, &look).await?;
        let mut ended = store.tasks(ctx.run_id).await?;
        ended.retain(|t| t.writes_list() && !t.state.is_open() && t.updated_at >= since);
        if ended.len() < TRIES {
            return self.add_reader(look.read > 0).await;
        }
        if keep_best(&mut look) {
            save(store, project, &look).await?;
            return replace(ctx, &brief, &mut look).await;
        }
        self.no_list(&mut look, &ended).await
    }

    /// Adds the task that makes or changes the list.
    async fn add_reader(&self, again: bool) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let Some(cluster) = staffed(ctx) else { return Ok(()) };
        let title = match again {
            false => "Read the brief and list what the product must do",
            true => "Bring the list of what the product must do up to the brief",
        };
        let task = NewTask {
            key: "list".into(),
            cluster,
            title: title.into(),
            kind: "research".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData {
                files: vec![format!("{}/**", list::FOLDER)],
                created_by: FOR_OUTCOMES.into(),
                ..TaskData::default()
            },
        };
        super::add_task(ctx, task).await.map(drop)
    }

    /// Asks the owner once whether the brief is read again after nobody made a list from it.
    async fn no_list(&self, look: &mut Look, ended: &[TaskRow]) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        look.stuck = true;
        save(&ctx.store, &ctx.settings.project, look).await?;
        let reasons: Vec<String> = ended.iter().map(|t| format!("- {}: {}", t.id, why(t))).collect();
        let options = [
            option("a", "Try again", "The brief is read again from the start", true, Say::Again),
            option("b", "Leave it", "Nothing happens until you change the brief", false, Say::Leave),
        ];
        let title = "Your brief did not become a list of goals. Try again?";
        card(ctx, title, "Three agents tried. A clearer brief helps most.", &options, reasons.join("\n"), "").await?;
        self.tell(Level::Warn, "", "Nobody could make a list from the brief".into(), reasons.join("\n")).await;
        Ok(())
    }

    /// Puts before the owner what they have not seen: what was understood, and what is open.
    async fn ask_owner(&self, look: &mut Look, rows: &[OutcomeRow]) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let (store, project) = (&ctx.store, &ctx.settings.project);
        if look.read == 0 || look.questions.is_empty() && look.shown > 1 {
            return Ok(());
        }
        let before = look.clone();
        let open: Vec<i64> = store.open_cards(ctx.run_id).await?.into_iter().map(|c| c.id).collect();
        for asked in look.questions.iter_mut().filter(|q| q.answer.is_none()) {
            if let Some(id) = asked.card {
                // Answered: what follows from it is on its way.
                let there = |c: CardRow| c.run_id == ctx.run_id && c.state == CardState::Answered;
                if open.contains(&id) || store.card(id).await?.is_some_and(there) {
                    continue;
                }
            }
            let q = &asked.question;
            let options = q.options.iter().zip(["a", "b", "c"]).enumerate().map(|(n, (o, key))| {
                let say = Say::Answer { asks: q.asks.clone(), option: n };
                option(key, &o.label, &o.means, n == 0, say)
            });
            let options: Vec<CardOption> = options.collect();
            let touches: Vec<&str> =
                rows.iter().filter(|r| q.outcomes.contains(&r.id)).map(|r| r.data.says.as_str()).collect();
            let default = q.options.first().map_or("", |o| o.label.as_str());
            let line = format!("Your brief leaves it open. Until you answer: {default}");
            asked.card = Some(card(ctx, &q.asks, &line, &options, String::new(), &touches.join("; ")).await?);
        }
        let first_works = match rows.iter().find(|r| !r.data.is_approval()) {
            Some(first) => {
                let last = store.last_proof_runs(project).await?;
                standing(first, last.get(&first.id)) == Standing::Works
            }
            None => false,
        };
        let again = look.shown == 1 && look.agreed == Some(false) && first_works;
        if look.shown == 0 || again {
            self.show_list(look, rows, again).await?;
            look.shown += 1;
        }
        if *look != before {
            save(store, project, look).await?;
        }
        Ok(())
    }

    /// The card with what was understood of the brief.
    async fn show_list(&self, look: &Look, rows: &[OutcomeRow], again: bool) -> Result<(), StoreError> {
        let lines: Vec<String> =
            rows.iter().enumerate().map(|(n, row)| format!("{}. {}", n + 1, row.data.says)).collect();
        let mut details = lines.join("\n");
        if !look.missed.is_empty() {
            details += &format!("\n\nThe one who checked the list still misses:\n- {}", look.missed.join("\n- "));
        }
        let waits = look.agreed == Some(false);
        let title = if again { "The first goal works. Build the rest?" } else { "Is this what you want built?" };
        let (line, yes, no) = match waits {
            true => (
                "Only the first is worked on until you say yes.",
                "The others are worked on too, in this order",
                "Only the first is worked on. Change the list, then say yes",
            ),
            false => (
                "Work on it has begun. You can change the list at any time.",
                "Work goes on in this order",
                "Only the first is worked on until you say yes",
            ),
        };
        let line = format!("{} from your brief. {line}", goals(rows.len()));
        let options =
            [option("a", "Yes, build it", yes, true, Say::Agree), option("b", "Not yet", no, false, Say::Hold)];
        card(&self.ctx, title, &line, &options, details, "").await.map(drop)
    }
}

fn goals(n: usize) -> String {
    if n == 1 { "1 goal".to_owned() } else { format!("{n} goals") }
}

pub(super) fn option(key: &str, label: &str, consequence: &str, recommended: bool, say: Say) -> CardOption {
    CardOption {
        key: key.into(),
        label: label.into(),
        consequence: consequence.into(),
        recommended,
        action: Action::Brief { say },
    }
}

/// Puts a decision on the owner's desk, once: one that is there already is found by its title.
pub(super) async fn card(
    ctx: &RunCtx,
    title: &str,
    line: &str,
    options: &[CardOption],
    details: String,
    waiting: &str,
) -> Result<i64, StoreError> {
    if let Some(there) = ctx.store.open_cards(ctx.run_id).await?.into_iter().find(|c| c.title == title) {
        return Ok(there.id);
    }
    let card = NewCard {
        run_id: ctx.run_id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "rules".into(),
        title: title.to_owned(),
        line: line.to_owned(),
        options: serde_json::to_value(options).map_err(|_| StoreError::Encode("a card's options"))?,
        details,
        waiting: waiting.to_owned(),
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let id = ctx.store.add_card(card).await?;
    ctx.emit(RunEvent::Desk);
    Ok(id)
}

/// Makes the best list of the reading the one to keep, if there is one.
fn keep_best(look: &mut Look) -> bool {
    let Some(reading) = &look.reading else { return false };
    let Some((list, missed)) = reading.best.clone() else { return false };
    let (version, answers) = (reading.version, reading.answers.clone());
    look.keeping = Some(Keeping { list, missed, version, answers });
    true
}

/// Puts the list in [`Look::keeping`] in the place of the one before. Doing it twice changes
/// nothing more.
async fn replace(ctx: &RunCtx, brief: &Brief, look: &mut Look) -> Result<(), StoreError> {
    let Some(new) = look.keeping.clone() else { return Ok(()) };
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let first_time = look.read == 0;
    if first_time && brief.show_first && look.agreed.is_none() {
        look.agreed = Some(false);
    }
    let before = store.outcomes(project).await?;
    let mut questions: Vec<Asked> = look.questions.iter().filter(|q| q.answer.is_some()).cloned().collect();
    for asked in &mut questions {
        asked.followed |= new.answers.contains(&asked.question.asks);
    }
    for question in &new.list.questions {
        let old = look.open().find(|q| q.question.asks == question.asks);
        questions.push(Asked { question: question.clone(), card: old.and_then(|q| q.card), ..Asked::default() });
    }
    for old in look.open().filter(|old| !new.list.questions.iter().any(|q| q.asks == old.question.asks)) {
        if let Some(card) = old.card {
            store.close_card(card, "the brief answers it now").await?;
            ctx.emit(RunEvent::Desk);
        }
    }
    let (mut added, mut changed, mut gone) = (0, 0, Vec::new());
    for (n, item) in new.list.items.iter().enumerate() {
        let old = before.iter().find(|row| row.id == item.id);
        let (data, other) = merged(item, old, &questions);
        let new_words = old.is_none_or(|old| words(&old.data) != words(&data));
        store.put_outcome(project, &item.id, item.rank, data).await?;
        if other {
            store.drop_proof(project, &item.id, FOR_OUTCOMES).await?;
        }
        // One that was for the owner's eyes and that the machine can try by now begins like a new one.
        let was = old.map(|old| match old.state {
            OutcomeState::Waits if old.why == WAITS_FOR_EYES && !item.data.is_approval() => OutcomeState::Retired,
            state => state,
        });
        let state = match was {
            None | Some(OutcomeState::Retired) if item.data.is_approval() => {
                Some((OutcomeState::Waits, WAITS_FOR_EYES))
            }
            None | Some(OutcomeState::Retired) if n > 0 && look.agreed == Some(false) => {
                Some((OutcomeState::Waits, WAITS_FOR_YES))
            }
            Some(OutcomeState::Retired) => Some((OutcomeState::Active, "")),
            Some(OutcomeState::Stuck) if new_words => Some((OutcomeState::Active, "")),
            _ => None,
        };
        if let Some((state, why)) = state {
            store.set_outcome_state(project, &item.id, state, why).await?;
        }
        added += usize::from(old.is_none_or(|old| old.state == OutcomeState::Retired));
        changed += usize::from(old.is_some_and(|old| old.state != OutcomeState::Retired) && new_words);
    }
    let kept = |id: &str| new.list.items.iter().any(|i| i.id == id);
    for row in before.iter().filter(|row| row.state != OutcomeState::Retired && !kept(&row.id)) {
        let why = new.list.why_gone(&row.id).unwrap_or("the brief does not ask for it");
        store.set_outcome_state(project, &row.id, OutcomeState::Retired, why).await?;
        gone.push(format!("Gone: {}: {} ({why})", row.id, row.data.says));
    }
    // A brief that was replaced once more since is read again: its passages are not these.
    if new.version == brief.version {
        look.lines = Look::lines_of(&Passages::of(&brief.text), &new.list);
    }
    look.read = new.version;
    (look.questions, look.missed) = (questions, new.missed);
    (look.reading, look.keeping, look.stuck) = (None, None, false);
    save(store, project, look).await?;
    let (open, left) = (look.open().count(), gone.len());
    let title = match first_time {
        true => format!("The brief is read: {}, {open} open questions", goals(new.list.items.len())),
        false => format!("The list follows the brief again: {added} new, {changed} changed, {left} gone"),
    };
    let mut detail = gone;
    detail.extend(new.list.items.iter().map(|i| format!("{}: {}", i.id, i.data.says)));
    let (level, subject) = (Level::Info, String::new());
    store
        .add_event(NewEvent { level, kind: "outcome", subject, title, detail: detail.join("\n"), link: "overview" })
        .await?;
    tracing::info!(project, version = look.read, added, changed, gone = left, open, "the outcomes follow the brief");
    ctx.emit(RunEvent::Run);
    Ok(())
}

/// The words of `item` with what the project knows about `old`, and whether its steps are others.
fn merged(item: &Item, old: Option<&OutcomeRow>, questions: &[Asked]) -> (OutcomeData, bool) {
    let mut data = item.data.clone();
    let mut other = false;
    if let Some(old) = old {
        data.answer.clone_from(&old.data.answer);
        other = !old.data.steps.iter().map(OutcomeStep::asks).eq(data.steps.iter().map(OutcomeStep::asks));
        if !other {
            data.steps.clone_from(&old.data.steps);
        }
    }
    data.assumed = questions.iter().filter(|q| q.question.outcomes.contains(&item.id)).map(Asked::holds).collect();
    (data, other)
}

/// What the agent of a list task works from.
struct Desk {
    brief: Brief,
    passages: Passages,
    look: Look,
    /// The list that holds, for one that is changed.
    held: Option<(List, Now, Again)>,
}

impl Desk {
    async fn of(ctx: &RunCtx) -> Result<Option<Self>, StoreError> {
        let (store, project) = (&ctx.store, &ctx.settings.project);
        let Some(brief) = brief::of(store, project).await? else { return Ok(None) };
        let look = load(store, project).await?;
        let passages = Passages::of(&brief.text);
        let answers = look.reading.as_ref().map(|r| r.answers.clone()).unwrap_or_default();
        let held = look.again(&rows(store, project).await?, &passages, &answers);
        Ok(Some(Self { brief, passages, look, held }))
    }

    fn best(&self) -> Option<&(List, Vec<String>)> {
        self.look.reading.as_ref().and_then(|r| r.best.as_ref())
    }

    /// The numbered brief in as many files as commands are needed to lay them down.
    fn parts(&self) -> Vec<(String, String)> {
        script::split("given/brief.md", &self.passages.numbered)
    }
}

/// What the packet of the agent that makes the list says.
///
/// # Errors
/// The store failed.
pub(super) async fn tell(ctx: &RunCtx) -> Result<Option<String>, StoreError> {
    let Some(desk) = Desk::of(ctx).await? else { return Ok(None) };
    let files: Vec<String> = desk.parts().into_iter().map(|(name, _)| name).collect();
    let again = desk.held.as_ref().map(|(_, _, again)| again);
    let missed = desk.best().map(|(_, missed)| missed.as_slice()).unwrap_or_default();
    let stands = brief::of(&ctx.store, &ctx.settings.project).await?.is_some_and(|brief| brief.stands);
    let ground = match (stands, bare(ctx).await) {
        (true, _) => told::Ground::Stands,
        (false, true) => told::Ground::Bare,
        (false, false) => told::Ground::Begun,
    };
    let mut packet = told::for_writer(&desk.passages.numbered, &files, ground, again, missed);
    if !super::machines(ctx).is_empty() {
        packet.push_str(told::REAL_SERVERS);
    }
    Ok(Some(packet))
}

/// The commands that lay into its checkout what it starts from.
///
/// # Errors
/// The store failed.
pub(super) async fn lay(ctx: &RunCtx) -> Result<Vec<String>, StoreError> {
    let Some(desk) = Desk::of(ctx).await? else { return Ok(Vec::new()) };
    let list = desk.best().map(|(list, _)| list).or(desk.held.as_ref().map(|(list, ..)| list));
    let mut files = list.map(List::files).unwrap_or_default();
    let mut commands = Vec::new();
    for (n, (name, text)) in desk.parts().into_iter().enumerate() {
        if n == 0 {
            files.insert(name, text);
            commands.push(script::lay(list::FOLDER, &std::mem::take(&mut files)));
        } else {
            commands.push(script::lay_over(list::FOLDER, &BTreeMap::from([(name, text)])));
        }
    }
    Ok(commands)
}

/// Whether nothing was made of the brief of `project` yet, and nobody made its list by hand.
///
/// # Errors
/// The store failed.
pub(super) async fn is_new(store: &Store, project: &str) -> Result<bool, StoreError> {
    Ok(load(store, project).await?.read == 0 && rows(store, project).await?.is_empty())
}

/// What the brief left open, each question with what holds.
///
/// # Errors
/// The store failed.
pub(super) async fn asked(store: &Store, project: &str) -> Result<Vec<String>, StoreError> {
    Ok(load(store, project).await?.questions.iter().map(Asked::holds).collect())
}

/// Whether the project's main holds nothing but what its owner put there, and documents.
pub(super) async fn bare(ctx: &RunCtx) -> bool {
    let project = &ctx.settings.project;
    let Ok(Some(main)) = ctx.repos.rev(project, MAIN).await else { return true };
    let known = |name: &String| [brief::FILE, "docs"].contains(&name.as_str());
    ctx.repos.top(project, &main).await.is_ok_and(|names| names.iter().all(known))
}

/// Sees to `finish` of the task that makes the list. `blocked`: its agent's reason why it cannot.
///
/// # Errors
/// The store failed.
pub(super) async fn hand_in(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    blocked: Option<&str>,
) -> Result<HandIn, StoreError> {
    if let Some(reason) = blocked {
        return end_without(ctx, caller, task, reason).await;
    }
    match hand_in_list(link, ctx, (caller, exec_id), task).await {
        Ok(done) => Ok(done),
        Err(Stop::Tell(why)) => Ok(HandIn::Refused(why)),
        Err(Stop::Store(error)) => Err(error),
    }
}

async fn hand_in_list(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
) -> Result<HandIn, Stop> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let kept = || Ok(HandIn::Kept("Finished: the list is kept, and the work on it begins.".into()));
    let Some(desk) = Desk::of(ctx).await? else {
        return Err(Stop::Tell("the project has no brief any more: call `finish` with `blocked`".into()));
    };
    if !desk.look.due(&desk.brief) {
        return kept(); // the controller stopped between keeping it and saying so
    }
    let version = desk.brief.version;
    if desk.look.reading.as_ref().is_none_or(|r| r.version != version) {
        return Ok(end_without(ctx, caller, task, "the owner changed the brief meanwhile").await?);
    }
    let done = commit_work(link.as_ref(), ctx, caller, exec_id, task, "").await.map_err(Stop::Tell)?;
    let Committed { sha: commit, worker, .. } = done;
    let read = ctx.repos.files(project, &commit, list::FOLDER, list::MAX_BYTES).await;
    let mut files = read.map_err(|e| Stop::Tell(format!("your folder could not be read: {e}")))?;
    files.retain(|name, _| !name.starts_with("given/"));
    let tell = |wrong: Vec<String>| {
        let lines: Vec<String> = wrong.iter().map(|w| format!("- {w}")).collect();
        Stop::Tell(format!(
            "the list in `{}/` is not right yet:\n{}\nMend all of it, then finish again.",
            list::FOLDER,
            lines.join("\n")
        ))
    };
    let list = List::read(&files).map_err(tell)?;
    let faults = list.faults(&desk.passages, desk.held.as_ref().map(|(_, now, _)| now));
    if !faults.is_empty() {
        return Err(tell(faults));
    }
    let again = desk.held.as_ref().map(|(_, _, again)| again);
    let reading = Read {
        what: "the list of what the product must do".to_owned(),
        asked: told::for_reviewer(&desk.passages.numbered, &list, again),
        worker,
        files: None,
        web: false,
        commit: None,
    };
    let answer = read_by_auditor(link, ctx, (caller, exec_id), task, reading).await?;

    let _one = LOOK.lock().await;
    let mut look = load(store, project).await?;
    let current = brief::of(store, project).await?.unwrap_or_default();
    let Some(reading) = look.reading.as_mut().filter(|r| r.version == version && current.version == version) else {
        return Ok(end_without(ctx, caller, task, "the owner changed the brief meanwhile").await?);
    };
    let missed = answer.err().unwrap_or_default();
    let approved = missed.is_empty();
    reading.reviews += 1;
    if reading.best.as_ref().is_none_or(|(_, best)| missed.len() <= best.len()) {
        reading.best = Some((list, missed.clone()));
    }
    if !approved && reading.reviews < REVIEWS {
        save(store, project, &look).await?;
        return Err(Stop::Tell(format!(
            "another agent compared the list with the brief and sends it back:\n- {}\nMend that, then finish again.",
            missed.join("\n- ")
        )));
    }
    keep_best(&mut look);
    save(store, project, &look).await?;
    replace(ctx, &current, &mut look).await?;
    kept()
}

/// Does what the owner said about what was made of their brief.
///
/// # Errors
/// The store failed.
pub(crate) async fn said(ctx: &RunCtx, say: &Say) -> Result<(), StoreError> {
    if let Say::Plan { asks, option } = say {
        return wave::said(ctx, asks, *option).await;
    }
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let _one = LOOK.lock().await;
    let mut look = load(store, project).await?;
    match say {
        Say::Leave | Say::Plan { .. } => return Ok(()),
        Say::Again => {
            look.stuck = false;
            look.reading = None;
        }
        Say::Agree => {
            look.agreed = look.agreed.map(|_| true);
            for row in rows(store, project).await? {
                if row.state == OutcomeState::Waits && row.why == WAITS_FOR_YES {
                    store.set_outcome_state(project, &row.id, OutcomeState::Active, "").await?;
                }
            }
        }
        Say::Hold => {
            look.agreed = Some(false);
            for row in rows(store, project).await?.iter().skip(1) {
                if row.state == OutcomeState::Active && row.best == 0 {
                    store.set_outcome_state(project, &row.id, OutcomeState::Waits, WAITS_FOR_YES).await?;
                }
            }
        }
        Say::Answer { asks, option } => {
            let Some(asked) = look.questions.iter_mut().find(|q| q.question.asks == *asks) else { return Ok(()) };
            if *option >= asked.question.options.len() {
                return Ok(());
            }
            asked.answer = Some(*option);
            // What was taken for granted holds: the list says it already.
            asked.followed = *option == 0;
            if asked.followed {
                let (asked, holds) = (asked.clone(), asked.holds());
                for mut row in rows(store, project).await? {
                    if asked.question.outcomes.contains(&row.id) {
                        row.data.assumed.retain(|a| !a.starts_with(asks.as_str()));
                        row.data.assumed.push(holds.clone());
                        store.put_outcome(project, &row.id, row.rank, row.data).await?;
                    }
                }
            }
        }
    }
    save(store, project, &look).await?;
    ctx.emit(RunEvent::Run);
    Ok(())
}

/// What is being made of the brief, for the Overview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// `reading` for the first time, `again` because the owner said something new, or `stuck`.
    pub state: &'static str,
    pub since: i64,
    /// The task whose agent reads it.
    pub task: Option<String>,
}

/// Whether the outcomes do not follow the owner's brief yet.
///
/// # Errors
/// The store failed.
pub(super) async fn pending(store: &Store, project: &str) -> Result<bool, StoreError> {
    let Some(brief) = brief::of(store, project).await? else { return Ok(false) };
    let look = load(store, project).await?;
    // A list the owner made by hand is taken as it is.
    let by_hand = look.read == 0 && look.reading.is_none() && !rows(store, project).await?.is_empty();
    Ok(look.due(&brief) && !by_hand)
}

/// What is being made of the brief of `project` now. `None`: nothing, or it has none.
///
/// # Errors
/// The store failed.
pub async fn shown(store: &Store, project: &str, run_id: i64) -> Result<Option<Shown>, StoreError> {
    if !pending(store, project).await? {
        return Ok(None);
    }
    let look = load(store, project).await?;
    let state = match (look.stuck, look.read) {
        (true, _) => "stuck",
        (_, 0) => "reading",
        _ => "again",
    };
    let task = store.open_tasks(run_id).await?.into_iter().find(TaskRow::writes_list).map(|t| t.id);
    Ok(Some(Shown { state, since: look.reading.map_or(0, |r| r.since), task }))
}

#[cfg(test)]
#[path = "look_tests.rs"]
mod tests;
