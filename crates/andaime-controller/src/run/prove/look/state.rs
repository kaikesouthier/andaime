//! What was made of a project's brief, as it is kept with the project.

use super::list::{Aside, Item, List, Now, Question};
use super::passages::Passages;
use super::told::Again;
use crate::brief::Brief;
use andaime_store::{OutcomeRow, OutcomeState, Store, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, VecDeque};

/// What was made of a project's brief.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Look {
    /// The version of the brief the list follows. 0: there is no list yet.
    pub(super) read: u32,
    /// The passages of that brief, and what became of each.
    pub(super) lines: Vec<Line>,
    pub(super) questions: Vec<Asked>,
    pub(super) reading: Option<Reading>,
    pub(super) keeping: Option<Keeping>,
    /// What the auditor still missed in the list that holds.
    pub(super) missed: Vec<String>,
    /// Nobody could make a list, and the owner was asked.
    pub(super) stuck: bool,
    /// Whether the owner said yes to the whole list. `None`: nothing waits for that.
    pub(super) agreed: Option<bool>,
    /// How often the owner was shown the list: at first, and when its first outcome works.
    pub(super) shown: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Line {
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
pub(super) struct Asked {
    pub(super) question: Question,
    /// The option the owner took.
    pub(super) answer: Option<usize>,
    /// The list follows that answer.
    pub(super) followed: bool,
    pub(super) card: Option<i64>,
}

impl Asked {
    /// The question with what holds now.
    pub(super) fn holds(&self) -> String {
        let label = self.question.options.get(self.answer.unwrap_or(0)).map_or("", |o| o.label.as_str());
        self.question.with(label, self.answer.is_some())
    }
}

/// The list is being made, or changed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Reading {
    /// The version of the brief that is read.
    pub(super) version: u32,
    pub(super) since: i64,
    /// The questions whose answers it follows.
    pub(super) answers: Vec<String>,
    pub(super) reviews: usize,
    /// The best list so far, and what the auditor missed in it.
    pub(super) best: Option<(List, Vec<String>)>,
}

/// A list that takes the place of the one before. It is written down first: a restart in the middle
/// goes on with it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Keeping {
    pub(super) list: List,
    pub(super) missed: Vec<String>,
    pub(super) version: u32,
    pub(super) answers: Vec<String>,
}

pub(super) fn key(project: &str) -> String {
    format!("first-look.{project}")
}

pub(super) async fn load(store: &Store, project: &str) -> Result<Look, StoreError> {
    let Some(text) = store.meta(&key(project)).await? else { return Ok(Look::default()) };
    serde_json::from_str(&text).map_err(|_| StoreError::Encode("what was made of the brief"))
}

pub(super) async fn save(store: &Store, project: &str, look: &Look) -> Result<(), StoreError> {
    let text = serde_json::to_string(look).map_err(|_| StoreError::Encode("what was made of the brief"))?;
    store.set_meta(&key(project), &text).await
}

/// The outcomes of the project that count, in order.
pub(super) async fn rows(store: &Store, project: &str) -> Result<Vec<OutcomeRow>, StoreError> {
    let mut rows = store.outcomes(project).await?;
    rows.retain(|o| o.state != OutcomeState::Retired);
    rows.sort_by(|a, b| (a.rank, &a.id).cmp(&(b.rank, &b.id)));
    Ok(rows)
}

impl Look {
    /// Whether the list does not follow what the owner said last.
    pub(super) fn due(&self, brief: &Brief) -> bool {
        self.read != brief.version || self.questions.iter().any(|q| q.answer.is_some() && !q.followed)
    }

    /// The questions the owner has not answered.
    pub(super) fn open(&self) -> impl Iterator<Item = &Asked> {
        self.questions.iter().filter(|q| q.answer.is_none())
    }

    /// The list that holds with the numbers of `passages`, what of it may change for the new brief
    /// and `answers`, and what its writer is told about that. `None`: there is no list yet.
    pub(super) fn again(
        &self,
        rows: &[OutcomeRow],
        passages: &Passages,
        answers: &[String],
    ) -> Option<(List, Now, Again)> {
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
    pub(super) fn lines_of(passages: &Passages, list: &List) -> Vec<Line> {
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
