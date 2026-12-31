//! What the critic remembers: what was judged, by which files, and what came of it.

use super::super::draft::GIVEN;
use super::super::trial::{Found, Probe, Still};
use crate::run::repo::first_line;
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
/// The most kept of what was tried, in characters.
const TRIED: usize = 4_000;
/// The most noted of why builders could not mend something.
const SAID: usize = 400;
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
    /// The task that has the product start where nothing gets out: who uses it waits for that.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub starts: String,
    /// Nobody works on that task any more.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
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
    /// So often in a row was the product used and nothing found.
    #[serde(skip_serializing_if = "none")]
    pub quiet: u32,
    /// What was tried and held, one line each, the latest last.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tried: String,
    /// What shows the faults of the last task, until it was tried again whether they are gone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<Probe>,
    /// How often in a row those same faults came back to the builders.
    #[serde(skip_serializing_if = "none")]
    pub back: u32,
    /// How many faults were claimed by those who use the product, how many of them the machine saw too, and
    /// how many of these it saw gone.
    #[serde(skip_serializing_if = "none")]
    pub claims: u32,
    #[serde(skip_serializing_if = "none")]
    pub shown: u32,
    #[serde(skip_serializing_if = "none")]
    pub gone: u32,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde calls it so")]
fn none(n: &u32) -> bool {
    *n == 0
}

impl Judged {
    /// Whether another look at it makes sense with main at `main`: the last one brought no verdict,
    /// it was used once and nothing found, or main moved since what was named became a task. `rounds`: so
    /// often is it judged. Whether what was found is gone is seen after the last of them too.
    pub(super) fn is_due(&self, main: &str, rounds: u32) -> bool {
        let (moved, mended) = (self.main != main, !self.probes.is_empty() && self.fails < FAILS);
        mended && moved || self.goes_on(rounds) && (self.fails > 0 || self.quiet > 0 || moved)
    }

    /// Notes what became of the faults that were found, and gives back what still happens.
    pub(super) fn tried_again(&mut self, seen: Vec<(Probe, Still)>) -> Vec<Probe> {
        self.fails = 0;
        self.probes.clear();
        let mut there = Vec::new();
        for (probe, still) in seen {
            match still {
                Still::There => there.push(probe),
                Still::Gone => self.gone += 1,
                Still::Unclear(why) => {
                    self.doubt(&probe, "This was mended, and the old script does not tell", &first_line(&why));
                }
            }
        }
        there
    }

    /// Has whoever comes next see for themselves whether `probes` still happen, for the builders `said` why not.
    pub(super) fn doubts(&mut self, probes: &[Probe], said: &str) {
        let said: String = said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(SAID).collect();
        for probe in probes {
            self.doubt(probe, "The builders could not mend this, or say that it has to be so", &said);
        }
    }

    /// Notes `what` became of `probe`, and `why`. Whoever comes next is not told that it is no news.
    fn doubt(&mut self, probe: &Probe, what: &str, why: &str) {
        self.named.retain(|named| *named != probe.says);
        self.note(&format!("- {what}. See for yourself: {} ({why})", first_line(&probe.says)));
    }

    /// Keeps what was tried, the latest of it.
    fn note(&mut self, tried: &str) {
        let all = format!("{}\n{tried}", self.tried);
        let over = all.chars().count().saturating_sub(TRIED);
        self.tried = all.chars().skip(over).collect::<String>().trim().to_owned();
    }

    /// Notes what came of using the product. `quiet`: after so many times in a row without anything found it
    /// is done.
    pub(super) fn used(&mut self, found: &Found, quiet: u32) {
        self.fails = 0;
        self.claims += found.claims;
        self.shown += u32::try_from(found.probes.len()).unwrap_or(u32::MAX);
        if !found.tried.is_empty() {
            self.note(&found.tried);
        }
        if found.probes.is_empty() {
            self.quiet += 1;
            self.over = self.quiet >= quiet;
        }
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
        self.files = own.filter(|f| !f.starts_with('/') && !f.starts_with(GIVEN)).take(FILES).collect();
    }

    pub(super) fn name(&mut self, says: Vec<String>) {
        self.named.extend(says);
        self.named.drain(..self.named.len().saturating_sub(NAMED));
    }
}

/// Whether whoever had `task` changed nothing for it, for everything is as it should be.
pub(super) fn changed_nothing(task: &TaskRow) -> bool {
    let outcome = task.data.result.as_ref().and_then(|result| result.get("outcome"));
    outcome.and_then(Value::as_str) == Some("already_satisfied")
}

/// What came of `task`, in the words of whoever had it.
pub(super) fn came_of(task: &TaskRow) -> Option<String> {
    let result = task.data.result.as_ref()?;
    let text = |key: &str| result.get(key).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let (nothing, blocked) = (changed_nothing(task), text("outcome") == Some("blocked"));
    let said = if nothing || blocked {
        text("reason").or_else(|| text("done"))
    } else {
        text("done").or_else(|| text("summary"))
    }?;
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
        let read = ["./src/pay.rs", "src/order.rs", "src/user.rs", "src/hub.rs", "/etc/passwd", "given/recipe.json"];
        judged.judged_by(names(&read));
        assert_eq!(judged.files, ["src/pay.rs", "src/order.rs", "src/user.rs", "src/hub.rs"]);
        assert_eq!(judged.outdated_by(&names(&["src/hub.rs", "docs/a.md"])), None, "one that every change touches");
        let hit = judged.outdated_by(&names(&["src/hub.rs", "src/pay.rs", "x"])).unwrap();
        assert_eq!(hit, ["src/pay.rs", "src/hub.rs"]);

        let unknown = Judged { files: Vec::new(), ..judged };
        assert_eq!(unknown.outdated_by(&vec!["a".into(); MANY - 1]), None);
        assert!(unknown.outdated_by(&vec!["a".into(); MANY]).is_some());
    }

    #[test]
    fn who_finds_nothing_comes_once_more_and_is_done_then() {
        let mut judged = Judged { main: "m1".into(), ..Judged::default() };
        let nothing = |tried: &str| Found { tried: tried.into(), claims: 1, ..Found::default() };
        judged.used(&nothing("- signs up twice: refused"), 2);
        assert!(judged.is_due("m1", 4) && !judged.over, "the same main, for it goes elsewhere this time");
        judged.used(&nothing(&format!("- a long day: {}", "x".repeat(TRIED))), 2);
        assert!(judged.over && !judged.is_due("m2", 4));
        assert_eq!((judged.claims, judged.shown, judged.tried.chars().count()), (2, 0, TRIED));

        // What an older version kept has none of this.
        let old: Judged = serde_json::from_str(r#"{"main":"m1","rounds":1}"#).unwrap();
        assert_eq!((old.quiet, old.probes.len()), (0, 0));
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("quiet") && !text.contains("claims"), "{text}");
    }

    #[test]
    fn what_was_found_is_looked_at_again_though_all_rounds_are_over() {
        let probe = |says: &str| Probe { says: says.into(), ..Probe::default() };
        let mut judged = Judged {
            main: "m1".into(),
            rounds: 4,
            named: names(&["Ben reads the notes of Ana.", "A link lives for ever."]),
            probes: vec![probe("Ben reads the notes of Ana.")],
            ..Judged::default()
        };
        assert!(!judged.is_due("m1", 4) && judged.is_due("m2", 4));
        judged.fails = FAILS;
        assert!(!judged.is_due("m2", 4), "the product does not come up");
        let seen = vec![
            (probe("Ben reads the notes of Ana."), Still::Unclear("step 1 failed:\nno sign up".into())),
            (probe("A link lives for ever."), Still::Gone),
            (probe("Ben pays for Ana."), Still::There),
        ];
        assert_eq!(judged.tried_again(seen), [probe("Ben pays for Ana.")]);
        assert_eq!((judged.gone, judged.fails, judged.probes.len()), (1, 0, 0));
        assert_eq!(judged.named, ["A link lives for ever."], "what nobody knows is no old news");
        assert!(judged.tried.ends_with("See for yourself: Ben reads the notes of Ana. (step 1 failed:)"), "{judged:?}");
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
