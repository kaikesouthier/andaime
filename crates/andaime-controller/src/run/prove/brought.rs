//! Lines that a change brings into the product, and that no product needs: what a check looks for in them it says itself.
//!
//! Whoever hands in such a change is asked once about them, and its auditor is asked too. Files that are tests, that
//! play something for tests or that only tell people of others are no part of the product.

use super::played::{is_test, is_text};
use crate::git::{GitError, MAIN, full_sha};
use crate::run::RunCtx;
use andaime_store::{Level, NewEvent, StoreError};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// How many of a task's latest events are read for what it was told already.
const EVENTS_READ: u32 = 100;
/// A file of more bytes is not looked at.
const MOST_BYTES: usize = 4 * 1024 * 1024;
/// So many files are looked at, and so many lines are shown, each with so many characters.
const MOST_FILES: usize = 40;
const MOST_LINES: usize = 6;
const LINE_CHARS: usize = 160;

/// A file and a line in it.
pub(super) type Line = (String, String);

/// Whether a file plays something for tests, by its folder or its name.
fn plays(path: &str) -> bool {
    let word = |w: &str| {
        let one = w.strip_suffix('s').unwrap_or(w);
        matches!(one, "standin" | "stand" | "pretend" | "fake" | "mock" | "stub" | "bench" | "baseline")
    };
    path.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(word)
}

/// Whether a file is a part of the product itself.
fn product(path: &str) -> bool {
    !is_test(path) && !is_text(path) && !plays(path)
}

/// The lines with a `sign` that `patch` brings into the product. A line that only moved is not brought.
pub(super) fn of_patch(patch: &str, sign: impl Fn(&str) -> bool) -> Vec<(&str, &str)> {
    let had: BTreeSet<&str> = patch.lines().filter_map(|line| line.strip_prefix('-')).map(str::trim).collect();
    let (mut found, mut file) = (Vec::new(), None);
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            file = Some(path.strip_prefix("b/").unwrap_or(path)).filter(|path| product(path));
        } else if let (Some(path), Some(new)) = (file, line.strip_prefix('+').map(str::trim))
            && sign(new)
            && !had.contains(new)
        {
            found.push((path, new));
        }
    }
    found
}

/// The lines with a `sign` that the commit `sha` brings into those of `files` that belong to the product. What main
/// has, or had when the work began, is not brought by it: where main took it out since, the merge does so here too.
pub(super) async fn of_commit(
    ctx: &RunCtx,
    sha: &str,
    files: &[String],
    sign: impl Fn(&str) -> bool + Send,
) -> Result<Vec<Line>, GitError> {
    let (repos, project) = (&ctx.repos, ctx.settings.project.as_str());
    if !full_sha(sha) || !repos.has_commit(project, sha).await? {
        return Ok(Vec::new());
    }
    let main = repos.rev(project, MAIN).await?.filter(|main| full_sha(main));
    let began = match &main {
        Some(main) => repos.merge_base(project, main, sha).await?,
        None => None,
    };
    let mut lines = Vec::new();
    for file in files.iter().filter(|file| product(file)).take(MOST_FILES) {
        let Ok(Some(now)) = repos.text(project, sha, file, MOST_BYTES).await else { continue };
        let mut new: Vec<&str> = now.lines().map(str::trim).filter(|line| sign(line)).collect();
        for older in [&main, &began].into_iter().flatten() {
            if new.is_empty() {
                break;
            }
            let before = repos.text(project, older, file, MOST_BYTES).await.ok().flatten().unwrap_or_default();
            let had: BTreeSet<&str> = before.lines().map(str::trim).collect();
            new.retain(|line| !had.contains(line));
        }
        lines.extend(new.into_iter().map(|line| (file.clone(), line.chars().take(LINE_CHARS).collect())));
    }
    Ok(lines)
}

/// The first of `lines`, for people and models to read.
pub(super) fn listed<P: AsRef<str>, L: AsRef<str>>(lines: &[(P, L)]) -> String {
    let mut told = String::new();
    for (file, line) in lines.iter().take(MOST_LINES) {
        let line: String = line.as_ref().chars().take(LINE_CHARS).collect();
        let _ = writeln!(told, "- `{}`: `{}`", file.as_ref(), line.replace('`', "'"));
    }
    if lines.len() > MOST_LINES {
        let _ = writeln!(told, "- and {} more", lines.len() - MOST_LINES);
    }
    told
}

/// What `task` is told of `lines`, unless there are none or it was told before: the news of it has `title`.
pub(super) async fn told_once(
    ctx: &RunCtx,
    task: &str,
    title: String,
    lines: &[Line],
) -> Result<Option<String>, StoreError> {
    if lines.is_empty() || ctx.store.subject_events(task, EVENTS_READ).await?.iter().any(|event| event.title == title) {
        return Ok(None);
    }
    let told = listed(lines);
    let event = NewEvent {
        level: Level::Info,
        kind: "task",
        subject: task.to_owned(),
        title,
        detail: told.replace('\n', " "),
        link: "tasks",
    };
    ctx.store.add_event(event).await?;
    Ok(Some(told))
}
