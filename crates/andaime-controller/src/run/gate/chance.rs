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
//! crowded worker the same check takes several times as long. It runs once more too, whoever's it is.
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

#![allow(clippy::result_large_err)]

use super::attempt::{self, AttemptOutcome};
use super::baseline::{self, BaselineCheck, OnTree};
use super::failure::{clip, ran_out_of_time};
use super::guess::{OWN, TWICE};
use super::{GateExec, again};
use crate::run::RunEvent;
use andaime_core::ToolOutput;
use andaime_core::failure::{Names, is_passing_line, names_failure};
use andaime_store::{Level, StoreError, now_ms};
use andaime_tools::has_every_failure;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::sync::Mutex;

const HOUR_MS: i64 = 3_600_000;
/// How long another task's failure of the same test counts as a sign of chance.
const ELSEWHERE_MS: i64 = 12 * HOUR_MS;
/// How many of those failures are read, the newest first.
const ELSEWHERE_MOST: u32 = 200;
/// How long what the second runs of a test showed is remembered.
const KNOWN_MS: i64 = 72 * HOUR_MS;
/// How often the overseer hears about the same test.
const TELL_MS: i64 = 24 * HOUR_MS;
/// A change that breaks more than this many tests broke something: that is no chance.
pub(super) const MOST_TESTS: usize = 12;
/// A test that failed this many second runs, and passed fewer than one in four, is not run again.
const FAILS_FOR_GOOD: u32 = 3;
/// A test that failed with the work of so many other tasks lately is not one task's doing.
const EVERYBODYS_FROM: usize = 3;
/// A test that passed so many second runs, or one and failed with so much other work, is repaired.
const REPAIRED_FROM: u32 = 2;
/// So many tasks try to repair the same test, and then the overseer is asked.
pub(super) const REPAIRS: u32 = 3;
/// How long an open repair keeps a test from holding others up. Later it counts again, repaired or not.
const EXCUSED_MS: i64 = 24 * HOUR_MS;
/// So often in a row an open repair excuses a test. Then the check runs again, to see that it is still chance.
const EXCUSED_MOST: u32 = 5;
/// A test that main failed is no longer one of those when its check passed so often in a row since.
const MAIN_PASSES: u32 = 3;
/// More failed tests than this are not compared with main's.
const MAIN_MOST: usize = 40;
/// So many of the ways a test failed by chance are kept.
const WAYS: usize = 3;
/// What is kept of what a test said when it last failed.
const SAID_BYTES: usize = 900;
/// How many of its cases are named besides.
const CASES_SAID: usize = 12;
/// The cause of an attempt on which only such tests failed, twice, or none of them twice.
pub(super) const EVERYBODYS: &str = "everybodys_tests";
/// So many times a task waits for them, and then its change is to blame.
pub(super) const WAITS: usize = 2;
/// What an agent reads of each failure of its own, and of all of them.
const OWN_LINES: usize = 20;
const OWN_BYTES: usize = 3000;
/// The most bytes of a test's name that are compared.
const NAME_BYTES: usize = 160;

/// What the second runs of a check that named this test showed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Known {
    passed: u32,
    failed: u32,
    /// When the last second run ended.
    at: i64,
    /// When the overseer last heard about it.
    told: i64,
    /// What it said when it last failed.
    pub(super) said: String,
    /// What it said the last times it failed by chance, the newest last.
    ways: Vec<String>,
    /// How often in a row its repair excused it.
    excused: u32,
    /// The task that repairs it, while one is open.
    pub(super) repair: Option<Repair>,
    /// How many such tasks there were.
    repairs: u32,
    /// When the last of them landed. What failed before that says nothing about the test any more.
    mended: i64,
    /// Main itself fails it.
    red: Option<Red>,
}

/// A test that failed on main, with nobody's change in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Red {
    since: i64,
    /// The check it belongs to.
    check: String,
    /// What it said there the last time.
    said: String,
    /// What it said there before, where other cases of it failed: by itself a file seldom fails as it does beside
    /// all the others, and main is asked for the file alone.
    #[serde(default)]
    ways: Vec<String>,
    /// How often in a row that check passed since.
    passes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Repair {
    pub(super) task: String,
    since: i64,
}

impl Known {
    fn fails_for_good(&self) -> bool {
        self.failed >= FAILS_FOR_GOOD && self.passed.saturating_mul(3) < self.failed
    }

    /// Whether main fails it, as far as is known.
    pub(super) fn is_red(&self) -> bool {
        self.red.as_ref().is_some_and(|red| red.passes == 0)
    }

    /// Whether it failed and passed on the same files.
    fn is_chance(&self) -> bool {
        self.passed > 0 && !self.fails_for_good()
    }

    /// Whether the machine has it repaired by itself.
    fn is_repaired(&self) -> bool {
        (self.is_chance() || self.is_red()) && self.repairs < REPAIRS
    }

    /// Whether it needs a repair now. `others`: the tasks it failed with lately.
    pub(super) fn wants_repair(&self, others: usize) -> bool {
        self.is_repaired()
            && self.repair.is_none()
            && (self.is_red() || self.passed >= REPAIRED_FROM || others.saturating_add(1) >= EVERYBODYS_FROM)
    }

    /// Whether it holds up nobody that it fails with `tasks`, where it said `said`: main fails it too and
    /// says the same, or it is being repaired, chance is the better part of what is known of it, and it
    /// says what it said then. A test that fails by chance can also be broken, and then it says something
    /// else.
    fn excuse(&self, name: &str, said: &str, tasks: &[&str], now: i64) -> Option<Excuse> {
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
    pub(super) fn last_said(&self) -> &str {
        self.red.as_ref().filter(|_| self.is_red()).map_or(&self.said, |red| &red.said)
    }

    /// What it said on main before that, where other cases of it failed.
    pub(super) fn said_before(&self) -> &[String] {
        self.red.as_ref().filter(|_| self.is_red()).map_or(&[], |red| &red.ways)
    }

    /// Main failed it in the run of `check`, saying `said`.
    fn fails_on_main(&mut self, check: &str, said: String, now: i64) {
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
    fn was_chance(&mut self, said: String, now: i64) {
        self.passed = self.passed.saturating_add(1);
        self.excused = 0;
        self.ways.retain(|way| *way != said);
        self.ways.push(said.clone());
        self.ways.drain(..self.ways.len().saturating_sub(WAYS));
        (self.at, self.said) = (now, said);
    }

    pub(super) fn starts_repair(&mut self, task: &str, now: i64) {
        self.repair = Some(Repair { task: task.to_owned(), since: now });
        self.repairs = self.repairs.saturating_add(1);
        self.at = now;
    }

    /// Its repair is over. When that `landed`, the test is as good as new.
    pub(super) fn ends_repair(&mut self, landed: bool, now: i64) {
        self.repair = None;
        if landed {
            *self = Self { repairs: self.repairs, told: self.told, mended: now, at: now, ..Self::default() };
        }
    }

    fn repaired_by_one_of(&self, tasks: &[&str]) -> bool {
        self.repair.as_ref().is_some_and(|r| tasks.contains(&r.task.as_str()))
    }
}

/// Why failed tests hold nobody up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Excuse {
    /// Main fails one of them at least.
    main: bool,
    /// The tasks that repair them.
    repairs: BTreeSet<String>,
}

impl Excuse {
    fn and(mut self, other: Self) -> Self {
        self.main |= other.main;
        self.repairs.extend(other.repairs);
        self
    }

    /// What such tests do, as in "nothing but tests that …".
    fn what(&self) -> String {
        let repairs = self.repairs.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
        match (self.main, repairs.is_empty()) {
            (true, true) => "main fails too".to_owned(),
            (true, false) => format!("main fails too, or that fail by chance, and are being repaired ({repairs})"),
            (false, _) => format!("fail by chance and are being repaired ({repairs})"),
        }
    }
}

pub(super) type Book = BTreeMap<String, Known>;

/// Second runs take minutes and end side by side: each changes what the others left.
static WRITES: Mutex<()> = Mutex::const_new(());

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

/// Runs the check `req` again on the files it just failed on (`req.base_commit` and its tree) when
/// its output `out` looks like a failure by chance. `tasks` are those whose changes are in these
/// files; `passes` judges the second output as the first was judged. When the check also `proves` the
/// task done, it has to pass, whatever main does.
///
/// # Errors
/// The outcome of a second run that got no verdict because the run stops or the worker is gone.
pub(super) async fn second_run(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    tasks: &[&str],
    proves: bool,
    out: &ToolOutput,
    passes: impl Fn(&ToolOutput) -> bool,
) -> Result<Second, AttemptOutcome> {
    let failed = tests_named(&out.content);
    let late = failed.is_empty() && ran_out_of_time(out);
    if !(req.info.checkout_commit && req.info.verify_checkout) || (failed.is_empty() && !late) {
        return Ok(Second::blame("", failed));
    }
    if late {
        return after_time_ran_out(ctx, exec, req, tasks, passes).await;
    }
    let subject = tasks.first().copied().unwrap_or("gate");
    let book = read_book(ctx).await;
    let said = |name: &String| said_of(&out.content, name);
    if let Some(note) = in_repair(ctx, req.name, tasks, proves, &book, out).await {
        return Ok(Second::LetThrough(note));
    }
    // A file and each test that failed in it are named, and are one thing that broke.
    let broke = whole_tests(out).len();
    if (if broke == 0 { failed.len() } else { broke }) > MOST_TESTS {
        return Ok(Second::blame("", failed));
    }
    let elsewhere = elsewhere(ctx, tasks, &failed, &book).await;
    let by_chance: BTreeSet<&String> = failed
        .iter()
        .filter(|name| match book.get(*name) {
            // What is to repair it has to show that it is reliable now.
            Some(known) if known.repaired_by_one_of(tasks) || known.fails_for_good() => false,
            Some(known) if known.passed > 0 => true,
            _ => elsewhere.contains_key(*name),
        })
        .collect();
    let own: BTreeSet<&String> = failed.iter().filter(|name| !by_chance.contains(name)).collect();
    // What failed for others too, and what of the change's own `counts`.
    let parted = |counts: &dyn Fn(&String) -> bool| {
        let shared = shared_note(&by_chance, &elsewhere);
        let own: BTreeSet<&String> = own.iter().copied().filter(|name| counts(name)).collect();
        let own = if shared.is_empty() || own.is_empty() { String::new() } else { own_note(&out.content, &own) };
        shared + &own
    };
    let only = again::files(ctx, req.command, out, req.base_commit).await;
    if !own.is_empty() {
        // One test of the change's own is enough to fail the check again. One that always failed again may be
        // too much for a worker that runs all the others beside it, and main is asked for its file alone: so
        // is the change. Seen live: a test failed in half of all runs, main passed it by itself, and each
        // change in turn took the blame.
        let to_repair = own.iter().filter_map(|name| book.get(*name)).any(|k| k.repaired_by_one_of(tasks));
        let own_whole: Vec<String> = whole_tests(out).into_iter().filter(|name| own.contains(name)).collect();
        let mains = !own_whole.is_empty() && own_whole.iter().all(|name| book.get(name).is_some_and(Known::is_red));
        let worth_it = match &only {
            // Of several changes one may have broken its own test. What fails beside it is not that one's then,
            // and which of them it was shows sooner. Beside a test of main's the others may have failed by chance.
            Some(files) if !(proves || to_repair) => {
                mains || tasks.len() > 1 || wrote_elsewhere(ctx, tasks, files).await
            }
            _ => false,
        };
        if !worth_it {
            return Ok(Second::blame(parted(&|_| true), failed));
        }
    }

    tracing::info!(check = req.name, ?tasks, ?failed, own = own.len(), "a check failed: what failed runs again");
    let (short, only) = (only.is_some(), only.unwrap_or_default());
    let Some(mut again) = once_more(ctx, exec, req, &only).await? else {
        return Ok(Second::blame(parted(&|_| true), failed));
    };
    // Main is asked next, on a worker that has everything at hand by then. Seen live: a test failed in the 15 to 50
    // seconds that a first run takes, main passed it in the 5 of the next one, and nobody's work got one of those.
    // So one that failed for others as well gets it too.
    let mut times = 2;
    let others_too = |name: &String| elsewhere.contains_key(name) || book.get(name).is_some_and(|k| k.passed > 0);
    let still = whole_tests(&again);
    if short && !passes(&again) && !still.is_empty() && still.iter().all(others_too) {
        let (dir, exec_prefix) = (format!("{}b", req.dir), format!("{}b", req.exec_prefix));
        let warm = BaselineCheck { dir: &dir, exec_prefix: &exec_prefix, ..*req };
        if let Some(third) = once_more(ctx, exec, &warm, &only).await? {
            (again, times) = (third, 3);
        }
    }
    let now = now_ms();
    if !passes(&again) {
        let still = tests_named(&again.content);
        // Seen live: a test failed by chance with six groups, and each time beside one that main fails. Nobody heard
        // that it had passed the second time, and so nobody repaired it.
        let passed_then: Vec<String> = failed_lines(&again).map_or_else(Vec::new, |_| {
            whole_tests(out).difference(&whole_tests(&again)).filter(|name| !still.contains(*name)).cloned().collect()
        });
        let book = change(ctx, |book| {
            for name in failed.intersection(&still) {
                let known = book.entry(name.clone()).or_default();
                known.failed = known.failed.saturating_add(1);
                (known.at, known.said) = (now, said(name));
            }
            for name in &passed_then {
                book.entry(name.clone()).or_default().was_chance(said(name), now);
            }
            book.clone()
        })
        .await;
        // By chance it failed more the first time. A file of which other cases failed then is another matter.
        let elsewhere_in_it = |name: &&String| other_cases(name, &said(name), &said_of(&again.content, name));
        if !failed.intersection(&still).any(|name| elsewhere_in_it(&name))
            && let Some(note) = in_repair(ctx, req.name, tasks, proves, &book, &again).await
        {
            return Ok(Second::LetThrough(note));
        }
        let mut others = self::elsewhere(ctx, tasks, &still, &book).await;
        let each: BTreeSet<String> = failed.intersection(&still).cloned().collect();
        let turns = in_turns(&failed, &still);
        if !turns && !everybodys(&still, &others, &book) {
            let parted = if own.is_empty() { String::new() } else { parted(&|name| still.contains(name)) };
            return Ok(Second::blame(parted + &twice_note(&failed, &still, times), each));
        }
        let mut all = still.clone();
        if turns {
            all.extend(failed.iter().cloned());
            others.extend(elsewhere);
        }
        let untold = change(ctx, |book| hears_now(book, &all, now)).await;
        // One name a line, as the check wrote it: the next one that fails is compared with these.
        let lines = |names: &BTreeSet<String>| names.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
        let (check, of) = (req.name, tasks.join(", "));
        let (title, found) = if turns {
            let found = format!(
                "The check `{check}` failed twice with the work of {of}, on the very same files, but on other tests \
                 each time. First on:\n{}\nThen on:\n{}",
                lines(&failed),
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
        let title = title.to_owned();
        attempt::record_gate_event(ctx, Level::Info, subject, title, found.clone()).await;
        if untold {
            let reason = format!("{found}{}", ask(&all, &others));
            ctx.emit(RunEvent::Escalation { agent: "gate".into(), reason });
        }
        let why = format!("{found}\n\nNobody is to blame for that. It is checked again.");
        return Ok(Second::Everybodys { why, each });
    }

    let untold = change(ctx, |book| {
        for name in &failed {
            book.entry(name.clone()).or_default().was_chance(said(name), now);
        }
        hears_now(book, &failed, now)
    })
    .await;
    let names = listed(&failed);
    let found = format!(
        "The check `{}` failed with the work of {} and passed on the very same files right after. What failed:\n{names}",
        req.name,
        tasks.join(", ")
    );
    attempt::record_gate_event(ctx, Level::Info, subject, "A check failed by chance".into(), found.clone()).await;
    if untold {
        ctx.emit(RunEvent::Escalation { agent: "gate".into(), reason: format!("{found}{}", ask(&failed, &elsewhere)) });
    }
    Ok(Second::Passed {
        out: again,
        note: format!("Failed by chance, and passed when it ran again. What failed:\n{names}"),
    })
}

/// Whether each of `tasks` is known to have changed other files than `files`.
async fn wrote_elsewhere(ctx: &crate::run::RunCtx, tasks: &[&str], files: &[String]) -> bool {
    for task in tasks {
        let changed = match ctx.store.task(task).await {
            Ok(Some(task)) => task.data.actual_files,
            _ => return false,
        };
        if changed.is_empty() || files.iter().any(|file| changed.contains(file)) {
            return false;
        }
    }
    true
}

/// The output of the check on the same files in a checkout of its own, or none if it got no verdict. `only`:
/// the test files that run, or none for all of the check.
async fn once_more(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    only: &[String],
) -> Result<Option<ToolOutput>, AttemptOutcome> {
    let ran = baseline::run_on_tree(ctx, exec, req, only).await;
    // Best effort: the worker's sweep takes what this leaves.
    let _ = super::settle::enqueue_dir_clean(ctx, req.worker, req.dir).await;
    match ran? {
        OnTree::Ran(again) => Ok(Some(again)),
        OnTree::Unavailable(why) => {
            tracing::warn!(check = req.name, %why, "the second run of a check got no verdict");
            Ok(None)
        }
    }
}

/// What a check comes to that ran out of its time before any test failed: one more run tells whether
/// the worker was too busy for it or the change makes it hang.
async fn after_time_ran_out(
    ctx: &crate::run::RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    tasks: &[&str],
    passes: impl Fn(&ToolOutput) -> bool,
) -> Result<Second, AttemptOutcome> {
    tracing::info!(check = req.name, ?tasks, "a check ran out of its time: it runs again");
    let Some(again) = once_more(ctx, exec, req, &[]).await? else {
        return Ok(Second::blame("", BTreeSet::new()));
    };
    if passes(&again) {
        let found = format!(
            "The check `{}` ran out of its {} s with the work of {} and passed on the very same files right after.",
            req.name,
            req.timeout_secs,
            tasks.join(", ")
        );
        let subject = tasks.first().copied().unwrap_or("gate");
        attempt::record_gate_event(ctx, Level::Info, subject, "A check ran out of its time by chance".into(), found)
            .await;
        return Ok(Second::Passed { out: again, note: "Ran out of its time, and passed when it ran again.".into() });
    }
    if ran_out_of_time(&again) {
        let why = "\n\nIt ran twice on the same files and ran out of its time both times: this is no accident.";
        return Ok(Second::blame(why, BTreeSet::new()));
    }
    let then = tests_named(&again.content);
    let what = if then.is_empty() { ".".to_owned() } else { format!(" on:\n{}", listed(&then)) };
    let why = format!("\n\nIt ran again on the same files, and did not run out of its time then but failed{what}");
    Ok(Second::blame(why, BTreeSet::new()))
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

/// Notes what main failed in a run of the check `check` that ended with `output`. The overseer hears of
/// those that the machine does not have repaired by itself.
pub(super) async fn main_failed(ctx: &crate::run::RunCtx, check: &str, out: &ToolOutput) {
    let tests = whole_tests(out);
    if tests.is_empty() || tests.len() > MAIN_MOST {
        return;
    }
    let now = now_ms();
    let untold = change(ctx, |book| {
        for name in &tests {
            book.entry(name.clone()).or_default().fails_on_main(check, said_of(&out.content, name), now);
        }
        hears_now(book, &tests, now)
    })
    .await;
    tracing::info!(check, ?tests, "main fails these tests by itself");
    if untold {
        let reason = format!(
            "Main itself fails tests of the check `{check}`, and the machine's own repairs of them did not help:\n{}\n\n\
             They hold nobody up for a day; then nothing lands any more. Unless a task for it is open, add one that \
             finds out why they fail and ends that.",
            listed(&tests)
        );
        ctx.emit(RunEvent::Escalation { agent: "gate".into(), reason });
    }
}

/// Main passes the check on which these tests failed with somebody's work.
pub(super) async fn main_passed(ctx: &crate::run::RunCtx, tests: &BTreeSet<String>) {
    if !tests.is_empty() {
        change(ctx, |book| book.iter_mut().filter(|(n, _)| tests.contains(*n)).for_each(|(_, known)| known.red = None))
            .await;
    }
}

/// The check `check` passed at its first try: what main failed of it may be over.
pub(super) async fn passed(ctx: &crate::run::RunCtx, check: &str) {
    change(ctx, |book| {
        for known in book.values_mut() {
            if let Some(red) = known.red.as_mut().filter(|red| red.check == check) {
                red.passes = red.passes.saturating_add(1);
                if red.passes >= MAIN_PASSES {
                    known.red = None;
                }
            }
        }
    })
    .await;
}

/// What becomes of the work of `tasks`, on which the check `check` ended with `output` and failed `each`
/// time on these tests, now that main fails the check too. Nothing in `each`: it ran once, and all that failed counts.
pub(super) async fn main_fails_too(
    ctx: &crate::run::RunCtx,
    check: &str,
    tasks: &[&str],
    out: &ToolOutput,
    each: &BTreeSet<String>,
) -> OnMain {
    // What is seen of a long report failed, though more may have.
    let (seen, all) = lines_that_failed(out);
    let counts = |name: &String| each.is_empty() || each.contains(name);
    let tests: BTreeSet<String> = seen.into_iter().filter_map(comparable).filter(counts).collect();
    let book = read_book(ctx).await;
    let own: BTreeSet<String> =
        tests.iter().filter(|name| book.get(*name).is_some_and(|k| k.repaired_by_one_of(tasks))).cloned().collect();
    if !own.is_empty() {
        return OnMain::ToRepair(format!(
            "\n\nMain fails too. But these are tests your task is to repair, and with your work they still \
             fail:\n{}",
            listed(&own)
        ));
    }
    let excuse = excused(&tests, tasks, &book, |name| said_of(&out.content, name), now_ms());
    let Some(excuse) = excuse.filter(|_| all) else {
        return ours(&tests, &book).map_or(OnMain::Waits, OnMain::Own);
    };
    change(ctx, |book| book.iter_mut().filter(|(n, _)| tests.contains(*n)).for_each(|(_, known)| known.excused = 0))
        .await;
    OnMain::LetThrough(let_through(ctx, check, tasks, &excuse, &tests).await)
}

/// Which of the failed `tests` main does not fail, where it fails others of them: the check went on after those,
/// so main passed these.
///
/// Seen live: three changes failed a test of theirs and one that main fails too. All three waited for another main,
/// failed the same there, and waited again. And four groups of seven waited, for their reports were so long that more
/// might have failed than was seen in them.
fn ours(tests: &BTreeSet<String>, book: &Book) -> Option<String> {
    let (theirs, ours): (BTreeSet<String>, BTreeSet<String>) =
        tests.iter().cloned().partition(|name| book.get(name).is_some_and(Known::is_red));
    (!theirs.is_empty() && !ours.is_empty()).then(|| {
        format!(
            "\n\nMain fails some of this too, and that holds nobody up:\n{}\n\n{OWN}{}",
            listed(&theirs),
            listed(&ours)
        )
    })
}

/// Which of `tasks` was to repair one of the tests that `report` names.
pub(super) async fn repairs(ctx: &crate::run::RunCtx, tasks: &[&str], report: &str) -> Option<usize> {
    let book = read_book(ctx).await;
    let named = tests_named(report);
    let known: Vec<&Known> = named.iter().filter_map(|name| book.get(name)).collect();
    tasks.iter().position(|task| known.iter().any(|k| k.repaired_by_one_of(&[task])))
}

/// Whether a test of main failed as it does with a change: it said the same, or the same case in it failed. A
/// check shows a piece of a long report, and seldom the same one. Seen live: main and each change in turn had
/// their connection refused in the same two cases, one in ten said so in words that are alike, and the others
/// waited for another main.
fn same_failure(name: &str, main: &str, said: &str) -> bool {
    alike(name, main, said) || !cases(main).is_disjoint(&cases(said))
}

/// Whether a file that failed twice failed on other cases each time, and said something else.
///
/// Seen live: a change broke one case of a file. Run by itself that file failed on another case, for the list of the
/// files to run was in its way, and it did on main too. So the change landed, and main failed for hours.
fn other_cases(name: &str, first: &str, second: &str) -> bool {
    let (one, other) = (cases(first), cases(second));
    !one.is_empty() && !other.is_empty() && one.is_disjoint(&other) && !alike(name, first, second)
}

/// The cases that failed in what was said of a file.
fn cases(said: &str) -> BTreeSet<String> {
    said.lines().skip(1).filter_map(|line| case_of(line.trim())).collect()
}

/// The case that a line below the name of a failed test tells of: the runner's word for it, or a frame in it.
fn case_of(line: &str) -> Option<String> {
    if let Some((_, function)) = line.rsplit_once(", in ").filter(|_| line.starts_with("File ")) {
        return function.starts_with("test").then(|| comparable(function)).flatten();
    }
    let named = ["ERROR: ", "FAIL: "].into_iter().find_map(|word| line.strip_prefix(word));
    let named = named.or_else(|| says_a_test_failed(line).then_some(line))?;
    comparable(named.split(" (").next().unwrap_or(named))
}

/// Whether a test that failed twice said the same: three in five of the words that either has are in
/// both. Its own name and what every failed run says do not count, and saying nothing is not the same.
fn alike(name: &str, one: &str, other: &str) -> bool {
    let words = |text: &str| -> BTreeSet<String> {
        let words = text.split(|c: char| !c.is_alphabetic()).map(str::to_ascii_lowercase);
        words.filter(|w| w.chars().count() > 2 && !COMMON.contains(&w.as_str())).collect()
    };
    let own = words(name);
    let [one, other] = [one, other].map(|text| words(text).difference(&own).cloned().collect::<BTreeSet<_>>());
    let both = one.intersection(&other).count();
    both > 0 && both.saturating_mul(5) >= one.union(&other).count().saturating_mul(3)
}

/// Whether two runs on the same files failed on tests that have none in common: what a change
/// breaks fails each time, while tests that race for something fail in turns.
fn in_turns(first: &BTreeSet<String>, second: &BTreeSet<String>) -> bool {
    !second.is_empty() && second.len() <= MOST_TESTS && first.is_disjoint(second)
}

/// Whether every one of `failed` failed with the work of so many `others` that it is no task's.
fn everybodys(failed: &BTreeSet<String>, others: &BTreeMap<String, BTreeSet<String>>, book: &Book) -> bool {
    let nobodys = |name: &String| {
        others.get(name).is_some_and(|tasks| tasks.len() >= EVERYBODYS_FROM)
            && !book.get(name).is_some_and(Known::fails_for_good)
    };
    !failed.is_empty() && failed.len() <= MOST_TESTS && failed.iter().all(nobodys)
}

/// Whether the overseer has not heard for a day about one of these tests that the machine does not have
/// repaired by itself. It hears now.
fn hears_now(book: &mut Book, names: &BTreeSet<String>, now: i64) -> bool {
    let mut untold = false;
    for name in names {
        let known = book.entry(name.clone()).or_default();
        if known.is_repaired() {
            continue;
        }
        if now.saturating_sub(known.told) >= TELL_MS {
            (known.told, known.at) = (now, now);
            untold = true;
        }
    }
    untold
}

/// What the overseer is asked to do about tests that fail by chance.
fn ask(failed: &BTreeSet<String>, elsewhere: &BTreeMap<String, BTreeSet<String>>) -> String {
    let others: BTreeSet<&str> = failed.iter().filter_map(|n| elsewhere.get(n)).flatten().map(String::as_str).collect();
    let too = if others.is_empty() {
        String::new()
    } else {
        format!(" It failed the same way with {} lately.", others.into_iter().collect::<Vec<_>>().join(", "))
    };
    format!(
        "\n{too} Nobody is sent back for it, but every such failure costs a whole run of the checks, and \
         it hides real ones. Unless a task for it is open, add one that makes these tests reliable: find what they \
         share or race for (a folder two of them build in, a port, a time limit, an order), end that, and show it \
         with several runs in a row. Do not switch the tests off."
    )
}

/// What a change's agent hears when some, not all, of what failed also failed for others.
fn shared_note(by_chance: &BTreeSet<&String>, elsewhere: &BTreeMap<String, BTreeSet<String>>) -> String {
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
fn own_note(output: &str, own: &BTreeSet<&String>) -> String {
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
fn excerpt(output: &str, own: &BTreeSet<&String>, max: usize) -> (String, BTreeSet<String>) {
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
fn twice_note(first: &BTreeSet<String>, second: &BTreeSet<String>, times: u8) -> String {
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

fn listed(names: &BTreeSet<String>) -> String {
    names.iter().take(MOST_TESTS).map(|n| format!("- {n}")).collect::<Vec<_>>().join("\n")
}

/// The tests a failed command's output names, in a form two runs share: their numbers (a line, a
/// duration, an exit code) are left out. Without a line that names a test, the assertions and
/// errors stand in for it.
fn tests_named(output: &str) -> BTreeSet<String> {
    let mut named = [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()];
    let [tests, failures, errors] = &mut named;
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty() && !is_passing_line(l)) {
        let Some(names) = names_failure(line) else { continue };
        let Some(name) = comparable(line) else { continue };
        let group = match names {
            Names::Failure if says_a_test_failed(line) => &mut *tests,
            Names::Failure => &mut *failures,
            Names::Error => &mut *errors,
        };
        group.insert(name);
    }
    named.into_iter().find(|group| !group.is_empty()).unwrap_or_default()
}

/// The failed tests an output names, without those that stand below another, as [`failed_lines`] has them.
fn whole_tests(out: &ToolOutput) -> BTreeSet<String> {
    failed_lines(out).unwrap_or_default().into_iter().filter_map(comparable).collect()
}

/// The failed tests a gate's report names: each in the form two reports share, with its line. A list of tests
/// has them without their numbers; a line that has them is worth more to whoever looks for the test.
pub(crate) fn reported(report: &str) -> BTreeMap<String, String> {
    let lines: Vec<&str> = report.lines().map(|line| line.strip_prefix("- ").unwrap_or(line)).collect();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for line in failed_lines(&ToolOutput::ok(lines.join("\n"))).unwrap_or_default() {
        let Some(name) = comparable(line) else { continue };
        let known = found.entry(name).or_insert_with(|| line.to_owned());
        if known.contains('#') {
            line.clone_into(known);
        }
    }
    found
}

/// Whether every test that failed in `out` did so in what is told of another run, too.
pub(in crate::run) fn no_worse(out: &ToolOutput, theirs: &str) -> bool {
    let mine = whole_tests(out);
    !mine.is_empty() && mine.is_subset(&whole_tests(&ToolOutput::ok(theirs)))
}

/// The lines of an output that name a failed test, without those that stand below another: a runner that
/// names a file and what failed in it says so once for the file, and what is said of the file has the rest.
/// `None` for an output that was cut so short that a failure may be missing, or that names one no other run
/// can be compared with: that may be what matters.
pub(super) fn failed_lines(out: &ToolOutput) -> Option<Vec<&str>> {
    let (tests, all) = lines_that_failed(out);
    all.then_some(tests)
}

/// The failed tests of `out` that nothing is known of, each by its line: none that failed by chance before, or on
/// main. Others may have failed too.
pub(super) async fn unknown<'a>(ctx: &crate::run::RunCtx, out: &'a ToolOutput) -> Vec<&'a str> {
    let book = read_book(ctx).await;
    let new = |line: &&str| comparable(line).is_some_and(|name| !book.contains_key(&name));
    lines_that_failed(out).0.into_iter().filter(new).collect()
}

/// The lines of an output that name a failed test, as [`failed_lines`] has them, though more may have failed.
pub(super) fn seen(out: &ToolOutput) -> Vec<&str> {
    lines_that_failed(out).0
}

/// What [`failed_lines`] has, and whether that is all.
fn lines_that_failed(out: &ToolOutput) -> (Vec<&str>, bool) {
    let mut tests = Vec::new();
    let mut above: Option<usize> = None;
    let mut all = !out.truncated || has_every_failure(&out.content);
    for line in out.content.lines().filter(|l| !l.trim().is_empty()) {
        let deep = line.len() - line.trim_start().len();
        if above.is_some_and(|above| deep > above) {
            continue;
        }
        let test = line.trim();
        let fails = !is_passing_line(line) && names_failure(test).is_some() && says_a_test_failed(test);
        above = fails.then_some(deep);
        match comparable(test).filter(|_| fails) {
            Some(_) => tests.push(test),
            // A test without a name to compare it by. `FAILED (failures=1)` only counts those above it.
            None if fails && !test.starts_with("FAILED") && !test.starts_with("test result") => all = false,
            None => {}
        }
    }
    (tests, all)
}

/// What `output` says of the test `name`: the start of it, and the cases in it that failed further down.
fn said_of(output: &str, name: &String) -> String {
    let mut said = excerpt(output, &BTreeSet::from([name]), SAID_BYTES).0.trim().to_owned();
    let mut told: BTreeSet<String> = said.lines().skip(1).filter_map(|line| case_of(line.trim())).collect();
    let mut deep = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let at = line.len() - line.trim_start().len();
        if deep.is_none_or(|deep| at <= deep) {
            deep = comparable(line.trim()).filter(|named| named == name).map(|_| at);
        } else if let Some(case) = case_of(line.trim())
            && told.len() < CASES_SAID
            && told.insert(case.clone())
        {
            said.push_str("\n  FAIL: ");
            said.push_str(&case);
        }
    }
    said
}

/// Whether a line that names a failure is a runner's own word about a test (`FAIL: name`,
/// `test name ... FAILED`, `not ok 3 - name`, `✗ name`), rather than what an assertion said.
fn says_a_test_failed(line: &str) -> bool {
    line.starts_with("FAIL")
        || line.starts_with("not ok")
        || line.starts_with(['✗', '✘', '✕'])
        || line.ends_with("FAILED")
        || line.contains(" FAILED ")
}

/// `line` without its numbers and without what pytest adds after a test's name; `None` when no
/// word in it says which test it was (`FAILED (failures=1)`).
fn comparable(line: &str) -> Option<String> {
    let line = if line.starts_with("FAILED ") { line.split(" - ").next().unwrap_or(line) } else { line };
    let mut name = String::with_capacity(line.len().min(NAME_BYTES));
    for c in line.chars() {
        let c = if c.is_ascii_digit() { '#' } else { c };
        if !(c == '#' && name.ends_with('#')) {
            name.push(c);
        }
    }
    let telling = name
        .split(|c: char| !c.is_alphabetic())
        .any(|word| word.chars().count() > 2 && !COMMON.contains(&word.to_ascii_lowercase().as_str()));
    telling.then(|| clip(&name, NAME_BYTES).to_owned())
}

/// Words every failed run has, whichever test failed.
const COMMON: [&str; 34] = [
    "fail",
    "failed",
    "failure",
    "failures",
    "error",
    "errors",
    "test",
    "tests",
    "suite",
    "suites",
    "file",
    "files",
    "result",
    "results",
    "passed",
    "pass",
    "skipped",
    "ignored",
    "measured",
    "filtered",
    "out",
    "exit",
    "code",
    "total",
    "and",
    "the",
    "with",
    "traceback",
    "most",
    "recent",
    "call",
    "last",
    "assertionerror",
    "summary",
];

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

fn book_key(ctx: &crate::run::RunCtx) -> String {
    format!("chance.{}", ctx.settings.project)
}

async fn stored_book(ctx: &crate::run::RunCtx) -> Result<Book, StoreError> {
    let text = ctx.store.meta(&book_key(ctx)).await?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

pub(super) async fn read_book(ctx: &crate::run::RunCtx) -> Book {
    stored_book(ctx).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read which tests fail by chance");
        Book::new()
    })
}

/// Changes the book as it is now, and stores it. One that cannot be read stays as it is.
pub(super) async fn change<T>(ctx: &crate::run::RunCtx, with: impl FnOnce(&mut Book) -> T) -> T {
    let _one = WRITES.lock().await;
    match stored_book(ctx).await {
        Ok(mut book) => {
            let before = book.clone();
            let out = with(&mut book);
            if book != before {
                write_book(ctx, book).await;
            }
            out
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not read which tests fail by chance");
            with(&mut Book::new())
        }
    }
}

/// Stores the book without what is too old.
async fn write_book(ctx: &crate::run::RunCtx, mut book: Book) {
    let now = now_ms();
    book.retain(|_, known| known.repair.is_some() || now.saturating_sub(known.at) < KNOWN_MS);
    let text = match serde_json::to_string(&book) {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(error = %e, "could not write down which tests fail by chance");
            return;
        }
    };
    if let Err(e) = ctx.store.set_meta(&book_key(ctx), &text).await {
        tracing::warn!(error = %e, "could not store which tests fail by chance");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(output: &str) -> Vec<String> {
        tests_named(output).into_iter().collect()
    }

    #[test]
    fn the_same_test_has_the_same_name_in_two_runs() {
        let a = "PASS: tests/test_a.py\nFAIL: tests/test_panel.py (exit 1)\n  FAIL: test_render (tests.test_panel.Panel)\n  \
                 Traceback (most recent call last):\n  AssertionError: 1 != 0 : the build took 31.2 s\n  FAILED (failures=1)";
        let b =
            "FAIL: tests/test_panel.py (exit 5)\n  FAIL: test_render (tests.test_panel.Panel)\n  FAILED (failures=2)";
        assert_eq!(names(a), names(b));
        assert_eq!(names(a), ["FAIL: test_render (tests.test_panel.Panel)", "FAIL: tests/test_panel.py (exit #)"]);
        // As pytest, cargo and TAP write it.
        assert_eq!(
            names("FAILED tests/test_x.py::test_y - assert 5 == 6"),
            names("FAILED tests/test_x.py::test_y - assert 7 == 6")
        );
        assert_eq!(
            names("test shop::adds_up ... FAILED\ntest result: FAILED. 3 passed; 1 failed; 0 ignored"),
            ["test shop::adds_up ... FAILED"]
        );
        assert_eq!(names("ok 2 - opens\nnot ok 3 - closes the menu"), ["not ok # - closes the menu"]);
    }

    #[test]
    fn what_says_no_test_is_no_name() {
        assert!(names("FAILED (failures=1)\nTraceback (most recent call last):").is_empty());
        assert!(names("everything is fine").is_empty());
        // Without a test's name, what the compiler said stands in for it.
        assert_eq!(names("error[E0308]: mismatched types\n[exit code: 101]"), ["error[E#]: mismatched types"]);
    }

    #[test]
    fn a_test_in_repair_is_excused_for_chance_and_for_nothing_else() {
        let name = "FAIL: tests/test_login.py (exit #)";
        let late = |secs: u32| {
            format!(
                "FAIL: tests/test_login.py (exit 1)\n  ERROR: setUpClass (tests.test_login.TestLogin)\n  Traceback (most \
                 recent call last):\n  RuntimeError: the server on port 4{secs} did not become ready within {secs}s"
            )
        };
        let broken = "FAIL: tests/test_login.py (exit 1)\n  FAIL: test_code (tests.test_login.TestLogin)\n  Traceback \
                      (most recent call last):\n  AssertionError: 500 != 200 : a wrong code is not refused";
        let mut known = Known::default();
        known.was_chance(late(90), 0);
        known.starts_repair("T-9", 0);
        let excused = |known: &Known, said: &str, now| {
            let excuse = known.excuse(name, said, &["T-1"], now)?;
            assert!(!excuse.main);
            excuse.repairs.into_iter().next()
        };
        assert_eq!(excused(&known, &late(120), 1).as_deref(), Some("T-9"));
        assert_eq!(excused(&known, broken, 1), None, "it says something else");
        assert_eq!(excused(&known, "FAIL: tests/test_login.py (exit 1)", 1), None, "it does not say why");
        assert_eq!(excused(&known, &late(90), EXCUSED_MS), None, "not for ever");
        assert_eq!(known.excuse(name, &late(90), &["T-1", "T-9"], 1), None, "its repair has to pass it");
        assert_eq!(
            excused(&Known { failed: 2, ..known.clone() }, &late(90), 1),
            None,
            "it is rather broken than unlucky"
        );

        // The last ways count, and each once.
        for said in [broken, &late(1), &late(2), broken, &late(2)] {
            known.was_chance(said.to_owned(), 0);
        }
        assert_eq!(known.ways, [late(1), broken.to_owned(), late(2)]);
        // A compiler that ran out of time, and one that found an error.
        let types = "FAIL: panel components (typecheck)";
        let found =
            "FAIL: panel components (typecheck)\n  menu.tsx(12,5): error TS2322: Type 'string' is not assignable";
        assert!(!alike(types, "FAIL: panel components (typecheck)\n  Killed: out of memory", found));
        assert!(alike(types, found, found));
    }

    #[test]
    fn what_main_fails_too_holds_nobody_up_for_a_day() {
        let name = "FAIL: tests/test_speed.py (exit #)".to_owned();
        let slow = |secs: u32| {
            ToolOutput::ok(format!(
                "FAIL: tests/test_speed.py (exit 1)\n  FAIL: test_both_lanes (tests.test_speed.TestSpeed)\n  \
                 AssertionError: the two lanes took {secs} seconds together, which is no faster than one after the other"
            ))
        };
        let mut book = Book::new();
        let excuse = |book: &Book, out: &ToolOutput, now| {
            excused(&whole_tests(out), &["T-1"], book, |name| said_of(&out.content, name), now)
        };
        assert_eq!(excuse(&book, &slow(70), 0), None, "nothing is known of main");
        book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&slow(90).content, &name), 0);
        let why = excuse(&book, &slow(70), 1).unwrap();
        assert_eq!((why.main, why.what().as_str()), (true, "main fails too"));
        assert!(book[&name].wants_repair(0), "it is repaired, though it was never seen to pass");
        assert_eq!(excuse(&book, &slow(70), EXCUSED_MS), None, "not for ever");
        let broken = ToolOutput::ok(
            "FAIL: tests/test_speed.py (exit 1)\n  ERROR: setUpClass (tests.test_speed.TestSpeed)\n  \
             ModuleNotFoundError: No module named 'lanes'",
        );
        assert_eq!(excuse(&book, &broken, 1), None, "it says something else");
        // A check shows a piece of a long report, and seldom the same one.
        let other_piece = ToolOutput::ok(
            "FAIL: tests/test_speed.py (exit 1)\n  FAILED (failures=2)\n  ERROR: test_one_lane (tests.test_speed)\n  \
             ConnectionRefusedError: [Errno 111] Connection refused\n    \
             File \"/work/tests/test_speed.py\", line 20, in test_both_lanes\nPASS: tests/test_menu.py",
        );
        assert!(excuse(&book, &other_piece, 1).unwrap().main, "the same case fails on main");
        let more = ToolOutput::ok(format!("{}\nFAIL: tests/test_menu.py (exit 1)\n  500 != 200", slow(70).content));
        assert_eq!(excuse(&book, &more, 1), None, "one of its own is enough");
        let own = ours(&whole_tests(&more), &book).unwrap();
        assert_eq!(
            own.split_once(OWN).unwrap().1,
            listed(&BTreeSet::from(["FAIL: tests/test_menu.py (exit #)".into()]))
        );
        assert_eq!(ours(&whole_tests(&slow(70)), &book), None, "main fails all of it");
        assert_eq!(ours(&whole_tests(&more), &Book::new()), None, "main may have stopped before these");
        let cut = ToolOutput { truncated: true, ..slow(70) };
        assert_eq!(excuse(&book, &cut, 1), None, "what is missing may be what matters");
        let cut = ToolOutput { truncated: true, ..more.clone() };
        let (seen, all) = lines_that_failed(&cut);
        let seen = seen.into_iter().filter_map(comparable).collect();
        assert!(!all && ours(&seen, &book) == Some(own), "what is there to be seen failed all the same");

        // By itself, as main runs it, another case of it fails than beside all the others.
        book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&broken.content, &name), 1);
        assert!(excuse(&book, &slow(70), 2).unwrap().main, "main failed it like this before");
        assert!(excuse(&book, &broken, 2).unwrap().main, "and like that now");
        for _ in 0..3 {
            book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&slow(80).content, &name), 1);
            book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&slow(90).content, &name), 1);
        }
        assert_eq!(book[&name].red.as_ref().unwrap().ways.len(), 1, "each way is remembered once");

        // While it is being repaired the repair is named, and has to pass it.
        book.get_mut(&name).unwrap().starts_repair("T-9", 1);
        assert_eq!(
            excuse(&book, &slow(70), 2).unwrap().what(),
            "main fails too, or that fail by chance, and are being repaired (T-9)"
        );
        assert_eq!(book[&name].excuse(&name, &book[&name].red.clone().unwrap().said, &["T-9"], 2), None);
        // When that landed, nothing is known of it any more.
        book.get_mut(&name).unwrap().ends_repair(true, 3);
        assert_eq!(excuse(&book, &slow(70), 4), None);
    }

    #[test]
    fn a_file_that_fails_on_another_case_by_itself_is_not_excused_for_that() {
        let name = "FAIL: tests/test_reuse.py (exit #)";
        let said = |case: &str, why: &str| {
            format!("FAIL: tests/test_reuse.py (exit 1)\n  F..\n  FAIL: {case} (tests.test_reuse.ReuseTest)\n  {why}")
        };
        let whole = said("test_cold_lane_builds", "AssertionError: 0 not greater than 1 : the cold lane must build");
        let alone =
            said("test_shared_build", "stderr: ERROR: unknown CHECK_ONLY names. Valid unit names are ci/look.sh");
        assert!(other_cases(name, &whole, &alone));
        assert!(!other_cases(name, &whole, &whole));
        let refused = |case: &str| said(case, "ConnectionRefusedError: connection refused by the server on that port");
        assert!(!other_cases(name, &refused("test_a_page"), &refused("test_a_login")), "one cause, in turns");
        assert!(!other_cases(name, &whole, "FAIL: tests/test_reuse.py (exit 1)"), "nobody knows what failed in it");
    }

    #[test]
    fn a_file_and_what_failed_in_it_is_one_test() {
        let whole = |output: &str| whole_tests(&ToolOutput::ok(output)).into_iter().collect::<Vec<_>>();
        assert_eq!(
            whole(
                "PASS: tests/test_apple.py\nFAIL: tests/test_bill.py (exit 1)\n  FAIL: test_x (tests.test_bill.Bill)\n  FAILED \
                 (failures=1)\nFAIL: tests/test_card.py (timeout after 90s)\nok\n    FAIL: tests/test_door.py (exit 1)"
            ),
            [
                "FAIL: tests/test_bill.py (exit #)",
                "FAIL: tests/test_card.py (timeout after #s)",
                "FAIL: tests/test_door.py (exit #)"
            ]
        );
        assert_eq!(
            whole("FAIL: test_total (tests.test_bill.Bill)\nFAILED (failures=1)").len(),
            1,
            "a count is no test"
        );
        assert!(whole("FAIL: tests/test_bill.py\nFAIL: tests/test_7.py").is_empty(), "which one is that?");
        // Seen live: a check of 21 minutes prints 266 KB, and what failed was never found in the 64 kept of it.
        let long = |failing: usize| {
            let lines = (0..9_000).map(|i| match i {
                i if i >= 3_000 && i < 3_000 + failing => {
                    format!("FAIL: tests/test_bill{}.py\n", "a".repeat(i - 2_999))
                }
                _ => format!("PASS: tests/test_{i}.py\n"),
            });
            let kept = andaime_tools::shortened(&lines.collect::<String>(), 0, 64 * 1024, "").unwrap();
            whole_tests(&ToolOutput { truncated: true, ..ToolOutput::ok(kept) }).len()
        };
        assert_eq!((long(0), long(3), long(400)), (0, 3, 0), "of too many, some are missing");
        assert!(whole("error[E0308]: mismatched types\n[exit code: 101]").is_empty(), "a build that fails is no test");
    }

    #[test]
    fn a_test_that_always_fails_twice_is_not_run_again() {
        let known = |passed, failed| Known { passed, failed, ..Known::default() };
        assert!(known(0, 3).fails_for_good() && known(1, 4).fails_for_good());
        assert!(!known(0, 2).fails_for_good() && !known(1, 3).fails_for_good() && !known(5, 6).fails_for_good());
    }

    #[test]
    fn only_a_test_that_fails_with_everybodys_work_is_nobodys() {
        let set = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<BTreeSet<String>>();
        let others =
            BTreeMap::from([("FAIL: a".into(), set(&["T-1", "T-2", "T-3"])), ("FAIL: b".into(), set(&["T-1"]))]);
        let mut book = Book::new();
        assert!(everybodys(&set(&["FAIL: a"]), &others, &book));
        for own in [set(&["FAIL: b"]), set(&["FAIL: a", "FAIL: b"]), set(&["FAIL: a", "FAIL: new"]), set(&[])] {
            assert!(!everybodys(&own, &others, &book), "{own:?}");
        }
        assert!(
            hears_now(&mut book, &set(&["FAIL: a"]), TELL_MS) && !hears_now(&mut book, &set(&["FAIL: a"]), TELL_MS + 1)
        );
        book.insert("FAIL: a".into(), Known { failed: FAILS_FOR_GOOD, ..Known::default() });
        assert!(!everybodys(&set(&["FAIL: a"]), &others, &book), "a rule that many changes break is each one's own");
    }

    #[test]
    fn an_agent_hears_what_may_not_be_its_own() {
        let name = "FAIL: tests/test_panel.py (exit #)".to_owned();
        let elsewhere = BTreeMap::from([(name.clone(), BTreeSet::from(["T-7".to_owned(), "T-9".to_owned()]))]);
        let note = shared_note(&BTreeSet::from([&name]), &elsewhere);
        assert!(note.contains("may not be yours") && note.contains("(T-7, T-9)"), "{note}");
        assert!(shared_note(&BTreeSet::new(), &elsewhere).is_empty());
        // Its own failure, wherever it stands, with what it said and nothing of the others'.
        let output = "FAIL: tests/test_panel.py (exit 1)\n  AssertionError: the build took 200 s\nPASS: tests/test_a.py\n\
                      FAIL: tests/research (exit 1)\n  F..\n  FAIL: test_words (test_spec.Words)\n  \
                      AssertionError: 'by request' not found in SPEC.md\nFAIL: tests/test_panel.py (exit 1)\n  \
                      again\nFAIL: tests/research (exit 1)";
        let own: BTreeSet<String> = tests_named(output).into_iter().filter(|n| *n != name).collect();
        let note = own_note(output, &own.iter().collect());
        assert!(note.contains("\n  AssertionError: 'by request' not found in SPEC.md"), "{note}");
        assert!(!note.contains("test_panel") && !note.contains("again"), "{note}");
        assert_eq!(note.matches("FAIL: tests/research").count(), 1, "{note}");
        let first = BTreeSet::from([name.clone()]);
        assert!(twice_note(&first, &first, 2).contains("failed both times: this is no accident"));
        assert!(twice_note(&first, &first, 3).contains("three times on the same files and failed each time"));
        let more = BTreeSet::from([name, "FAIL: other".to_owned()]);
        assert!(twice_note(&first, &more, 2).contains("- FAIL: other"));
        // What passed the second time is not among what the change has to answer for.
        let note = twice_note(&more, &first, 2);
        let (_, both) = note.split_once(TWICE).unwrap();
        assert!(first.iter().all(|name| both.contains(name)) && !both.contains("FAIL: other"), "{note}");
    }

    #[test]
    fn tests_that_fail_in_turns_are_told_from_one_that_fails_each_time() {
        let set = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<BTreeSet<_>>();
        assert!(in_turns(&set(&["FAIL: a"]), &set(&["FAIL: b"])));
        assert!(!in_turns(&set(&["FAIL: a"]), &set(&["FAIL: a", "FAIL: b"])), "one failed each time");
        assert!(!in_turns(&set(&["FAIL: a"]), &set(&[])), "a run that names no test says nothing about them");
    }
}
