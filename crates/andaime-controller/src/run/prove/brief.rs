//! What the writer of a proof and the one who approves it are told.
//!
//! To them a proof is "the test": a robot customer that uses the finished product. They are the
//! only ones who see it. Who builds the product gets the outcome's words and the names the writer
//! chose, never the test.

mod doubt;
mod reviewer;
mod writer;

pub(super) use doubt::{Heard, Voice, for_second_look};
pub(super) use reviewer::for_reviewer;
pub(super) use writer::{GOAL_FILE, Mend, for_writer, shortened};

use super::{Recipe, Service};
use andaime_store::{OutcomeData, OutcomeRow};
use std::fmt::Write as _;

/// A whole recipe, for one who writes the first.
pub(super) const RECIPE: &str = r#"
  ```json
  {
    "build": "sh ./build.sh", "build_secs": 600,
    "start": [{"name": "app", "start": "exec sh ./start.sh",
               "ready": "python3 -c \"import urllib.request as u; u.urlopen('$SITE_URL/')\""}],
    "start_secs": 60,
    "env": {"PORT": "8080", "SITE_URL": "http://127.0.0.1:8080", "DATA_DIR": "$RUN/data"}
  }
  ```

"#;
/// The most of a test's files its reader is shown at once, in bytes: all of them lie in its workspace,
/// and a question that is longer than its model reads loses its beginning.
const FILES_BYTES: usize = 40 * 1024;

/// The text up to `max` characters.
pub(super) fn head(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", text.get(..at).unwrap_or_default().trim_end()),
        None => text.to_owned(),
    }
}

/// The outcome: its words, where they come from and what holds around them.
fn outcome(row: &OutcomeRow) -> String {
    let data = &row.data;
    let mut s = format!("**{}: {}**\n\n", row.id, data.says.trim());
    for (i, step) in data.steps.iter().enumerate() {
        let _ = write!(s, "{}. {}", i + 1, step.says.trim().trim_end_matches('.'));
        if step.after_restart {
            s.push_str(" (after the whole product was restarted)");
        }
        if step.behind() {
            s.push_str(" (asked behind the product's back, not on its pages)");
        }
        if !step.names.is_empty() {
            let _ = write!(s, ". Names so far: {}", step.names.join("; "));
        }
        s.push('\n');
    }
    let mut also = |what: &str, text: &str| {
        if !text.trim().is_empty() {
            let _ = write!(s, "\n{what}: {}\n", text.trim());
        }
    };
    also("It comes from the goal", &data.source);
    also("The owner decided about it, and this holds", &data.answer);
    also("What the brief left open", &data.assumed.join(" "));
    also("Outside services it needs, each played by a stand-in", &data.stand_ins.join(", "));
    also("Not part of it", &data.not_here.join("; "));
    s
}

/// `row` with these `names` for its steps, as a test gives them.
pub(super) fn with_names(row: &OutcomeRow, names: &[Vec<String>]) -> OutcomeRow {
    let mut data: OutcomeData = row.data.clone();
    for (step, names) in data.steps.iter_mut().zip(names) {
        step.names.clone_from(names);
    }
    OutcomeRow { data, ..row.clone() }
}

/// The outcome with the names that hold for its test: all that whoever builds for it knows.
pub(super) fn contract(row: &OutcomeRow) -> String {
    outcome(row).replace(". Names so far: ", ". Names: ")
}

/// The programs of a recipe, by name.
fn programs(recipe: &Recipe) -> String {
    let list = |of: &[Service]| {
        let names: Vec<String> = of.iter().map(|s| format!("`{}`", s.name)).collect();
        if names.is_empty() { "none".to_owned() } else { names.join(", ") }
    };
    format!("its own programs: {}; stand-ins: {}", list(&recipe.start), list(&recipe.stand_ins))
}

/// The files of a test, with the part of its folder each is in, in blocks of their own, as far as they
/// fit.
pub(super) fn files<'a>(all: impl Iterator<Item = (&'a str, (&'a String, &'a String))>) -> String {
    let mut s = String::new();
    for (part, (name, text)) in all {
        if s.len() + text.len() > FILES_BYTES {
            let _ = writeln!(s, "`{part}/{name}` is too long to show here ({} bytes): read it.\n", text.len());
            continue;
        }
        let _ = writeln!(s, "`{part}/{name}`:\n\n~~~~\n{}\n~~~~\n", text.trim_end());
    }
    s
}

#[cfg(test)]
#[path = "brief_tests.rs"]
mod tests;
