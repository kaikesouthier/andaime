//! What the critic remembers: what was judged, by which files, and what came of it.

use andaime_store::TaskRow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// So many tries that ended without a verdict, and a part is left as it is.
pub(super) const FAILS: u32 = 3;
/// So many files changed, and what was said about something whose files nobody knows is out of date.
const MANY: usize = 20;
/// The most kept of one part: the files it was judged by, and what was named.
const FILES: usize = 80;
const NAMED: usize = 12;
/// The most said of what came of a task.
const CAME_CHARS: usize = 1200;

/// What it remembers over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Memory {
    /// The parts by name.
    #[serde(alias = "pages")]
    pub parts: BTreeMap<String, Judged>,
    /// The checkouts that are there: the worker and the folder.
    pub places: Vec<(String, String)>,
    /// How many parts are judged now.
    pub going: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Judged {
    /// Where main was then.
    pub main: String,
    pub rounds: u32,
    /// It is good.
    pub over: bool,
    pub fails: u32,
    /// What was named so far.
    pub named: Vec<String>,
    /// The files it was judged by the last time, as far as they are known.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// The last task that mends what was named.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub task: String,
}

impl Judged {
    /// Whether another look at it makes sense with main at `main`: the last one brought no verdict,
    /// or main moved since what was named became a task. `rounds`: so often is it judged.
    pub(super) fn is_due(&self, main: &str, rounds: u32) -> bool {
        self.goes_on(rounds) && (self.fails > 0 || self.main != main)
    }

    /// Whether it is to be judged again without anything new behind it.
    pub(super) fn goes_on(&self, rounds: u32) -> bool {
        !self.over && self.rounds < rounds && self.fails < FAILS
    }

    /// The files it was judged by that are among those `changed` since, if they are so many that what was
    /// said then holds no longer.
    pub(super) fn outdated_by(&self, changed: &[String]) -> Option<Vec<String>> {
        if self.files.is_empty() {
            return (changed.len() >= MANY).then(|| changed.to_vec());
        }
        let hit: Vec<String> = self.files.iter().filter(|f| changed.contains(f)).cloned().collect();
        (hit.len() * 3 >= self.files.len()).then_some(hit)
    }

    /// Keeps the files that were `read` for it, by their paths in the project.
    pub(super) fn judged_by(&mut self, read: Vec<String>) {
        let own = read.into_iter().map(|f| f.strip_prefix("./").map(str::to_owned).unwrap_or(f));
        self.files = own.filter(|f| !f.starts_with('/')).take(FILES).collect();
    }

    pub(super) fn name(&mut self, says: Vec<String>) {
        self.named.extend(says);
        self.named.drain(..self.named.len().saturating_sub(NAMED));
    }
}

/// What came of `task`, in the words of whoever had it.
pub(super) fn came_of(task: &TaskRow) -> Option<String> {
    let result = task.data.result.as_ref()?;
    let text = |key: &str| result.get(key).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let nothing = text("outcome") == Some("already_satisfied");
    let said =
        if nothing { text("reason").or_else(|| text("done")) } else { text("done").or_else(|| text("summary")) }?;
    let said: String = said.chars().take(CAME_CHARS).collect();
    Some(if nothing { format!("nothing was changed for it. {said}") } else { said })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(of: &[&str]) -> Vec<String> {
        of.iter().map(|f| (*f).to_owned()).collect()
    }

    #[test]
    fn a_verdict_is_out_of_date_once_a_third_of_what_it_stands_on_changed() {
        let mut judged = Judged { over: true, ..Judged::default() };
        judged.judged_by(names(&["./src/pay.rs", "src/order.rs", "src/user.rs", "src/hub.rs", "/etc/passwd"]));
        assert_eq!(judged.files, ["src/pay.rs", "src/order.rs", "src/user.rs", "src/hub.rs"]);
        assert_eq!(judged.outdated_by(&names(&["src/hub.rs", "docs/a.md"])), None, "one that every change touches");
        let hit = judged.outdated_by(&names(&["src/hub.rs", "src/pay.rs", "x"])).unwrap();
        assert_eq!(hit, ["src/pay.rs", "src/hub.rs"]);

        let unknown = Judged { files: Vec::new(), ..judged };
        assert_eq!(unknown.outdated_by(&vec!["a".into(); MANY - 1]), None);
        assert!(unknown.outdated_by(&vec!["a".into(); MANY]).is_some());
    }

    #[test]
    fn what_was_named_is_not_kept_for_ever() {
        let mut judged = Judged::default();
        for n in 0..NAMED + 2 {
            judged.name(vec![n.to_string()]);
        }
        assert_eq!((judged.named.len(), judged.named[0].as_str()), (NAMED, "2"));
    }
}
