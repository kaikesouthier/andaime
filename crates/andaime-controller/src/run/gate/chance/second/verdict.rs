//! What the last run showed: chance, the change's own fault, or a test that fails with everybody's work.

use super::{Failure, Last, Signs};
use crate::run::RunEvent;
use crate::run::gate::attempt;
use crate::run::gate::chance::failed::{failed_lines, other_cases, said_of, tests_named, whole_tests};
use crate::run::gate::chance::known::Book;
use crate::run::gate::chance::main_too::{ask, everybodys, hears_now};
use crate::run::gate::chance::notes::{listed, twice_note};
use crate::run::gate::chance::{Second, change, elsewhere, in_repair, in_turns};
use andaime_core::ToolOutput;
use andaime_store::{Level, now_ms};
use std::collections::{BTreeMap, BTreeSet};

/// What failed in the end, and is no change's doing.
struct Nobodys {
    still: BTreeSet<String>,
    /// Whether that is another test than the first time.
    turns: bool,
    /// Which tests failed with others' work, and with whose.
    others: BTreeMap<String, BTreeSet<String>>,
}

/// One name a line, as the check wrote it: the next one that fails is compared with these.
fn lines(names: &BTreeSet<String>) -> String {
    names.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
}

impl Failure<'_> {
    /// What the test `name` said the first time.
    fn said(&self, name: &String) -> String {
        said_of(&self.out.content, name)
    }

    /// Asks the overseer to have tests made reliable that fail as was `found`.
    fn asks_to_repair(&self, found: &str, tests: &BTreeSet<String>, others: &BTreeMap<String, BTreeSet<String>>) {
        let reason = format!("{found}{}", ask(tests, others));
        self.ctx.emit(RunEvent::Escalation { agent: "gate".into(), reason });
    }

    /// It passed in the end.
    pub(super) async fn was_chance(&self, signs: &Signs<'_>, again: ToolOutput) -> Second {
        let now = now_ms();
        let untold = change(self.ctx, |book| {
            for name in &self.failed {
                book.entry(name.clone()).or_default().was_chance(self.said(name), now);
            }
            hears_now(book, &self.failed, now)
        })
        .await;
        let names = listed(&self.failed);
        let found = format!(
            "The check `{}` failed with the work of {} and passed on the very same files right after. What failed:\n{names}",
            self.req.name,
            self.tasks.join(", ")
        );
        let title = "A check failed by chance".into();
        attempt::record_gate_event(self.ctx, Level::Info, self.subject(), title, found.clone()).await;
        if untold {
            self.asks_to_repair(&found, &self.failed, &signs.elsewhere);
        }
        Second::Passed {
            out: again,
            note: format!("Failed by chance, and passed when it ran again. What failed:\n{names}"),
        }
    }

    /// It failed the last time too.
    pub(super) async fn failed_again(&self, signs: &Signs<'_>, Last { out: again, times }: &Last) -> Second {
        let now = now_ms();
        let still = tests_named(&again.content);
        let book = self.note_both(again, &still, now).await;
        // By chance it failed more the first time. A file of which other cases failed then is another matter.
        let elsewhere_in_it = |name: &String| other_cases(name, &self.said(name), &said_of(&again.content, name));
        if !self.failed.intersection(&still).any(elsewhere_in_it)
            && let Some(note) = in_repair(self.ctx, self.req.name, self.tasks, self.proves, &book, again).await
        {
            return Second::LetThrough(note);
        }
        let others = elsewhere(self.ctx, self.tasks, &still, &book).await;
        let each: BTreeSet<String> = self.failed.intersection(&still).cloned().collect();
        let turns = in_turns(&self.failed, &still);
        if !turns && !everybodys(&still, &others, &book) {
            let parted =
                if signs.own.is_empty() { String::new() } else { self.parted(signs, |name| still.contains(name)) };
            return Second::blame(parted + &twice_note(&self.failed, &still, *times), each);
        }
        let why = self.is_nobodys(signs, Nobodys { still, turns, others }, now).await;
        Second::Everybodys { why, each }
    }

    /// Notes which tests failed both times, and which passed the last time. What is known of all tests then.
    async fn note_both(&self, again: &ToolOutput, still: &BTreeSet<String>, now: i64) -> Book {
        // Seen live: a test failed by chance with six groups, and each time beside one that main fails. Nobody heard
        // that it had passed the second time, and so nobody repaired it.
        let passed_then: Vec<String> = failed_lines(again).map_or_else(Vec::new, |_| {
            let passed = whole_tests(self.out);
            passed.difference(&whole_tests(again)).filter(|name| !still.contains(*name)).cloned().collect()
        });
        change(self.ctx, |book| {
            for name in self.failed.intersection(still) {
                let known = book.entry(name.clone()).or_default();
                known.failed = known.failed.saturating_add(1);
                (known.at, known.said) = (now, self.said(name));
            }
            for name in &passed_then {
                book.entry(name.clone()).or_default().was_chance(self.said(name), now);
            }
            book.clone()
        })
        .await
    }

    /// Tells that no change is to blame, and why.
    async fn is_nobodys(&self, signs: &Signs<'_>, nobodys: Nobodys, now: i64) -> String {
        let Nobodys { still, turns, mut others } = nobodys;
        let mut all = still.clone();
        if turns {
            all.extend(self.failed.iter().cloned());
            others.extend(signs.elsewhere.clone());
        }
        let untold = change(self.ctx, |book| hears_now(book, &all, now)).await;
        let (check, of) = (self.req.name, self.tasks.join(", "));
        let (title, found) = if turns {
            let found = format!(
                "The check `{check}` failed twice with the work of {of}, on the very same files, but on other tests \
                 each time. First on:\n{}\nThen on:\n{}",
                lines(&self.failed),
                lines(&still)
            );
            ("A check failed on other tests each time", found)
        } else {
            let found = format!(
                "The check `{check}` failed twice with the work of {of}, and only on tests that fail with \
                 everybody's work lately:\n{}",
                lines(&still)
            );
            ("Tests that fail with everybody's work failed again", found)
        };
        attempt::record_gate_event(self.ctx, Level::Info, self.subject(), title.to_owned(), found.clone()).await;
        if untold {
            self.asks_to_repair(&found, &all, &others);
        }
        format!("{found}\n\nNobody is to blame for that. It is checked again.")
    }
}
