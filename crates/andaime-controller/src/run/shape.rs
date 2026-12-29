//! What keeps a repository easy to work in: files with one job and of a length somebody can read, and nothing left
//! over from the work.
//!
//! Seen live: one file of a product grew to 20,000 lines. Every agent had to search it, their changes met in it, and
//! each added its part there because the last one had. Beside it lay old copies of the same file that were only made to
//! compare something. So a builder is told of the long files it is about to change ([`told`]), and `finish` stops
//! once for a change that makes one longer, brings leftovers or works in one checkout only ([`stopped`]). It is a question, not a wall: the
//! agent that calls `finish` again as it is has answered it.

use super::RunCtx;
use super::prove::played::is_text;
use crate::git::{GitError, Lines, MAIN, full_sha};
use crate::sandbox::WORKDIR;
use andaime_agent::HostResult;
use andaime_store::{Level, NewEvent, StoreError};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// From how many lines on a file of code is long.
const LONG: usize = 800;
/// How many lines a change may add to a long file: a call of what lies elsewhere, a mended line.
const ADDED: usize = 40;
/// How many files or folders of a kind are named.
const NAMED: usize = 5;
/// How often one task is stopped for this.
const STOPS: usize = 2;
/// How many of a task's latest events are read for what it was told already.
const EVENTS_READ: u32 = 200;

/// What people write code in. Data, texts and lock files may be as long as they are.
const CODE: &[&str] = &[
    "c", "cc", "cjs", "cpp", "cs", "css", "dart", "ex", "exs", "go", "h", "hpp", "html", "java", "js", "jsx", "kt",
    "less", "lua", "mjs", "php", "pl", "py", "rb", "rs", "scala", "scss", "sh", "svelte", "swift", "ts", "tsx", "vue",
];
/// Folders with the code of others.
const OF_OTHERS: &[&str] = &["vendor", "third_party", "third-party"];
/// Folders that a tool fills and makes again.
const MADE: &[&str] = &[
    "node_modules",
    "__pycache__",
    "venv",
    ".venv",
    ".cache",
    ".next",
    ".turbo",
    ".tsx-cache",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];
/// Hidden folders that belong at the top of a repository; any other is somebody's own.
const HIDDEN: &[&str] = &[
    ".agents",
    ".andaime",
    ".buildkite",
    ".cargo",
    ".changeset",
    ".circleci",
    ".config",
    ".devcontainer",
    ".docker",
    ".forgejo",
    ".gitea",
    ".githooks",
    ".github",
    ".gitlab",
    ".husky",
    ".storybook",
    ".vscode",
    ".well-known",
];
/// What a comparison, a run or an editor leaves, and what a running program keeps.
const LEFT: &[&str] =
    &["bak", "db", "diff", "log", "orig", "pid", "prof", "pyc", "rej", "sock", "sqlite", "sqlite3", "swp", "tmp"];
/// What a look at a page leaves, where it is hidden at the top of a repository.
const SEEN: &[&str] = &["html", "jpeg", "jpg", "out", "png", "txt"];
/// Folders in which a file may have the number of a task in its name.
const NAMED_SO: &[&str] = &["__tests__", "docs", "e2e", "spec", "test", "testdata", "tests"];
/// Folders with samples, of what is a leftover elsewhere too.
const SAMPLES: &[&str] = &["fixtures", "testdata"];
/// Files that are empty for good.
const EMPTY: &[&str] = &["__init__.py", "py.typed"];

fn ending(file: &str) -> Option<String> {
    let name = file.rsplit('/').next()?;
    let (stem, ending) = name.rsplit_once('.')?;
    (!stem.is_empty()).then(|| ending.to_ascii_lowercase())
}

/// The folders on the way to `file`.
fn folders(file: &str) -> impl Iterator<Item = &str> {
    file.rsplit_once('/').map_or("", |(folders, _)| folders).split('/').filter(|f| !f.is_empty())
}

/// Whether the project's own people write this file as code.
fn is_code(file: &str) -> bool {
    ending(file).is_some_and(|e| CODE.contains(&e.as_str()))
        && !file.contains(".min.")
        && !folders(file).any(|f| OF_OTHERS.contains(&f))
        && left_at(file).is_none()
}

/// The file or the highest folder that `file` is a leftover with, if it is one.
fn left_at(file: &str) -> Option<String> {
    let mut at = String::new();
    for (n, folder) in folders(file).enumerate() {
        let _ = write!(at, "{folder}/");
        let own = folder == "tmp" || (folder.starts_with('.') && !HIDDEN.contains(&folder));
        if MADE.contains(&folder) || (n == 0 && own) {
            return Some(at);
        }
    }
    let hidden = file.starts_with('.') && !file.contains('/');
    let left = !folders(file).any(|f| SAMPLES.contains(&f))
        && ending(file).is_some_and(|e| LEFT.contains(&e.as_str()) || (hidden && SEEN.contains(&e.as_str())));
    (left || of_one_task(file)).then(|| file.to_owned())
}

/// Whether `file` has its name from the work of one task: `bench_t7632.py`, `_diag_console_tmp.py`.
fn of_one_task(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem);
    let number = |word: &str| {
        word.strip_prefix('t').is_some_and(|n| (3..=6).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let may_have_a_number = !ending(file).is_some_and(|e| CODE.contains(&e.as_str()))
        || stem.contains("test")
        || folders(file).any(|f| NAMED_SO.contains(&f));
    name.starts_with(".tmp")
        || stem.ends_with("_tmp")
        || stem.ends_with("-tmp")
        || (!may_have_a_number && stem.split(|c: char| !c.is_ascii_alphanumeric()).any(number))
}

/// Whether there is nothing in the new file `file`, and nothing says why.
fn empty(file: &Lines) -> bool {
    let name = file.file.rsplit('/').next().unwrap_or_default();
    (file.added, file.taken) == (0, 0) && !name.starts_with('.') && !EMPTY.contains(&name)
}

/// Where the leftovers among `files` lie, and how many there are in each place. The fullest first.
fn leftovers<'a>(files: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    let mut places: BTreeMap<String, usize> = BTreeMap::new();
    for at in files.filter_map(left_at) {
        *places.entry(at).or_default() += 1;
    }
    let mut places: Vec<_> = places.into_iter().collect();
    places.sort_by_key(|(_, files)| std::cmp::Reverse(*files));
    places
}

fn long(mut files: Vec<Lines>) -> Vec<Lines> {
    files.retain(|f| f.added >= LONG && is_code(&f.file));
    files.sort_by_key(|f| std::cmp::Reverse(f.added));
    files
}

/// What a builder is told of the long files its task is expected to change. `None` where none is.
pub(super) async fn told(ctx: &RunCtx, files: &[String]) -> Option<String> {
    let only: Vec<String> =
        files.iter().filter(|f| !f.contains(':')).map(|f| format!(":(glob){}", f.trim_end_matches('/'))).collect();
    if only.is_empty() {
        return None;
    }
    let project = &ctx.settings.project;
    let found = async {
        match ctx.repos.rev(project, MAIN).await? {
            Some(main) => ctx.repos.lines(project, &main, &only).await,
            None => Ok(Vec::new()),
        }
    };
    let found = long(found.await.unwrap_or_else(|e| {
        tracing::warn!(project, error = %e, "could not count the lines of a task's files");
        Vec::new()
    }));
    let named: Vec<String> = found.iter().take(NAMED).map(|f| format!("`{}` has {} lines", f.file, f.added)).collect();
    (!named.is_empty()).then(|| {
        format!(
            "{}. That is too long to work in, so do not make it longer: put what you add into a file of its own, with one \
             job and a name that says it, and call it from there.",
            named.join(", ")
        )
    })
}

/// One thing that makes the repository harder to work in: what is remembered of it, and what the agent is told.
struct Point {
    key: String,
    says: String,
}

fn points(changed: &[Lines], now: Vec<Lines>, new: &[String], others: bool) -> Vec<Point> {
    let mut points = Vec::new();
    for file in long(now).into_iter().filter(|_| others) {
        let Some(change) = changed.iter().find(|c| c.file == file.file) else { continue };
        let more = change.added.saturating_sub(change.taken);
        if more <= ADDED {
            continue;
        }
        let says = if new.contains(&file.file) {
            format!("`{}` is new and has {} lines. Make a file of each of its jobs.", file.file, file.added)
        } else {
            format!(
                "`{}` gets {more} lines longer and has {} now. Put what you add into a file of its own, with one job \
                 and a name that says it, and call it from there.",
                file.file, file.added
            )
        };
        points.push(Point { key: format!("long {}", file.file), says });
    }
    points.truncate(NAMED);
    points.extend(leftovers(new.iter().map(String::as_str)).into_iter().take(NAMED).map(|(at, files)| {
        let many = if files > 1 { format!(" ({files} files)") } else { String::new() };
        let says = format!(
            "`{at}`{many} looks like something left from your work or made by a tool. Delete it. Is it made again by \
             a command? Then name it in `.gitignore` as well, and delete it right before you finish."
        );
        Point { key: format!("left {at}"), says }
    }));
    let nothing = changed.iter().filter(|c| new.contains(&c.file) && left_at(&c.file).is_none() && empty(c));
    points.extend(nothing.take(NAMED).map(|c| {
        let says = format!(
            "`{}` is new and empty. Did a command make it? Then name it in `.gitignore`, and delete it right before you \
             finish.",
            c.file
        );
        Point { key: format!("empty {}", c.file), says }
    }));
    points
}

/// The files among `changed` that only run in the checkout of this one `task`, because they name it.
async fn of_this_checkout(ctx: &RunCtx, task: &str, sha: &str, changed: &[Lines]) -> Result<Vec<Point>, GitError> {
    let checkout = format!("{WORKDIR}/{task}");
    let naming = ctx.repos.naming(&ctx.settings.project, sha, &checkout).await?;
    let runs = |file: &String| !is_text(file) && left_at(file).is_none() && changed.iter().any(|c| c.file == **file);
    let point = |file: String| Point {
        says: format!(
            "`{file}` names `{checkout}`. That is your own checkout, which is nowhere else: neither where the change is \
             checked nor where it is used. Begin at the folder of the file, or at the root of the repository."
        ),
        key: format!("checkout {file}"),
    };
    Ok(naming.into_iter().filter(runs).take(NAMED).map(point).collect())
}

async fn found(ctx: &RunCtx, task: &str, sha: &str, others: bool) -> Result<Vec<Point>, GitError> {
    let project = &ctx.settings.project;
    let Some(main) = ctx.repos.rev(project, MAIN).await? else { return Ok(Vec::new()) };
    if !full_sha(sha) || !ctx.repos.has_commit(project, sha).await? {
        return Ok(Vec::new());
    }
    let changed = ctx.repos.changed_lines(project, &main, sha).await?;
    let grown: Vec<String> = changed
        .iter()
        .filter(|c| c.added > c.taken + ADDED && is_code(&c.file))
        .map(|c| format!(":(literal){}", c.file))
        .collect();
    let now = if grown.is_empty() { Vec::new() } else { ctx.repos.lines(project, sha, &grown).await? };
    let new = ctx.repos.new_files(project, &main, sha).await?;
    let mut points = points(&changed, now, &new, others);
    points.extend(of_this_checkout(ctx, task, sha, &changed).await?);
    if points.iter().any(|p| p.key.starts_with("empty ")) {
        // The task itself emptied it: `finish` has asked about that already.
        let emptied = ctx.repos.emptied(project, &main, sha).await?;
        points.retain(|p| !emptied.iter().any(|(file, _)| p.key.strip_prefix("empty ") == Some(file)));
    }
    Ok(points)
}

/// What `finish` answers when the commit `sha` makes a long file longer, brings leftovers or names the checkout it was
/// made in: each such thing once.
/// `others` says whether the task may write files that it does not name; if not, it cannot take anything apart.
pub(super) async fn stopped(
    ctx: &RunCtx,
    task: &str,
    sha: &str,
    others: bool,
) -> Result<Option<HostResult>, StoreError> {
    let mut points = found(ctx, task, sha, others).await.unwrap_or_else(|e| {
        tracing::warn!(task, error = %e, "could not see what a change does to the shape of the repository");
        Vec::new()
    });
    if points.is_empty() {
        return Ok(None);
    }
    let title = format!("{task} leaves the repository harder to work in");
    let told: Vec<String> = ctx
        .store
        .subject_events(task, EVENTS_READ)
        .await?
        .into_iter()
        .filter(|e| e.title == title)
        .map(|e| e.detail)
        .collect();
    points.retain(|p| !told.iter().any(|detail| detail.split("; ").any(|key| key == p.key)));
    if points.is_empty() || told.len() >= STOPS {
        return Ok(None);
    }
    let detail = points.iter().map(|p| p.key.as_str()).collect::<Vec<_>>().join("; ");
    let event = NewEvent { level: Level::Info, kind: "task", subject: task.to_owned(), title, detail, link: "tasks" };
    ctx.store.add_event(event).await?;
    let listed: String = points.iter().map(|p| format!("- {}\n", p.says)).collect();
    Ok(Some(HostResult::error(format!(
        "Error: the task is not finished. Your change leaves the repository harder to work in:\n{listed}Then run the \
         done-test again and call `finish`. Must it be as it is? Call `finish` again without a change."
    ))))
}

#[cfg(test)]
mod tests;
