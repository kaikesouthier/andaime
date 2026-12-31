//! Failures by chance. A check that fails with a task's change and passes on main alone is the
//! task's doing, unless the tests that failed did the same with other tasks' changes lately: two
//! changes that have nothing to do with each other seldom break the same test. Such a check runs
//! once more, on the very same files in a checkout of its own, with the tests that failed alone where it can
//! ([`super::again`]). If it passes, the failure was
//! chance: nobody is sent back for it, and the overseer is asked, once a day for each test, to have
//! that test made reliable. If it fails again, the change is to blame as ever, and its agent hears
//! that it was no accident.
//!
//! Where the check can run the files that failed alone, this costs next to nothing, and sending a change back
//! costs its agent an hour. There a failure that nobody else had is tried again as well, unless the change
//! itself wrote in one of these files: a new test that passes only sometimes is its own to mend. Seen live: of 80
//! failed runs of a check of twenty minutes, 58 named only files that the change had not touched.
//!
//! But a test can fail so often that it does twice in a row. One that failed with the work of
//! [`EVERYBODYS_FROM`] other tasks lately is nobody's: when nothing else failed the second time, the
//! overseer is asked about it too, and the task stays in the gate and is checked again, up to
//! [`WAITS`] times, before it is to blame. The same goes for a check that failed on one test the
//! first time and on quite another the second: on the same files, none of them failed twice.
//!
//! A check that ran out of its time before any test failed says nothing about the change either: on a
//! crowded worker the same check takes several times as long. It runs once more too, whoever's it is. One that does so
//! again and again has a test that waits in vain: that is repaired like the tests below. Seen live: one check in twelve
//! of a project stood still for a quarter of an hour, always at the same place, and nobody was asked to see to it.
//!
//! A test that is known to fail by chance is repaired by a task the machine makes ([`super::repair`]).
//! While that is open, a failure of such tests alone holds nobody up, as long as it says what it said
//! when it was chance: it tells nothing about a change, and everybody would pay for it with run after
//! run. The repair itself has to pass them.
//!
//! What main itself fails guards nothing either. When a change was held up and main turns out to fail
//! the same tests, saying the same, then the change is no worse than main and goes on, and the tests are
//! repaired like those above, whether they fail by chance or always. Seen live: three tests that measure
//! their own speed failed on main in seven runs of nine, and next to nothing landed for hours, though
//! the machine knew each time that nobody was to blame.
//!
//! What second runs showed is kept for each test (`chance.<project>` in the store's `meta`). A test
//! known to fail by chance is run again without another task's failure beside it; one that fails
//! every second run too, such as a rule of the project many changes break, no longer is.

mod book;
mod failed;
mod known;
mod main_too;
mod notes;
mod second;
#[cfg(test)]
mod testkit;

pub(super) use book::{change, read_book};
pub(in crate::run) use failed::no_worse;
pub(crate) use failed::reported;
pub(super) use failed::{comparable, failed_lines, seen, unknown};
pub(super) use known::{Book, Known, hanging};
#[cfg(test)]
pub(super) use main_too::REPAIRS;
pub(super) use main_too::{EVERYBODYS, main_failed, main_fails_too, main_passed, passed, repairs, tell_given_up};
pub(super) use second::second_run;

use super::attempt;
use andaime_core::ToolOutput;
use andaime_store::{Level, now_ms};
use failed::{said_of, tests_named, whole_tests};
use known::{EXCUSED_MOST, Excuse, MAIN_MOST};
use notes::listed;
use std::collections::{BTreeMap, BTreeSet};

const HOUR_MS: i64 = 3_600_000;
/// How long another task's failure of the same test counts as a sign of chance.
const ELSEWHERE_MS: i64 = 12 * HOUR_MS;
/// How many of those failures are read, the newest first.
const ELSEWHERE_MOST: u32 = 200;

/// A change that breaks more than this many tests broke something: that is no chance.
pub(super) const MOST_TESTS: usize = 12;

/// So many times a task waits for them, and then its change is to blame.
pub(super) const WAITS: usize = 2;

/// What a failed check comes to.
pub(super) enum Second {
    /// It passed the second time: its output then, and what to note beside the check.
    Passed { out: ToolOutput, note: String },
    /// It failed on nothing but tests that hold nobody up. That is no pass of the check, and must not be
    /// remembered as one. What to note beside it.
    LetThrough(String),
    /// The change is to blame, unless main fails the check too.
    Blame {
        /// What its agent should know besides, if anything.
        why: String,
        /// What failed each time it ran.
        each: BTreeSet<String>,
    },
    /// It failed again, but only on tests that fail with everybody's work, or on other ones than the
    /// first time.
    Everybodys {
        /// Why nobody is blamed.
        why: String,
        /// What failed each time it ran.
        each: BTreeSet<String>,
    },
}

impl Second {
    fn blame(why: impl Into<String>, each: BTreeSet<String>) -> Self {
        Self::Blame { why: why.into(), each }
    }
}

/// What it means for a change that main fails the check it failed.
pub(super) enum OnMain {
    /// It is no worse than main. What to note beside the check.
    LetThrough(String),
    /// It was to repair what still fails. What its agent has to know.
    ToRepair(String),
    /// Main fails some of it, and passed the rest in the same run. What is the change's own.
    Own(String),
    /// It may be worse than main, or nobody can tell: it waits for another main.
    Waits,
}

/// What to note beside the check `check` of the work of `tasks` when nothing failed in `out` but tests that
/// hold nobody up. After [`EXCUSED_MOST`] times in a row main has to show that they still do.
async fn in_repair(
    ctx: &crate::run::RunCtx,
    check: &str,
    tasks: &[&str],
    proves: bool,
    book: &Book,
    out: &ToolOutput,
) -> Option<String> {
    let tests = whole_tests(out);
    if tests.iter().any(|name| book.get(name).is_some_and(|known| known.excused >= EXCUSED_MOST)) {
        return None;
    }
    let said = |name: &String| said_of(&out.content, name);
    let excuse = excused(&tests, tasks, book, said, now_ms()).filter(|e| !(proves && e.main))?;
    change(ctx, |book| {
        for (_, known) in book.iter_mut().filter(|(name, _)| tests.contains(*name)) {
            known.excused = known.excused.saturating_add(1);
        }
    })
    .await;
    Some(let_through(ctx, check, tasks, &excuse, &tests).await)
}

/// Why every one of the failed `tests` holds nobody up, if that is so.
fn excused(
    tests: &BTreeSet<String>,
    tasks: &[&str],
    book: &Book,
    said: impl Fn(&String) -> String,
    now: i64,
) -> Option<Excuse> {
    let one = |name: &String| book.get(name)?.excuse(name, &said(name), tasks, now);
    let all = tests.iter().map(one).collect::<Option<Vec<_>>>()?;
    (!all.is_empty() && all.len() <= MAIN_MOST).then(|| all.into_iter().fold(Excuse::default(), Excuse::and))
}

/// Notes that the check `check` let the work of `tasks` through though these `tests` failed. What to note
/// beside the check.
async fn let_through(
    ctx: &crate::run::RunCtx,
    check: &str,
    tasks: &[&str],
    excuse: &Excuse,
    tests: &BTreeSet<String>,
) -> String {
    let (what, names) = (excuse.what(), listed(tests));
    let title = if excuse.main { "Only tests failed that main fails too" } else { "Only tests in repair failed" };
    let found = format!(
        "The check `{check}` failed with the work of {} on nothing but tests that {what}, so it holds nobody \
         up:\n{names}",
        tasks.join(", ")
    );
    attempt::record_gate_event(ctx, Level::Info, tasks.first().copied().unwrap_or("gate"), title.into(), found).await;
    format!("Passed but for tests that {what}:\n{names}")
}

/// Whether two runs on the same files failed on tests that have none in common: what a change
/// breaks fails each time, while tests that race for something fail in turns.
fn in_turns(first: &BTreeSet<String>, second: &BTreeSet<String>) -> bool {
    !second.is_empty() && second.len() <= MOST_TESTS && first.is_disjoint(second)
}

/// Which of `failed` other tasks' checks failed on lately, with those tasks. What failed before the test
/// was mended does not count.
pub(super) async fn elsewhere(
    ctx: &crate::run::RunCtx,
    tasks: &[&str],
    failed: &BTreeSet<String>,
    book: &Book,
) -> BTreeMap<String, BTreeSet<String>> {
    let since = now_ms().saturating_sub(ELSEWHERE_MS);
    let rows = ctx.store.failed_gate_checks(ctx.run_id, since, ELSEWHERE_MOST).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read which checks failed lately");
        Vec::new()
    });
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (task, reason, at) in rows.iter().filter(|(task, ..)| !tasks.contains(&task.as_str())) {
        for name in tests_named(reason).intersection(failed) {
            if book.get(name).is_none_or(|known| known.mended < *at) {
                found.entry(name.clone()).or_default().insert(task.clone());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests;
