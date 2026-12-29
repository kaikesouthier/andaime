//! The list of outcomes while it is written: files in a folder of its writer's checkout, and what
//! code can say about them. Everything that is wrong is said at once.

mod faults;
mod files;
mod item;

use andaime_store::OutcomeData;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The folder the list is in. It never gets to main.
pub(super) const FOLDER: &str = "outcome-list";
/// The most the folder may hold, in bytes.
pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;
/// The files of the outcomes, one for each, and the one with everything else.
const OUTCOMES: &str = "outcomes/";
const REST: &str = "rest.json";
/// The steps of an outcome that is made from a brief.
pub(super) const FEWEST_STEPS: usize = 2;
pub(super) const MOST_STEPS: usize = 10;
/// The first outcome is built before anything else can begin: it has no more steps than this.
pub(super) const FIRST_STEPS: usize = 5;
/// The most questions for the owner. What matters less is decided, and shows in the steps.
pub(super) const MAX_QUESTIONS: usize = 6;
/// Between two quotations of one outcome.
const BETWEEN: &str = " \u{2026} ";

/// One answer to a question.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Choice {
    pub label: String,
    pub means: String,
}

/// An outcome and the passages it comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Item {
    pub id: String,
    pub rank: i64,
    pub data: OutcomeData,
    pub from: BTreeSet<usize>,
}

/// Passages that lead to no outcome, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Aside {
    pub lines: BTreeSet<usize>,
    pub why: String,
}

/// An outcome that is on the list no more although its words still stand in the brief, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Gone {
    pub id: String,
    pub why: String,
}

/// What the brief leaves open. The first of its options holds until the owner answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Question {
    pub asks: String,
    pub lines: BTreeSet<usize>,
    pub outcomes: Vec<String>,
    pub options: Vec<Choice>,
}

impl Question {
    /// The question with an answer, as whoever builds reads it.
    pub(super) fn with(&self, answer: &str, owner: bool) -> String {
        let who = if owner { "The owner says" } else { "Until the owner says otherwise" };
        format!("{} {who}: {answer}", self.asks)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct List {
    /// By their rank.
    pub items: Vec<Item>,
    pub aside: Vec<Aside>,
    pub questions: Vec<Question>,
    pub gone: Vec<Gone>,
}

/// The list that holds, when it is looked at again because the owner said something new.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Now {
    pub outcomes: BTreeMap<String, OutcomeData>,
    /// The files of that list, by their names.
    pub files: BTreeMap<String, String>,
    /// The outcomes that rest on what changed. The others stay as they are.
    pub touched: BTreeSet<String>,
    /// The passages that are new.
    pub fresh: BTreeSet<usize>,
    /// The passages that need nothing more: the owner made the list they belong to, or decided.
    pub settled: BTreeSet<usize>,
    /// The questions the owner has answered.
    pub decided: Vec<String>,
}

/// What the owner's words of an outcome are, without what the machine added.
pub(super) fn words(data: &OutcomeData) -> (&str, &str, Vec<(&str, bool)>) {
    (&data.says, &data.kind, data.steps.iter().map(|s| (s.says.as_str(), s.after_restart)).collect())
}

/// The words of the brief that `data` comes from.
fn quotes(data: &OutcomeData) -> impl Iterator<Item = &str> {
    data.source.split(BETWEEN).filter(|q| !q.is_empty())
}

/// Whether `why` says something, in a sentence or two.
fn is_reason(why: &str) -> bool {
    why.split_whitespace().count() >= 2 && why.chars().count() <= 300
}

impl List {
    /// Why the outcome `id`, which was on the list before, is on it no more. `None`: nobody says so.
    pub(super) fn why_gone(&self, id: &str) -> Option<&str> {
        self.gone.iter().find(|gone| gone.id == id).map(|gone| gone.why.trim())
    }
}

#[cfg(test)]
#[path = "list_tests.rs"]
pub(super) mod tests;
