//! What main fails too, or everybody's work: it holds nobody up, and one is sent to mend it.

use super::book::{change, read_book};
use super::failed::{comparable, lines_that_failed, said_of, tests_named, whole_tests};
use super::known::{Book, EVERYBODYS_FROM, Known, MAIN_MOST, MAIN_PASSES};
use super::notes::listed;
use super::{HOUR_MS, MOST_TESTS, OnMain, excused, let_through};
use crate::run::RunEvent;
use crate::run::gate::guess::OWN;
use andaime_core::ToolOutput;
use andaime_store::now_ms;
use std::collections::{BTreeMap, BTreeSet};

/// How long what the second runs of a test showed is remembered.
pub(super) const KNOWN_MS: i64 = 72 * HOUR_MS;
/// How often the overseer hears about the same test.
pub(super) const TELL_MS: i64 = 24 * HOUR_MS;

/// So many tasks try to repair the same test, and then the overseer is asked.
pub(in crate::run::gate) const REPAIRS: u32 = 3;

/// The cause of an attempt on which only such tests failed, twice, or none of them twice.
pub(in crate::run::gate) const EVERYBODYS: &str = "everybodys_tests";

/// Notes what main failed in a run of the check `check` that ended with `output`.
pub(in crate::run::gate) async fn main_failed(ctx: &crate::run::RunCtx, check: &str, out: &ToolOutput) {
    let tests = whole_tests(out);
    if tests.is_empty() || tests.len() > MAIN_MOST {
        return;
    }
    let now = now_ms();
    change(ctx, |book| {
        for name in &tests {
            book.entry(name.clone()).or_default().fails_on_main(check, said_of(&out.content, name), now);
        }
    })
    .await;
    tracing::info!(check, ?tests, "main fails these tests by itself");
    tell_given_up(ctx, now).await;
}

/// Tells the overseer, once a day, which tests main fails that nobody repairs any more: the machine's own
/// repairs of them are used up.
pub(in crate::run::gate) async fn tell_given_up(ctx: &crate::run::RunCtx, now: i64) {
    let given_up = |known: &Known| known.is_red() && known.repair.is_none() && !known.is_repaired();
    let tests: BTreeSet<String> =
        read_book(ctx).await.into_iter().filter(|(_, known)| given_up(known)).map(|(name, _)| name).collect();
    if tests.is_empty() || !change(ctx, |book| hears_now(book, &tests, now)).await {
        return;
    }
    let reason = format!(
        "Main itself fails these tests, and the machine's own repairs of them did not help or were taken back:\n{}\n\n\
         They hold nobody up for a day; then nothing lands any more. Unless a task for it is open, add one that \
         finds out why they fail and ends that.",
        listed(&tests)
    );
    ctx.emit(RunEvent::Escalation { agent: "gate".into(), reason });
}

/// Main passes the check on which these tests failed with somebody's work.
pub(in crate::run::gate) async fn main_passed(ctx: &crate::run::RunCtx, tests: &BTreeSet<String>) {
    if !tests.is_empty() {
        change(ctx, |book| book.iter_mut().filter(|(n, _)| tests.contains(*n)).for_each(|(_, known)| known.red = None))
            .await;
    }
}

/// The check `check` passed at its first try: what main failed of it may be over.
pub(in crate::run::gate) async fn passed(ctx: &crate::run::RunCtx, check: &str) {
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
pub(in crate::run::gate) async fn main_fails_too(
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
pub(super) fn ours(tests: &BTreeSet<String>, book: &Book) -> Option<String> {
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
pub(in crate::run::gate) async fn repairs(ctx: &crate::run::RunCtx, tasks: &[&str], report: &str) -> Option<usize> {
    let book = read_book(ctx).await;
    let named = tests_named(report);
    let known: Vec<&Known> = named.iter().filter_map(|name| book.get(name)).collect();
    tasks.iter().position(|task| known.iter().any(|k| k.repaired_by_one_of(&[task])))
}

/// Whether every one of `failed` failed with the work of so many `others` that it is no task's.
pub(super) fn everybodys(failed: &BTreeSet<String>, others: &BTreeMap<String, BTreeSet<String>>, book: &Book) -> bool {
    let nobodys = |name: &String| {
        others.get(name).is_some_and(|tasks| tasks.len() >= EVERYBODYS_FROM)
            && !book.get(name).is_some_and(Known::fails_for_good)
    };
    !failed.is_empty() && failed.len() <= MOST_TESTS && failed.iter().all(nobodys)
}

/// Whether the overseer has not heard for a day about one of these tests that the machine does not have
/// repaired by itself. It hears now.
pub(super) fn hears_now(book: &mut Book, names: &BTreeSet<String>, now: i64) -> bool {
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
pub(super) fn ask(failed: &BTreeSet<String>, elsewhere: &BTreeMap<String, BTreeSet<String>>) -> String {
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
