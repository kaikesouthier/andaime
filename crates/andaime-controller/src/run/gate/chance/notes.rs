//! What an agent is told of a test that failed twice, or fails with everybody's work.

use super::MOST_TESTS;
use super::failed::{NAME_BYTES, comparable, says_a_test_failed};
use crate::run::gate::failure::clip;
use crate::run::gate::guess::TWICE;
use andaime_core::failure::{Names, is_passing_line, names_failure};
use std::collections::{BTreeMap, BTreeSet};

/// What is kept of what a test said when it last failed.
pub(super) const SAID_BYTES: usize = 900;
/// How many of its cases are named besides.
pub(super) const CASES_SAID: usize = 12;

/// What an agent reads of each failure of its own, and of all of them.
const OWN_LINES: usize = 20;
const OWN_BYTES: usize = 3000;

/// What a change's agent hears when some, not all, of what failed also failed for others.
pub(super) fn shared_note(by_chance: &BTreeSet<&String>, elsewhere: &BTreeMap<String, BTreeSet<String>>) -> String {
    if by_chance.is_empty() {
        return String::new();
    }
    let mut note = String::from("\n\nThese also failed with other tasks' work lately, so they may not be yours:");
    for name in by_chance {
        let tasks = elsewhere.get(*name).map(|t| t.iter().map(String::as_str).collect::<Vec<_>>().join(", "));
        note.push_str("\n- ");
        note.push_str(name);
        if let Some(tasks) = tasks {
            note.push_str(&format!(" ({tasks})"));
        }
    }
    note
}

/// What a change's agent hears after that: the failures that nobody else had, with what the output
/// says from each on. In the report above, those of the others may stand before them or hide them.
pub(super) fn own_note(output: &str, own: &BTreeSet<&String>) -> String {
    let (said, told) = excerpt(output, own, OWN_BYTES);
    let mut note = format!("\n\nThis failed with your work alone, so begin with it:{said}");
    for name in own.iter().filter(|name| !told.contains(**name)).take(MOST_TESTS) {
        note.push_str("\n- ");
        note.push_str(name);
    }
    note
}

/// What `output` says of the tests `own` from the lines on that name them, each line on a new one, in at
/// most `max` bytes; and which of them it says something of.
pub(super) fn excerpt(output: &str, own: &BTreeSet<&String>, max: usize) -> (String, BTreeSet<String>) {
    let mut said = String::new();
    let mut left = 0;
    let mut told: BTreeSet<String> = BTreeSet::new();
    for line in output.lines().filter(|l| !l.trim().is_empty() && !is_passing_line(l)) {
        if names_failure(line.trim()) == Some(Names::Failure)
            && let Some(name) = comparable(line.trim())
        {
            if own.contains(&name) {
                // A summary at the end names it again.
                left = if told.insert(name) { OWN_LINES } else { 0 };
            } else if says_a_test_failed(line) {
                // Another test at the edge of the line: this one's own lines are indented under it.
                left = 0;
            }
        }
        if left == 0 {
            continue;
        }
        let line = clip(line.trim_end(), NAME_BYTES * 2);
        if said.len() + line.len() >= max {
            break;
        }
        said.push('\n');
        said.push_str(line);
        left -= 1;
    }
    (said, told)
}

/// What to say of a check that failed the first and the last of the `times` it ran.
pub(super) fn twice_note(first: &BTreeSet<String>, second: &BTreeSet<String>, times: u8) -> String {
    let others: BTreeSet<String> = second.difference(first).cloned().collect();
    let both: BTreeSet<String> = second.intersection(first).cloned().collect();
    if others.is_empty() && both.len() == first.len() {
        let (ran, each) = if times > 2 { ("three times", "each time") } else { ("twice", "both times") };
        return format!("\n\nIt ran {ran} on the same files and failed {each}: this is no accident.");
    }
    let mut note = "\n\nIt ran again on the same files.".to_owned();
    if !others.is_empty() {
        note.push_str(&format!(" The last time this failed besides:\n{}", listed(&others)));
    }
    if !both.is_empty() && both.len() < first.len() {
        note.push_str(&format!(" The rest passed then. {TWICE}{}", listed(&both)));
    }
    note
}

pub(super) fn listed(names: &BTreeSet<String>) -> String {
    names.iter().take(MOST_TESTS).map(|n| format!("- {n}")).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
#[path = "notes_tests.rs"]
mod tests;
