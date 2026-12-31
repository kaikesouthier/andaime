//! What is known of a test: when it failed by chance, on main or in others' work, and who mends it.

use super::HOUR_MS;
use super::failed::{alike, cases, same_failure};
use super::main_too::REPAIRS;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A test that failed this many second runs, and passed fewer than one in four, is not run again.
const FAILS_FOR_GOOD: u32 = 3;
/// A test that failed with the work of so many other tasks lately is not one task's doing.
pub(super) const EVERYBODYS_FROM: usize = 3;
/// A test that passed so many second runs, or one and failed with so much other work, is repaired.
const REPAIRED_FROM: u32 = 2;

/// How long an open repair keeps a test from holding others up. Later it counts again, repaired or not.
const EXCUSED_MS: i64 = 24 * HOUR_MS;
/// So often in a row an open repair excuses a test. Then the check runs again, to see that it is still chance.
pub(super) const EXCUSED_MOST: u32 = 5;
/// A test that main failed is no longer one of those when its check passed so often in a row since.
pub(super) const MAIN_PASSES: u32 = 3;
/// More failed tests than this are not compared with main's.
pub(super) const MAIN_MOST: usize = 40;
/// So many of the ways a test failed by chance are kept.
const WAYS: usize = 3;

/// How the name of a whole check begins in the book that ran out of its time and passed right after: which test
/// waited in vain is not known.
const HANGS: &str = "HANGS: ";
/// So much of the end of what it had said is kept, in characters: there it says what still ran.
const HANGS_CHARS: usize = 2_000;

/// Notes that the check `check` ran out of its time, having said `output`, and passed on the same files.
pub(super) fn hung(book: &mut Book, check: &str, output: &str, now: i64) {
    let skip = output.chars().count().saturating_sub(HANGS_CHARS);
    let said = output.chars().skip(skip).collect::<String>().trim().to_owned();
    book.entry(format!("{HANGS}{check}")).or_default().was_chance(said, now);
}

/// The check that `name` of the book stands for, if it is one that hung.
pub(in crate::run::gate) fn hanging(name: &str) -> Option<&str> {
    name.strip_prefix(HANGS)
}

/// What the second runs of a check that named this test showed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::run::gate) struct Known {
    pub(super) passed: u32,
    pub(super) failed: u32,
    /// When the last second run ended.
    pub(super) at: i64,
    /// When the overseer last heard about it.
    pub(super) told: i64,
    /// What it said when it last failed.
    pub(in crate::run::gate) said: String,
    /// What it said the last times it failed by chance, the newest last.
    ways: Vec<String>,
    /// How often in a row its repair excused it.
    pub(super) excused: u32,
    /// The task that repairs it, while one is open.
    pub(in crate::run::gate) repair: Option<Repair>,
    /// How many such tasks there were.
    repairs: u32,
    /// When the last of them landed. What failed before that says nothing about the test any more.
    pub(super) mended: i64,
    /// Main itself fails it.
    pub(super) red: Option<Red>,
}

/// A test that failed on main, with nobody's change in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Red {
    since: i64,
    /// The check it belongs to.
    pub(super) check: String,
    /// What it said there the last time.
    said: String,
    /// What it said there before, where other cases of it failed: by itself a file seldom fails as it does beside
    /// all the others, and main is asked for the file alone.
    #[serde(default)]
    ways: Vec<String>,
    /// How often in a row that check passed since.
    pub(super) passes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::run::gate) struct Repair {
    pub(in crate::run::gate) task: String,
    since: i64,
}

impl Known {
    pub(super) fn fails_for_good(&self) -> bool {
        self.failed >= FAILS_FOR_GOOD && self.passed.saturating_mul(3) < self.failed
    }

    /// Whether main fails it, as far as is known.
    pub(in crate::run::gate) fn is_red(&self) -> bool {
        self.red.as_ref().is_some_and(|red| red.passes == 0)
    }

    /// Whether it failed and passed on the same files.
    fn is_chance(&self) -> bool {
        self.passed > 0 && !self.fails_for_good()
    }

    /// Whether the machine has it repaired by itself.
    pub(super) fn is_repaired(&self) -> bool {
        (self.is_chance() || self.is_red()) && self.repairs < REPAIRS
    }

    /// Whether it needs a repair now. `others`: the tasks it failed with lately.
    pub(in crate::run::gate) fn wants_repair(&self, others: usize) -> bool {
        self.is_repaired()
            && self.repair.is_none()
            && (self.is_red() || self.passed >= REPAIRED_FROM || others.saturating_add(1) >= EVERYBODYS_FROM)
    }

    /// Whether it holds up nobody that it fails with `tasks`, where it said `said`: main fails it too and
    /// says the same, or it is being repaired, chance is the better part of what is known of it, and it
    /// says what it said then. A test that fails by chance can also be broken, and then it says something
    /// else.
    pub(super) fn excuse(&self, name: &str, said: &str, tasks: &[&str], now: i64) -> Option<Excuse> {
        if self.repaired_by_one_of(tasks) {
            return None;
        }
        let repair = self.repair.as_ref().filter(|r| now.saturating_sub(r.since) < EXCUSED_MS);
        let main = self.red.as_ref().is_some_and(|red| {
            now.saturating_sub(red.since) < EXCUSED_MS
                && red.ways.iter().chain([&red.said]).any(|main| same_failure(name, main, said))
        });
        let chance = repair.is_some()
            && self.passed > 0
            && self.passed >= self.failed
            && self.ways.iter().any(|way| alike(name, way, said));
        (main || chance).then(|| Excuse { main, repairs: repair.map(|r| r.task.clone()).into_iter().collect() })
    }

    /// What it said the last time, on main if main fails it.
    pub(in crate::run::gate) fn last_said(&self) -> &str {
        self.red.as_ref().filter(|_| self.is_red()).map_or(&self.said, |red| &red.said)
    }

    /// What it said on main before that, where other cases of it failed.
    pub(in crate::run::gate) fn said_before(&self) -> &[String] {
        self.red.as_ref().filter(|_| self.is_red()).map_or(&[], |red| &red.ways)
    }

    /// Main failed it in the run of `check`, saying `said`.
    pub(super) fn fails_on_main(&mut self, check: &str, said: String, now: i64) {
        let (since, mut ways) = self.red.take().map_or_else(
            || (now, Vec::new()),
            |red| (red.since, red.ways.into_iter().chain([red.said]).collect::<Vec<_>>()),
        );
        ways.retain(|way| *way != said && (cases(way).is_empty() || cases(way) != cases(&said)));
        ways.drain(..ways.len().saturating_sub(WAYS));
        self.red = Some(Red { since, check: check.to_owned(), said, ways, passes: 0 });
        (self.at, self.excused) = (now, 0);
    }

    /// It failed, saying `said`, and passed on the same files.
    pub(super) fn was_chance(&mut self, said: String, now: i64) {
        self.passed = self.passed.saturating_add(1);
        self.excused = 0;
        self.ways.retain(|way| *way != said);
        self.ways.push(said.clone());
        self.ways.drain(..self.ways.len().saturating_sub(WAYS));
        (self.at, self.said) = (now, said);
    }

    pub(in crate::run::gate) fn starts_repair(&mut self, task: &str, now: i64) {
        self.repair = Some(Repair { task: task.to_owned(), since: now });
        self.repairs = self.repairs.saturating_add(1);
        self.at = now;
    }

    /// Its repair is over. When that `landed`, the test is as good as new.
    pub(in crate::run::gate) fn ends_repair(&mut self, landed: bool, now: i64) {
        self.repair = None;
        if landed {
            *self = Self { repairs: self.repairs, told: self.told, mended: now, at: now, ..Self::default() };
        }
    }

    /// Whether it belongs to the repair `task`, and main fails it.
    pub(in crate::run::gate) fn is_red_with(&self, task: &str) -> bool {
        self.is_red() && self.repaired_by_one_of(&[task])
    }

    pub(super) fn repaired_by_one_of(&self, tasks: &[&str]) -> bool {
        self.repair.as_ref().is_some_and(|r| tasks.contains(&r.task.as_str()))
    }
}

/// Why failed tests hold nobody up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Excuse {
    /// Main fails one of them at least.
    pub(super) main: bool,
    /// The tasks that repair them.
    repairs: BTreeSet<String>,
}

impl Excuse {
    pub(super) fn and(mut self, other: Self) -> Self {
        self.main |= other.main;
        self.repairs.extend(other.repairs);
        self
    }

    /// What such tests do, as in "nothing but tests that …".
    pub(super) fn what(&self) -> String {
        let repairs = self.repairs.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
        match (self.main, repairs.is_empty()) {
            (true, true) => "main fails too".to_owned(),
            (true, false) => format!("main fails too, or that fail by chance, and are being repaired ({repairs})"),
            (false, _) => format!("fail by chance and are being repaired ({repairs})"),
        }
    }
}

pub(in crate::run::gate) type Book = BTreeMap<String, Known>;

#[cfg(test)]
#[path = "known_tests.rs"]
mod tests;
