//! What a project shows of its own work: its few numbers from `docs/progress.json`, and what it
//! found and confirmed from `docs/findings/*.jsonl`. Any project can have them, and Andaime knows
//! nothing about what is counted. The two are never computed from one another.
//!
//! Both are files on the project's main, written by its own command and landed like any change, so
//! git is all that keeps them. What is here only reads: a [`Stamp`] says cheaply whether they
//! changed, and goes out with the Overview so that open pages ask again only then.

mod findings;
mod form;
mod progress;
#[cfg(test)]
mod tests;

pub use findings::{Ask, Choice, Fault, Finding, Findings, News, Page, Row, Seen, Sort, State, States};
pub use progress::{Bar, Form, Landing, Number, Point, Present, Progress, Unread};

use crate::git::{GitError, Held, MAIN, Repos, full_sha};
use andaime_store::now_ms;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The project's numbers.
pub const PROGRESS: &str = "docs/progress.json";
/// The folder of what it found, one finding a line in each `.jsonl` file.
pub const FINDINGS: &str = "docs/findings";

/// The most a file of findings holds.
const FILE_BYTES: usize = 1024 * 1024;
/// The most that is read of all of them.
const ALL_BYTES: usize = 16 * 1024 * 1024;
const FILES: usize = 2_000;
/// How long a stamp is good for: the Overview is built every couple of seconds.
const STAMP_FOR: Duration = Duration::from_secs(4);
/// The lists of findings that are kept, and for how long after the last look at one.
const LISTS: usize = 3;
const LIST_FOR: Duration = Duration::from_secs(300);

/// What main has of the two: another value is another content, and nothing is no file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Stamp {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings: Option<String>,
}

/// Main at a moment, and its stamp.
#[derive(Clone, Debug)]
struct Main {
    commit: String,
    stamp: Stamp,
}

struct List {
    project: String,
    /// The folder's id in git: the same is the same content, whatever else landed.
    tree: String,
    used: Instant,
    findings: Arc<Findings>,
}

/// What was read lately. Everything can be read again.
#[derive(Default)]
pub struct Results {
    mains: Mutex<HashMap<String, (Instant, Option<Main>)>>,
    /// The numbers of each project as of a commit of its main.
    numbers: Mutex<HashMap<String, (String, Arc<Progress>)>>,
    /// Held while a list is read: one at a time, however many ask.
    lists: tokio::sync::Mutex<Vec<List>>,
}

impl Results {
    /// The stamp of `project`'s main, or nothing when it has neither file.
    ///
    /// # Errors
    /// Git failed.
    pub async fn stamp(&self, repos: &Repos, project: &str) -> Result<Option<Stamp>, GitError> {
        if let Ok(mut lists) = self.lists.try_lock() {
            lists.retain(|list| list.used.elapsed() < LIST_FOR);
        }
        let main = self.main(repos, project).await?;
        Ok(main.map(|main| main.stamp).filter(|stamp| *stamp != Stamp::default()))
    }

    async fn main(&self, repos: &Repos, project: &str) -> Result<Option<Main>, GitError> {
        let known = self.mains.lock().unwrap_or_else(PoisonError::into_inner).get(project).cloned();
        if let Some((at, main)) = &known
            && at.elapsed() < STAMP_FOR
        {
            return Ok(main.clone());
        }
        let now = match repos.rev(project, MAIN).await {
            Ok(commit) => commit,
            // A project gets its repository with its first start.
            Err(GitError::NoRepo(_)) => None,
            Err(e) => return Err(e),
        };
        let main = match (now, known.and_then(|(_, main)| main)) {
            (Some(commit), Some(main)) if main.commit == commit => Some(main),
            (Some(commit), _) => {
                let mut ids = repos.ids(project, &commit, &[PROGRESS, FINDINGS]).await?.into_iter();
                let stamp = Stamp { progress: ids.next().flatten(), findings: ids.next().flatten() };
                Some(Main { commit, stamp })
            }
            (None, _) => None,
        };
        let mut mains = self.mains.lock().unwrap_or_else(PoisonError::into_inner);
        mains.insert(project.to_owned(), (Instant::now(), main.clone()));
        Ok(main)
    }

    /// The numbers of `project` and how they went, or nothing without the file.
    ///
    /// # Errors
    /// Git failed.
    pub async fn progress(&self, repos: &Repos, project: &str) -> Result<Option<Arc<Progress>>, GitError> {
        let Some(main) = self.main(repos, project).await? else { return Ok(None) };
        if main.stamp.progress.is_none() {
            return Ok(None);
        }
        let known = self.numbers.lock().unwrap_or_else(PoisonError::into_inner).get(project).cloned();
        if let Some((commit, progress)) = known
            && commit == main.commit
        {
            return Ok(Some(progress));
        }
        let mut changes = repos.changes_of(project, &main.commit, PROGRESS, progress::LANDINGS).await?;
        let ids: Vec<String> = changes.iter().filter_map(|change| change.id.clone()).collect();
        let most = (progress::MAX_BYTES, progress::MAX_BYTES * progress::LANDINGS);
        let mut held = repos.contents(project, &ids, most).await?.into_iter();
        let changes: Vec<_> = changes
            .drain(..)
            .map(|change| {
                let bytes = change.id.as_ref().and_then(|_| held.next()).and_then(|held| match held {
                    Held::Bytes(bytes) => Some(bytes),
                    Held::Long | Held::Over => None,
                });
                (change, bytes)
            })
            .collect();
        let progress = Arc::new(Progress::of(PROGRESS, &changes, now_ms()));
        let mut numbers = self.numbers.lock().unwrap_or_else(PoisonError::into_inner);
        numbers.insert(project.to_owned(), (main.commit, Arc::clone(&progress)));
        Ok(Some(progress))
    }

    /// The findings of `project` that `ask` asks for, or nothing without a file of them.
    ///
    /// # Errors
    /// Git failed.
    pub async fn findings(&self, repos: &Repos, project: &str, ask: Ask) -> Result<Option<Page>, GitError> {
        let Some(main) = self.main(repos, project).await? else { return Ok(None) };
        let Some(tree) = main.stamp.findings else { return Ok(None) };
        let now = self.list(repos, project, &main.commit, &tree).await?;
        if now.all.is_empty() && now.faults.is_empty() {
            return Ok(None);
        }
        let known = match &ask.since {
            Some(since) if full_sha(since) => self.list_at(repos, project, since, &main.commit).await?,
            _ => None,
        };
        // Thousands of texts are searched: not where others wait for an answer.
        let page = tokio::task::spawn_blocking(move || Page::of(&main.commit, &now, known.as_deref(), &ask)).await;
        page.map(Some).map_err(|e| broken(&e))
    }

    /// The findings of an earlier commit of main; nothing when it is none, as after a new import.
    async fn list_at(
        &self,
        repos: &Repos,
        project: &str,
        commit: &str,
        main: &str,
    ) -> Result<Option<Arc<Findings>>, GitError> {
        if !matches!(repos.is_ancestor(project, commit, main).await, Ok(true)) {
            return Ok(None);
        }
        match repos.ids(project, commit, &[FINDINGS]).await?.into_iter().next().flatten() {
            Some(tree) => self.list(repos, project, commit, &tree).await.map(Some),
            None => Ok(Some(Arc::default())),
        }
    }

    async fn list(&self, repos: &Repos, project: &str, commit: &str, tree: &str) -> Result<Arc<Findings>, GitError> {
        let mut lists = self.lists.lock().await;
        if let Some(list) = lists.iter_mut().find(|list| list.tree == tree && list.project == project) {
            list.used = Instant::now();
            return Ok(Arc::clone(&list.findings));
        }
        let findings = Arc::new(read(repos, project, commit).await?);
        lists.retain(|list| list.used.elapsed() < LIST_FOR);
        while lists.len() >= LISTS {
            let Some(oldest) = lists.iter().enumerate().min_by_key(|(_, list)| list.used).map(|(at, _)| at) else {
                break;
            };
            lists.swap_remove(oldest);
        }
        let (project, tree) = (project.to_owned(), tree.to_owned());
        lists.push(List { project, tree, used: Instant::now(), findings: Arc::clone(&findings) });
        Ok(findings)
    }
}

/// What `ask` asks for of the panel's sample.
#[must_use]
pub fn sample(file: &str, text: &str, ask: &Ask) -> Page {
    /// The sample run's "now": 2026-12-18 14:22 UTC.
    const NOW: i64 = 1_797_603_720_000;
    let files = [(file.to_owned(), Ok(text.as_bytes().to_vec()))];
    Page::of("demo", &Findings::read(&files, NOW), None, ask)
}

/// The findings of a commit, read from git.
async fn read(repos: &Repos, project: &str, commit: &str) -> Result<Findings, GitError> {
    let mut files = repos.listed(project, commit, FINDINGS).await?;
    files.retain(|file| is_findings(&file.name));
    let ids: Vec<String> = files.iter().take(FILES).map(|file| file.id.clone()).collect();
    let mut held = repos.contents(project, &ids, (FILE_BYTES, ALL_BYTES)).await?.into_iter();
    let files = files
        .into_iter()
        .map(|file| {
            let bytes = match held.next() {
                Some(Held::Bytes(bytes)) => Ok(bytes),
                Some(Held::Long) => Err(format!("it holds more than {} MB and is left out", FILE_BYTES >> 20)),
                Some(Held::Over) => {
                    Err(format!("it is left out: at most {} MB are read of all files together", ALL_BYTES >> 20))
                }
                None => Err(format!("it is left out: at most {FILES} files are read")),
            };
            (format!("{FINDINGS}/{}", file.name), bytes)
        })
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || Findings::read(&files, now_ms())).await.map_err(|e| broken(&e))
}

fn broken(e: &tokio::task::JoinError) -> GitError {
    GitError::Git { args: "cat-file".into(), message: format!("what it said could not be read: {e}") }
}

fn is_findings(name: &str) -> bool {
    std::path::Path::new(name).extension().is_some_and(|ext| ext == "jsonl")
}

/// Why the files of the two that a task `changed` cannot stay as they are in `commit`, in words for
/// its agent. Nothing when they can be read, or when main's could not be read before: a project may
/// have used one of the names for something of its own.
///
/// # Errors
/// Git failed.
pub async fn unreadable(
    repos: &Repos,
    project: &str,
    commit: &str,
    changed: &[String],
) -> Result<Option<String>, GitError> {
    let progress = changed.iter().any(|file| file == PROGRESS);
    let mut found: Vec<&String> = changed.iter().collect();
    found.retain(|file| file.strip_prefix(FINDINGS).is_some_and(|name| is_findings(name.trim_start_matches('/'))));
    if !progress && found.is_empty() {
        return Ok(None);
    }
    let main = repos.rev(project, MAIN).await?;
    if progress && let Some(why) = numbers_fault(repos, project, commit).await? {
        let before = match &main {
            Some(main) => numbers_fault(repos, project, main).await?,
            None => None,
        };
        if before.is_none() {
            return Ok(Some(format!("{PROGRESS} cannot be shown to the owner: {why}")));
        }
    }
    if found.is_empty() {
        return Ok(None);
    }
    // An id that another file has too is named with the later of the two, whichever was changed.
    let mut faults = read(repos, project, commit).await?.faults;
    faults.retain(|fault| [Some(&fault.file), fault.first.as_ref()].iter().flatten().any(|file| found.contains(file)));
    if faults.is_empty() {
        return Ok(None);
    }
    if let Some(main) = &main {
        let before = read(repos, project, main).await?.faults;
        faults.retain(|fault| !before.iter().any(|old| old.file == fault.file));
    }
    let told: Vec<String> = faults.iter().take(3).map(Fault::to_string).collect();
    let more = match faults.len().saturating_sub(told.len()) {
        0 => String::new(),
        n => format!("; and {n} more"),
    };
    Ok((!told.is_empty()).then(|| format!("not every finding can be shown to the owner: {}{more}", told.join("; "))))
}

/// Why the numbers of a commit cannot be read; nothing when they can, or when there are none.
async fn numbers_fault(repos: &Repos, project: &str, commit: &str) -> Result<Option<String>, GitError> {
    let Some(id) = repos.ids(project, commit, &[PROGRESS]).await?.into_iter().next().flatten() else {
        return Ok(None);
    };
    let held = repos.contents(project, &[id], (progress::MAX_BYTES, progress::MAX_BYTES)).await?;
    Ok(match held.first() {
        Some(Held::Bytes(bytes)) => Form::read(bytes, now_ms()).err(),
        _ => Some(progress::too_long()),
    })
}

#[cfg(test)]
impl Results {
    /// Forgets how main was, as after a few seconds.
    pub(crate) fn later(&self) {
        self.mains.lock().unwrap().clear();
    }

    pub(crate) async fn kept(&self) -> usize {
        self.lists.lock().await.len()
    }
}
