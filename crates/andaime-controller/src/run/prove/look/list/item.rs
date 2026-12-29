//! What is wrong with one outcome of a list: by itself, beside the others, and as the first of all.

use super::{FEWEST_STEPS, FIRST_STEPS, Item, MOST_STEPS, quotes};
use crate::run::prove::look::passages::{Passages, plain};
use crate::run::prove::needed;
use std::collections::{BTreeSet, HashMap};

/// A quotation shorter than this must be a whole passage.
const QUOTE_CHARS: usize = 8;

/// What nobody who uses the product can see.
const INSIDE: [&str; 21] = [
    "best practice",
    "best practices",
    "clean code",
    "code coverage",
    "code is clean",
    "code is documented",
    "code is readable",
    "code is tested",
    "code quality",
    "code review",
    "design pattern",
    "design patterns",
    "integration tests",
    "maintainable",
    "readable code",
    "refactored",
    "technical debt",
    "test coverage",
    "unit test",
    "unit tests",
    "well-structured code",
];

/// The phrase in `text` about what only an insider sees.
pub(super) fn inside(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    INSIDE.into_iter().find(|phrase| {
        text.match_indices(phrase).any(|(at, _)| {
            let (before, after) =
                (text.get(..at).unwrap_or_default(), text.get(at + phrase.len()..).unwrap_or_default());
            edge(before.chars().next_back()) && edge(after.chars().next())
        })
    })
}

impl Item {
    /// What is wrong with it by itself.
    pub(super) fn alone(&self, passages: &Passages) -> Vec<String> {
        let mut wrong = Vec::new();
        let data = &self.data;
        let steps = data.steps.len();
        if !(FEWEST_STEPS..=MOST_STEPS).contains(&steps) {
            wrong.push(format!("{steps} steps; it needs {FEWEST_STEPS} to {MOST_STEPS}"));
        }
        let mut seen = BTreeSet::new();
        if data.steps.iter().any(|s| !seen.insert(plain(&s.says).to_lowercase())) {
            wrong.push("two of its steps say the same".into());
        }
        let texts = std::iter::once(&data.says).chain(data.steps.iter().map(|s| &s.says));
        if let Some(phrase) = texts.filter_map(|t| inside(t)).next() {
            wrong.push(format!(
                "\"{phrase}\" is something only an insider could check: say what someone who uses the product sees, or \
                 set the line aside"
            ));
        }
        for (what, list, most) in [("stand_ins", &data.stand_ins, 80), ("not_here", &data.not_here, 200)] {
            if list.len() > 10 || list.iter().any(|t| t.chars().count() > most || t.chars().any(char::is_control)) {
                wrong.push(format!("`{what}`: at most 10, each one line of at most {most} characters"));
            }
        }
        if self.from.is_empty() {
            wrong.push("`from` names no line of the brief: what nobody asked for is no outcome".into());
            return wrong;
        }
        if quotes(data).next().is_none() {
            wrong.push("`quotes` is empty: copy the words of the brief it comes from".into());
        }
        let named = passages.words(&self.from);
        let single = |n: &usize| passages.get(*n).map(plain).unwrap_or_default();
        for quote in quotes(data) {
            let words = plain(quote);
            if words.chars().count() < QUOTE_CHARS && !self.from.iter().any(|n| single(n) == words) {
                wrong.push(format!("the quote \"{quote}\" is too short to say where it comes from"));
            } else if !named.contains(&words) {
                let at = (1..=passages.list.len()).find(|n| single(n).contains(&words));
                wrong.push(match at {
                    Some(at) => format!("the quote \"{quote}\" stands in line {at}, which `from` does not name"),
                    None => {
                        format!("the quote \"{quote}\" does not stand in the brief like that: copy it word for word")
                    }
                });
            }
        }
        wrong
    }

    /// What is wrong with its place among the others. `earlier`: those with a smaller rank.
    pub(super) fn beside(&self, earlier: &[Self], all: &HashMap<&str, &Self>) -> Vec<String> {
        let mut wrong = Vec::new();
        if let Some(twin) = earlier.iter().find(|e| e.id.eq_ignore_ascii_case(&self.id)) {
            wrong.push(format!("`{}` has the same id but for capital letters", twin.id));
        }
        if let Some(twin) = earlier.iter().find(|e| plain(&e.data.says) == plain(&self.data.says)) {
            wrong.push(format!("`{}` says the same", twin.id));
        }
        if let Some(twin) = earlier.iter().find(|e| e.rank == self.rank) {
            wrong.push(format!("`{}` has the rank {} too", twin.id, self.rank));
        }
        for id in self.data.all_needs().map(|need| needed(need).0).filter(|id| *id != self.id) {
            let Some(other) = all.get(id) else { continue };
            if other.rank > self.rank {
                wrong.push(format!("it needs `{id}`, which has a later rank"));
            }
            if other.data.kind == "approval" {
                wrong.push(format!("it needs `{id}`, which only the owner can say yes to: nothing waits for that"));
            }
        }
        wrong
    }

    /// What keeps it from being the thinnest thing that shows that the whole product stands.
    pub(super) fn first(&self) -> Vec<String> {
        let mut wrong = Vec::new();
        let data = &self.data;
        if data.all_needs().next().is_some() {
            wrong.push("it needs nothing".to_owned());
        }
        if !matches!(data.kind.as_str(), "journey" | "list") {
            wrong.push("it is a `journey`".to_owned());
        }
        if data.steps.len() > FIRST_STEPS {
            wrong.push(format!(
                "nothing else can begin before it works, so it is as thin as can be: at most {FIRST_STEPS} steps"
            ));
        }
        if !data.stand_ins.is_empty() {
            wrong.push("it uses no outside service".to_owned());
        }
        if !data.steps.iter().any(|s| s.after_restart) {
            wrong.push(
                "one step has `after_restart`: that what was done is still so, or for a command that it does the same \
                 when it is run again"
                    .to_owned(),
            );
        }
        wrong
    }
}
