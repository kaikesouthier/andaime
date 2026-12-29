//! What an agent overlooks in its own work, and is told once before `finish` lets it go: a page it has not
//! looked at since it changed it, a file its commit left empty, or a heap of new files.

use super::in_quotes;
use crate::git::{MAIN, full_sha};
use crate::run::pages::named;
use crate::run::tools::finish::FinishError;
use crate::run::{Caller, RunCtx};
use andaime_agent::HostResult;
use andaime_proto::Capabilities;
use andaime_store::{Level, NewEvent, SessionCall};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// How many of a task's latest events are read for what it was told already.
const EVENTS_READ: u32 = 100;
/// Nobody writes more new files than this for one piece of work.
const HEAP: usize = 1000;
/// How many folders of a heap are named.
const HEAPS_NAMED: usize = 5;

/// The calls that tell whether an agent saw the pages it changed.
const PAGE_CALLS: &[&str] = &["look", "write", "edit", "apply_patch"];
/// Failed looks after which a task may be finished unseen: the audit then decides.
const LOOKS_TRIED: usize = 2;

/// What `finish` answers when the change shows on a page the agent has not looked at since it
/// last changed one. `None` when it has, when nothing shows, or when its worker cannot show it.
pub(in crate::run::tools) async fn unseen(
    ctx: &RunCtx,
    caller: &Caller,
    caps: Option<&Capabilities>,
    changed: &[String],
) -> Result<Option<HostResult>, FinishError> {
    let pages = ctx.settings.pages.of(changed.iter().map(String::as_str));
    let can_look = caps.is_some_and(|c| c.sandbox.ready && c.tools.iter().any(|t| t == "look"));
    if pages.is_empty() || !can_look {
        return Ok(None);
    }
    let calls = ctx.store.session_calls(&caller.agent, caller.session, PAGE_CALLS).await?;
    // What it did to its pages last counts: a look before the latest change showed another page.
    let shows = |call: &SessionCall| {
        let text = call.input.to_string();
        pages.iter().any(|page| text.contains(page.as_str()))
    };
    let since = calls.iter().rposition(|c| c.tool != "look" && c.ok && shows(c)).map_or(0, |at| at + 1);
    let looks = || calls.iter().skip(since).filter(|c| c.tool == "look");
    let seen = looks().any(|c| c.ok && c.metadata.get("looked").and_then(Value::as_bool) == Some(true));
    if seen || looks().count() >= LOOKS_TRIED {
        return Ok(None);
    }
    Ok(Some(HostResult::error(format!(
        "Error: your change shows on a page ({}) and you have not looked at it since. The task is not finished. Call \
         `look` on the pages it changes, on a phone and on a desktop, fix what does not look right, then call \
         `finish` again. The merge gate looks at the same pages.",
        named(&pages)
    ))))
}

/// What `finish` answers, once, when the commit `sha` leaves a file empty that had content: a
/// `> file` from a command that failed does that, and no check need notice.
pub(in crate::run::tools) async fn emptied(
    ctx: &RunCtx,
    task_id: &str,
    sha: &str,
) -> Result<Option<HostResult>, FinishError> {
    let project = &ctx.settings.project;
    let found = async {
        match ctx.repos.rev(project, MAIN).await? {
            Some(main) if full_sha(sha) && ctx.repos.has_commit(project, sha).await? => {
                ctx.repos.emptied(project, &main, sha).await
            }
            _ => Ok(Vec::new()),
        }
    };
    let files = found.await.unwrap_or_else(|e| {
        tracing::warn!(task = %task_id, error = %e, "could not look for emptied files");
        Vec::new()
    });
    if files.is_empty() {
        return Ok(None);
    }
    let listed: Vec<String> = files.iter().map(|(file, had)| format!("{file} (its content is in {had})")).collect();
    let (title, detail) = (format!("{task_id} left files empty that had content"), listed.join("; "));
    let told = ctx.store.subject_events(task_id, EVENTS_READ).await?;
    if told.iter().any(|e| e.title == title && e.detail == detail) {
        return Ok(None);
    }
    let event =
        NewEvent { level: Level::Info, kind: "task", subject: task_id.to_owned(), title, detail, link: "tasks" };
    ctx.store.add_event(event).await?;
    let back: Vec<String> = files
        .iter()
        .map(|(file, had)| format!("git show {} > {}", in_quotes(&format!("{had}:{file}")), in_quotes(file)))
        .collect();
    Ok(Some(HostResult::error(format!(
        "Error: your commit leaves these files empty, and they had content before: {}. A `> file` from a command that \
         failed does that. The task is not finished. Bring the content back:\n{}\nThen call `finish` again. Is a file \
         meant to be empty? Call `finish` again as it is.",
        files.iter().map(|(file, _)| file.as_str()).collect::<Vec<_>>().join(", "),
        back.join("\n")
    ))))
}

/// What `finish` answers, once, when `changed` of the commit `sha` brings more new files than anybody writes: a
/// test's database, or a download that was unpacked. Seen live: 8,400 of them landed, for the auditor sees
/// only the start of so long a list, and every checkout has had 340 MB since.
pub(in crate::run::tools) async fn heap(
    ctx: &RunCtx,
    task_id: &str,
    sha: &str,
    changed: &[String],
) -> Result<Option<HostResult>, FinishError> {
    if changed.len() <= HEAP {
        return Ok(None);
    }
    let project = &ctx.settings.project;
    let found = async {
        match ctx.repos.rev(project, MAIN).await? {
            Some(main) if full_sha(sha) && ctx.repos.has_commit(project, sha).await? => {
                Ok((ctx.repos.names(project, &main, "").await?, ctx.repos.names(project, sha, "").await?))
            }
            _ => Ok((Vec::new(), Vec::new())),
        }
    };
    let (before, after) = found.await.unwrap_or_else(|e: crate::git::GitError| {
        tracing::warn!(task = %task_id, error = %e, "could not count a commit's new files");
        (Vec::new(), Vec::new())
    });
    let heaps = heaps(&before, &after);
    let new: usize = heaps.iter().map(|(_, files)| files).sum();
    if new <= HEAP {
        return Ok(None);
    }
    let listed: Vec<String> = heaps
        .iter()
        .take(HEAPS_NAMED)
        .map(|(folder, files)| format!("{} ({files})", if folder.is_empty() { "the top folder" } else { folder }))
        .collect();
    let more = heaps.len().saturating_sub(HEAPS_NAMED);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    let title = format!("{task_id} brings more new files than anybody writes");
    let told = ctx.store.subject_events(task_id, EVENTS_READ).await?;
    if told.iter().any(|e| e.title == title && listed.iter().all(|folder| e.detail.contains(folder.as_str()))) {
        return Ok(None);
    }
    let detail = format!("{new} new files: {}{more}", listed.join(", "));
    let event =
        NewEvent { level: Level::Info, kind: "task", subject: task_id.to_owned(), title, detail, link: "tasks" };
    ctx.store.add_event(event).await?;
    Ok(Some(HostResult::error(format!(
        "Error: your commit brings {new} new files, most of them in {}{more}. Nobody writes so many: a test or a \
         command left them, or a download was unpacked there. The task is not finished. Name each such folder in \
         `.gitignore`, let what made it use a folder outside the repository that it removes at the end, and delete it \
         right before you call `finish` again. Must all of them be in the repository? Call `finish` again as it is.",
        listed.join(", ")
    ))))
}

/// Where the files are that `after` has and `before` does not, and how many: each in the highest folder that is
/// new as well, or else in its own. The fullest first.
fn heaps(before: &[String], after: &[String]) -> Vec<(String, usize)> {
    let above = |file: &str| file.match_indices('/').map(|(at, _)| at).collect::<Vec<_>>();
    let had: HashSet<&str> = before.iter().map(String::as_str).collect();
    let folders: HashSet<&str> =
        before.iter().flat_map(|f| above(f).into_iter().filter_map(|at| f.get(..at))).collect();
    let mut heaps: BTreeMap<&str, usize> = BTreeMap::new();
    for file in after.iter().filter(|f| !had.contains(f.as_str())) {
        let mut on_the_way = above(file).into_iter().filter_map(|at| file.get(..at));
        let new = on_the_way.clone().find(|folder| !folders.contains(folder));
        *heaps.entry(new.or_else(|| on_the_way.next_back()).unwrap_or_default()).or_default() += 1;
    }
    let mut heaps: Vec<(String, usize)> = heaps.into_iter().map(|(folder, n)| (folder.to_owned(), n)).collect();
    heaps.sort_by_key(|(_, files)| std::cmp::Reverse(*files));
    heaps
}
