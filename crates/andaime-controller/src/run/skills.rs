//! Skills: how good work of one kind is done, in any project.
//!
//! A skill is a `SKILL.md` as other agents read it too: a name, a line on when it applies, and the
//! text. Andaime comes with some (`skills/` in its repository), and a project may bring more, or
//! its own version of one, in `.agents/skills/<name>/SKILL.md`. A task gets at most two, picked by
//! what it changes; its agent may open the others, and the auditor of the change reads the same.
//! They are advice: a skill gives no rights and switches no check off, and what a project asks for
//! comes first.
//!
//! What only some of the work needs lies in a skill's parts, `references/<part>.md` beside its text:
//! an agent opens the one it needs. A skill's version covers its parts.
//!
//! The project's own standards are given out the same way: each of their sections may say what it
//! is for, and a task gets those that are for its files. An agent has little room for its work
//! when it carries what other tasks need.

mod on_main;
mod skill;
mod standards;
mod told;
mod tool;

pub(crate) use on_main::{KnownSkills, OnMain, on_main_of};
pub(crate) use skill::Skill;
pub use skill::{Comes, Part};
pub(crate) use standards::check_standards;
pub(crate) use told::{for_agent, for_auditor, for_pages, named};
pub(crate) use tool::ReadSkill;

use super::RunCtx;
use super::pages::Pages;
use crate::git::MAIN;
use andaime_agent::Playbook;
use andaime_store::TaskRow;
use on_main::on_main;
use skill::For;
use standards::standards_for;
use std::sync::{Arc, LazyLock};

/// A folder below `skills/`: its name, its `SKILL.md`, and its parts by name.
type Folder = (&'static str, &'static str, &'static [(&'static str, &'static str)]);
// `FILES`: all of them, by name.
include!(concat!(env!("OUT_DIR"), "/skills.rs"));

/// So many go with a task: long instructions make agents worse.
const AT_ONCE: usize = 2;
/// The most a project's skills may hold together, and one of them or of their parts, in bytes.
const MAX_BYTES: usize = 512 * 1024;
const MAX_TEXT: usize = 12 * 1024;
/// The most files looked at to tell what a folder holds.
const LOOKED_AT: usize = 400;

/// The skills Andaime comes with, by name. Each can be used: a test sees to it.
static BUILT_IN: LazyLock<Vec<Arc<Skill>>> = LazyLock::new(|| {
    let read = |(folder, text, parts): &(&str, &str, &[(&str, &str)])| {
        let parts = parts.iter().map(|(name, text)| Part::read(name, text)).collect();
        let skill = Skill::read(text, parts, false);
        skill.inspect_err(|why| tracing::error!(%folder, %why, "a skill of Andaime cannot be used")).ok().map(Arc::new)
    };
    FILES.iter().filter_map(read).collect()
});

/// The skills Andaime comes with, by name.
pub(crate) fn built_in() -> &'static [Arc<Skill>] {
    &BUILT_IN
}

/// What `files` stand for: a pattern that leaves open what it means is replaced by the files the
/// project has there. Tests count only where there is nothing else.
async fn meant(ctx: &RunCtx, files: &[String]) -> Vec<String> {
    let mut meant = Vec::new();
    let mut main = None;
    for file in files {
        let name = file.rsplit('/').next().unwrap_or(file);
        if !name.contains('*') || name.contains('.') {
            meant.push(file.clone());
            continue;
        }
        let project = &ctx.settings.project;
        if main.is_none() {
            main = ctx.repos.rev(project, MAIN).await.ok().flatten();
        }
        let folder: Vec<&str> = file.split('/').take_while(|part| !part.contains('*')).collect();
        let (Some(main), false) = (&main, folder.is_empty()) else { continue };
        let there = ctx.repos.names(project, main, &folder.join("/")).await.unwrap_or_default();
        meant.extend(there.into_iter().take(LOOKED_AT));
    }
    without_tests(meant)
}

/// The files that say what `task` is about: those it changed, those it is expected to change, or, for
/// one that may change any, a sample of all the project has.
async fn files_of(ctx: &RunCtx, task: &TaskRow, changed: &[String]) -> Vec<String> {
    let files = if changed.is_empty() { &task.data.files } else { changed };
    if !files.is_empty() || task.kind == "research" {
        return meant(ctx, files).await;
    }
    on_main(ctx).await.sample.clone()
}

/// `files` without those that only test the others, unless there are no others.
fn without_tests(mut files: Vec<String>) -> Vec<String> {
    let test = |f: &String| {
        let name = f.rsplit('/').next().unwrap_or(f);
        f.split('/').any(|part| matches!(part, "test" | "tests" | "__tests__" | "spec" | "fixtures"))
            || name.starts_with("test_")
            || name.contains("_test.")
            || name.contains(".test.")
            || name.contains(".spec.")
    };
    if !files.iter().all(test) {
        files.retain(|f| !test(f));
    }
    files
}

/// The skills that go with a task that changes `files`: the one that is for most of them, and one
/// more that is for a good part. A second one for the same kind of files, such as how a page looks,
/// comes only where no other kind has a good part.
fn fitting(skills: &[Arc<Skill>], research: bool, files: &[String], pages: &Pages) -> Vec<Arc<Skill>> {
    let mut found: Vec<(usize, &Arc<Skill>)> = if research {
        skills.iter().filter(|s| matches!(s.goes_with, For::Research)).map(|s| (1, s)).collect()
    } else {
        skills.iter().map(|s| (s.goes_with.covers(files, pages), s)).filter(|(n, _)| *n > 0).collect()
    };
    // What the project wrote for its own work comes first, and of two that are for as many files the
    // one that names them.
    found.sort_by_key(|(n, s)| (!s.own, std::cmp::Reverse(*n), !matches!(s.goes_with, For::Files(..))));
    let most = found.iter().map(|(n, _)| *n).max().unwrap_or(0);
    found.retain(|(n, _)| n * 4 >= most);
    let mut kinds = Vec::new();
    let (first, more): (Vec<_>, Vec<_>) = found.into_iter().partition(|(_, s)| {
        let kind = (s.own, std::mem::discriminant(&s.goes_with));
        let is_new = matches!(s.goes_with, For::Files(..)) || !kinds.contains(&kind);
        kinds.push(kind);
        is_new
    });
    first.into_iter().chain(more).take(AT_ONCE).map(|(_, s)| Arc::clone(s)).collect()
}

/// The skills of `task`, and the others its agent is told of: all but those for files that neither
/// the project nor the task has. Who writes the test of an outcome or the list of them is told all
/// of it already.
pub(crate) async fn of_task(ctx: &RunCtx, task: &TaskRow, changed: &[String]) -> (Vec<Arc<Skill>>, Vec<Arc<Skill>>) {
    let main = on_main(ctx).await;
    let mut files = if task.aside() { Vec::new() } else { files_of(ctx, task, changed).await };
    let with = if task.aside() {
        Vec::new()
    } else {
        fitting(&main.skills, task.kind == "research", &files, &ctx.settings.pages)
    };
    // A new file is not on main yet, and a pattern such as `db/**` stands for itself. What the task
    // says may name one too, as `docs/progress.json`.
    files.extend(changed.iter().chain(&task.data.files).cloned());
    let words = task.data.description.split(|c: char| c.is_whitespace() || "`'\"(),;:".contains(c));
    files.extend(words.map(|w| w.trim_end_matches('.')).filter(|w| w.contains(['.', '/'])).map(str::to_owned));
    let told = |s: &&Arc<Skill>| {
        with.iter().all(|w| w.name != s.name)
            && (!main.idle.contains(&s.name) || s.goes_with.covers(&files, &ctx.settings.pages) > 0)
    };
    let rest = main.skills.iter().filter(told).cloned().collect();
    (with, rest)
}

/// The project's standards as far as `task` needs them: those for the files it changes. Who writes
/// the test of an outcome or the list of them changes nothing of the project.
pub(crate) async fn standards_of(ctx: &RunCtx, task: &TaskRow, changed: &[String]) -> Option<Playbook> {
    let standards = ctx.settings.standards.as_ref()?;
    let files = if task.aside() { None } else { Some(files_of(ctx, task, changed).await) };
    Some(standards_for(standards, task.kind == "research", files.as_deref(), &ctx.settings.pages))
}

/// `playbook` with the project's `standards` below it.
pub(crate) fn with_standards(playbook: &Playbook, standards: Option<&Playbook>) -> Playbook {
    let mut both = playbook.clone();
    if let Some(s) = standards {
        both.text = format!("{}\n\n# {}\n\n{}", both.text.trim_end(), s.name, s.text);
    }
    both
}

/// The names and versions of `skills`, as a task remembers them.
pub(crate) fn ids(skills: &[Arc<Skill>]) -> Vec<String> {
    skills.iter().map(|s| s.id()).collect()
}

#[cfg(test)]
#[path = "skills_tests.rs"]
mod tests;
