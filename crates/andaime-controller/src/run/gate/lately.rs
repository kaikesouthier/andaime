//! What failed lately goes first. A long check runs once for a group of changes ([`super::groups`]), and where one of
//! them is at fault, that shows when all of it has run: twenty minutes for each group, and the more groups fail, the
//! smaller they are. Yet it is mostly the same few test files that catch a change. Seen live: in five hours the long
//! check of a project of a thousand test files failed in 13 of them, and 11 of 14 changes at fault failed in one that
//! had caught another within half a day. These files alone take a minute or two.
//!
//! So the files in which a long check failed with a change that was at fault, and passed on main, are kept for a day
//! (`lately.<project>` in the store's `meta`). Each change runs them by itself before it is ready, once its auditor
//! has approved it, and a group with a member that did not runs them before all the rest. What fails there is judged
//! as a failure of the check itself ([`super::chance`]). Only a check that can run a part of its tests does this
//! ([`super::again`]).
//!
//! It is a sieve, no verdict: whatever comes of it but a change at fault, all of the check still runs with the group.

use super::{again, groups};
use crate::run::{Check, RunCtx};
use andaime_core::ToolOutput;
use andaime_store::{GateBatchEntryRow, StoreError, now_ms};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::Mutex;

/// So long a file counts that caught a change.
const LATELY_MS: i64 = 24 * 3_600_000;
/// So many files run first at most, and so many for each change that was caught: what breaks the start of a product
/// fails sixty files, and any of them shows it.
const MOST: usize = 8;
const FOR_EACH: usize = 2;
/// So many times are kept of each file.
const TIMES: usize = 20;

/// When each file of a check caught a change, the newest last. Those that caught the same one have the same time.
type Book = BTreeMap<String, BTreeMap<String, Vec<i64>>>;

/// Groups and attempts end side by side.
static WRITES: Mutex<()> = Mutex::const_new(());

fn key(ctx: &RunCtx) -> String {
    format!("lately.{}", ctx.settings.project)
}

async fn read(ctx: &RunCtx) -> Result<Book, StoreError> {
    let text = ctx.store.meta(&key(ctx)).await?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

/// The check `name`, which ran as `command`, failed with `out` on `commit`, and main passes it, or fails nothing of it
/// but what `theirs` tells of: with one test that main fails for hours nothing would be learnt otherwise.
pub(super) async fn caught(
    ctx: &RunCtx,
    (name, command): (&str, &str),
    out: &ToolOutput,
    commit: &str,
    theirs: Option<&str>,
) {
    if !ctx.settings.checks.iter().any(|check| check.name == name && check.long()) {
        return;
    }
    let mut files = again::seen(ctx, command, out, commit).await;
    if let Some(theirs) = theirs {
        let theirs = again::seen(ctx, command, &ToolOutput::ok(theirs), commit).await;
        files.retain(|file| !theirs.contains(file));
    }
    if files.is_empty() {
        return;
    }
    let _one = WRITES.lock().await;
    let kept = async {
        let (mut book, now) = (read(ctx).await?, now_ms());
        for file in files {
            book.entry(name.to_owned()).or_default().entry(file).or_default().push(now);
        }
        for files in book.values_mut() {
            files.retain(|_, times| {
                times.retain(|at| now.saturating_sub(*at) < LATELY_MS);
                times.drain(..times.len().saturating_sub(TIMES));
                !times.is_empty()
            });
        }
        book.retain(|_, files| !files.is_empty());
        let text = serde_json::to_string(&book).map_err(|_| StoreError::Encode("what failed lately"))?;
        ctx.store.set_meta(&key(ctx), &text).await
    };
    if let Err(error) = kept.await {
        tracing::warn!(%error, "could not keep which test files failed lately");
    }
}

/// `check` as it runs the files alone that caught a change lately, as far as `commit` has them. `None`: there are none.
pub(super) async fn first(ctx: &RunCtx, check: &Check, commit: &str) -> Option<String> {
    if !check.long() {
        return None;
    }
    let files = match read(ctx).await {
        Ok(mut book) => most(book.remove(&check.name).unwrap_or_default(), now_ms()),
        Err(error) => {
            tracing::warn!(%error, "could not read which test files failed lately");
            return None;
        }
    };
    let there = again::on(ctx, &check.command, &files, commit).await?;
    (!there.is_empty()).then(|| again::told(&check.command, &there))
}

/// The few files that would have caught the most of what was caught lately, in the order of their names: the same files
/// make the same command.
///
/// Seen live: three changes in a row broke the same function, sixty-five files failed with each, and it took two or
/// three groups to find each of them.
fn most(mut files: BTreeMap<String, Vec<i64>>, now: i64) -> Vec<String> {
    for times in files.values_mut() {
        times.retain(|at| now.saturating_sub(*at) < LATELY_MS);
    }
    let mut first = Vec::new();
    for _ in 0..FOR_EACH {
        let mut open: BTreeSet<i64> = files.values().flatten().copied().collect();
        while first.len() < MOST {
            let catches = |times: &Vec<i64>| times.iter().filter(|at| open.contains(at)).count();
            let best = files.iter().max_by_key(|(file, times)| (catches(times), times.last(), Reverse(*file)));
            let Some(best) = best.filter(|(_, times)| catches(times) > 0).map(|(file, _)| file.clone()) else { break };
            for at in files.remove(&best).unwrap_or_default() {
                open.remove(&at);
            }
            first.push(best);
        }
    }
    first.sort();
    first
}

/// Whether each of `entries` passed by itself what failed lately of the check `name`.
pub(super) async fn passed(ctx: &RunCtx, entries: &[GateBatchEntryRow], name: &str) -> bool {
    for entry in entries {
        let attempt = ctx.store.gate_attempt(entry.attempt_id).await.ok().flatten();
        let passed = |c: &andaime_store::GateCheck| c.name == name && c.detail == groups::SIEVED;
        if !attempt.is_some_and(|attempt| attempt.checks.iter().any(passed)) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_that_caught_the_most_lately_go_first_and_two_for_each_change() {
        let now = 10 * LATELY_MS;
        let files = |n: usize, times: Vec<i64>| (format!("tests/test_{n}.py"), times);
        let mut all: BTreeMap<String, Vec<i64>> = (0..MOST).map(|n| files(n, vec![now - 50, now - 40])).collect();
        all.extend([files(20, vec![now - 9]), files(21, vec![now - 3, now - 2, now - 1])]);
        all.extend([files(22, vec![now - 2 * LATELY_MS; 9])]);
        let first = most(all.clone(), now);
        assert_eq!(first, ["tests/test_0.py", "tests/test_1.py", "tests/test_20.py", "tests/test_21.py"]);
        let each: BTreeMap<String, Vec<i64>> = (0..20).zip(now - 20..now).map(|(n, at)| files(n, vec![at])).collect();
        let first = most(each, now);
        assert_eq!((first.len(), first.contains(&"tests/test_19.py".into())), (MOST, true), "the latest: {first:?}");
        assert_eq!(most(all, now + 2 * LATELY_MS), Vec::<String>::new());
    }
}
