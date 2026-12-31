//! A check that failed runs once more on the very same files, where that can tell whether it was chance.

#![allow(clippy::result_large_err)]

mod verdict;

use super::failed::{tests_named, whole_tests};
use super::known::{Book, Known, hung};
use super::notes::{listed, own_note, shared_note};
use super::{MOST_TESTS, Second, change, elsewhere, in_repair, read_book};
use crate::run::RunCtx;
use crate::run::gate::attempt::{self, AttemptOutcome};
use crate::run::gate::baseline::{self, BaselineCheck, OnTree};
use crate::run::gate::failure::ran_out_of_time;
use crate::run::gate::{GateExec, again, settle};
use andaime_core::ToolOutput;
use andaime_store::{Level, now_ms};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A check that failed, and with whose work.
struct Failure<'a> {
    ctx: &'a RunCtx,
    exec: &'a Arc<dyn GateExec>,
    req: &'a BaselineCheck<'a>,
    tasks: &'a [&'a str],
    /// Whether the check also proves the task done.
    proves: bool,
    out: &'a ToolOutput,
    /// The tests it failed on.
    failed: BTreeSet<String>,
}

/// What is known of the tests that failed.
struct Signs<'a> {
    book: Book,
    /// Which of them failed with other tasks' work lately, and with whose.
    elsewhere: BTreeMap<String, BTreeSet<String>>,
    /// Those that may have failed by chance.
    by_chance: BTreeSet<&'a String>,
    /// The others: nobody else had them.
    own: BTreeSet<&'a String>,
}

/// How the check ended the last time it ran.
struct Last {
    out: ToolOutput,
    /// How often it ran by then.
    times: u8,
}

/// Runs the check `req` again on the files it just failed on (`req.base_commit` and its tree) when
/// its output `out` looks like a failure by chance. `tasks` are those whose changes are in these
/// files; `passes` judges the second output as the first was judged. When the check also `proves` the
/// task done, it has to pass, whatever main does.
///
/// # Errors
/// The outcome of a second run that got no verdict because the run stops or the worker is gone.
pub(in crate::run::gate) async fn second_run(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    req: &BaselineCheck<'_>,
    tasks: &[&str],
    proves: bool,
    out: &ToolOutput,
    passes: impl Fn(&ToolOutput) -> bool,
) -> Result<Second, AttemptOutcome> {
    let failed = tests_named(&out.content);
    let late = failed.is_empty() && ran_out_of_time(out);
    let failure = Failure { ctx, exec, req, tasks, proves, out, failed };
    if !req.info.makes_checkouts() || (failure.failed.is_empty() && !late) {
        return Ok(Second::blame("", failure.failed));
    }
    if late {
        return failure.after_time_ran_out(passes).await;
    }
    let book = read_book(ctx).await;
    if let Some(note) = in_repair(ctx, req.name, tasks, proves, &book, out).await {
        return Ok(Second::LetThrough(note));
    }
    if failure.broke_too_much() {
        return Ok(Second::blame("", failure.failed));
    }
    let signs = failure.signs(book).await;
    let only = again::files(ctx, req.command, out, req.base_commit).await;
    if !signs.own.is_empty() && !failure.own_may_be_chance(&signs, only.as_deref()).await {
        return Ok(failure.blamed_at_once(&signs));
    }
    let own = signs.own.len();
    tracing::info!(check = req.name, ?tasks, failed = ?failure.failed, own, "a check failed: what failed runs again");
    let Some(last) = failure.runs_again(&signs, only, &passes).await? else {
        return Ok(failure.blamed_at_once(&signs));
    };
    Ok(if passes(&last.out) {
        failure.was_chance(&signs, last.out).await
    } else {
        failure.failed_again(&signs, &last).await
    })
}

impl Failure<'_> {
    /// Whether so much failed that it is no chance.
    fn broke_too_much(&self) -> bool {
        // A file and each test that failed in it are named, and are one thing that broke.
        let broke = whole_tests(self.out).len();
        (if broke == 0 { self.failed.len() } else { broke }) > MOST_TESTS
    }

    /// Parts what failed into what may be chance and what is the change's own.
    async fn signs(&self, book: Book) -> Signs<'_> {
        let elsewhere = elsewhere(self.ctx, self.tasks, &self.failed, &book).await;
        let (by_chance, own) = self.failed.iter().partition(|name| match book.get(*name) {
            // What is to repair it has to show that it is reliable now.
            Some(known) if known.repaired_by_one_of(self.tasks) || known.fails_for_good() => false,
            Some(known) if known.passed > 0 => true,
            _ => elsewhere.contains_key(*name),
        });
        Signs { book, elsewhere, by_chance, own }
    }

    /// What failed for others too, and what of the change's own `counts`.
    fn parted(&self, signs: &Signs<'_>, counts: impl Fn(&String) -> bool) -> String {
        let shared = shared_note(&signs.by_chance, &signs.elsewhere);
        let own: BTreeSet<&String> = signs.own.iter().copied().filter(|name| counts(name)).collect();
        if shared.is_empty() || own.is_empty() {
            return shared;
        }
        shared + &own_note(&self.out.content, &own)
    }

    /// The change is to blame for what failed the first time already.
    fn blamed_at_once(&self, signs: &Signs<'_>) -> Second {
        Second::blame(self.parted(signs, |_| true), self.failed.clone())
    }

    /// Whether a test of the change's own may have failed by chance as well, so that another run is worth it. `only`: the
    /// files that would run, if not all of the check has to.
    ///
    /// One test of the change's own is enough to fail the check again. One that always failed again may be
    /// too much for a worker that runs all the others beside it, and main is asked for its file alone: so
    /// is the change. Seen live: a test failed in half of all runs, main passed it by itself, and each
    /// change in turn took the blame.
    async fn own_may_be_chance(&self, Signs { book, own, .. }: &Signs<'_>, only: Option<&[String]>) -> bool {
        let to_repair = own.iter().filter_map(|name| book.get(*name)).any(|k| k.repaired_by_one_of(self.tasks));
        let Some(files) = only.filter(|_| !(self.proves || to_repair)) else { return false };
        // Of several changes one may have broken its own test. What fails beside it is not that one's then,
        // and which of them it was shows sooner. Beside a test of main's the others may have failed by chance.
        let own_whole: Vec<String> = whole_tests(self.out).into_iter().filter(|name| own.contains(name)).collect();
        let mains = !own_whole.is_empty() && own_whole.iter().all(|name| book.get(name).is_some_and(Known::is_red));
        mains || self.tasks.len() > 1 || self.wrote_elsewhere(files).await
    }

    /// Whether each of the tasks is known to have changed other files than `files`.
    async fn wrote_elsewhere(&self, files: &[String]) -> bool {
        for task in self.tasks {
            let changed = match self.ctx.store.task(task).await {
                Ok(Some(task)) => task.data.actual_files,
                _ => return false,
            };
            if changed.is_empty() || files.iter().any(|file| changed.contains(file)) {
                return false;
            }
        }
        true
    }

    /// Runs what failed once more, or twice, or says nothing when that got no verdict. `only`: the files that run, if not
    /// all of the check has to.
    async fn runs_again(
        &self,
        signs: &Signs<'_>,
        only: Option<Vec<String>>,
        passes: &impl Fn(&ToolOutput) -> bool,
    ) -> Result<Option<Last>, AttemptOutcome> {
        let (short, only) = (only.is_some(), only.unwrap_or_default());
        let Some(out) = self.once_more(self.req, &only).await? else { return Ok(None) };
        // Main is asked next, on a worker that has everything at hand by then. Seen live: a test failed in the 15 to 50
        // seconds that a first run takes, main passed it in the 5 of the next one, and nobody's work got one of those.
        // So one that failed for others as well gets it too.
        let others_too =
            |name: &String| signs.elsewhere.contains_key(name) || signs.book.get(name).is_some_and(|k| k.passed > 0);
        let still = whole_tests(&out);
        if short && !passes(&out) && !still.is_empty() && still.iter().all(others_too) {
            let (dir, exec_prefix) = (format!("{}b", self.req.dir), format!("{}b", self.req.exec_prefix));
            let warm = BaselineCheck { dir: &dir, exec_prefix: &exec_prefix, ..*self.req };
            if let Some(out) = self.once_more(&warm, &only).await? {
                return Ok(Some(Last { out, times: 3 }));
            }
        }
        Ok(Some(Last { out, times: 2 }))
    }

    /// The output of the check on the same files in a checkout of its own, or none if it got no verdict. `only`:
    /// the test files that run, or none for all of the check.
    async fn once_more(&self, req: &BaselineCheck<'_>, only: &[String]) -> Result<Option<ToolOutput>, AttemptOutcome> {
        let ran = baseline::run_on_tree(self.ctx, self.exec, req, only).await;
        // Best effort: the worker's sweep takes what this leaves.
        let _ = settle::enqueue_dir_clean(self.ctx, req.worker, req.dir).await;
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
    async fn after_time_ran_out(&self, passes: impl Fn(&ToolOutput) -> bool) -> Result<Second, AttemptOutcome> {
        let Self { ctx, req, tasks, .. } = self;
        tracing::info!(check = req.name, ?tasks, "a check ran out of its time: it runs again");
        let Some(again) = self.once_more(req, &[]).await? else {
            return Ok(Second::blame("", BTreeSet::new()));
        };
        if passes(&again) {
            change(ctx, |book| hung(book, req.name, &self.out.content, now_ms())).await;
            let found = format!(
                "The check `{}` ran out of its {} s with the work of {} and passed on the very same files right after.",
                req.name,
                req.timeout_secs,
                tasks.join(", ")
            );
            let title = "A check ran out of its time by chance".into();
            attempt::record_gate_event(ctx, Level::Info, self.subject(), title, found).await;
            let note = "Ran out of its time, and passed when it ran again.".into();
            return Ok(Second::Passed { out: again, note });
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

    /// Whom an event about it is filed under.
    fn subject(&self) -> &str {
        self.tasks.first().copied().unwrap_or("gate")
    }
}
