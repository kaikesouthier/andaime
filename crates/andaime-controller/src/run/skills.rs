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

use super::pages::Pages;
use super::{Caller, ControllerTool, RunCtx};
use crate::git::{MAIN, Repos};
use andaime_agent::{HostResult, Playbook};
use andaime_core::ToolSpec;
use andaime_store::TaskRow;
use async_trait::async_trait;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// A folder below `skills/`: its name, its `SKILL.md`, and its parts by name.
type Folder = (&'static str, &'static str, &'static [(&'static str, &'static str)]);
// `FILES`: all of them, by name.
include!(concat!(env!("OUT_DIR"), "/skills.rs"));

/// Where a project keeps its own.
const FOLDER: &str = ".agents/skills";
/// So many go with a task: long instructions make agents worse.
const AT_ONCE: usize = 2;
/// The most a project's skills may hold together, and one of them or of their parts, in bytes.
const MAX_BYTES: usize = 512 * 1024;
const MAX_TEXT: usize = 12 * 1024;
/// The most files looked at to tell what a folder holds.
const LOOKED_AT: usize = 400;
/// What `read_skill` calls the project's standards.
const STANDARDS: &str = "standards";

/// Where a skill's parts lie, below its folder.
const PARTS: &str = "references/";
/// The heading of a skill below which it names its parts.
const MORE: &str = "## More";

/// The skills Andaime comes with, by name. Each can be used: a test sees to it.
static BUILT_IN: LazyLock<Vec<Arc<Skill>>> = LazyLock::new(|| {
    let read = |(folder, text, parts): &(&str, &str, &[(&str, &str)])| {
        let parts = parts.iter().map(|(name, text)| Part::read(name, text)).collect();
        let skill = Skill::read(text, parts, false);
        skill.inspect_err(|why| tracing::error!(%folder, %why, "a skill of Andaime cannot be used")).ok().map(Arc::new)
    };
    FILES.iter().filter_map(read).collect()
});

/// What a skill is for.
#[derive(Clone, Debug)]
enum For {
    /// Files that show on a page, as the project says which those are.
    Pages,
    /// Files of a program that do not.
    Programs,
    /// Research tasks.
    Research,
    /// These files, and the patterns that say which.
    Files(GlobSet, Vec<String>),
    /// Nothing says so: an agent opens it when its description fits.
    Asked,
}

/// How a skill comes to an agent, as the panel says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Comes {
    Pages,
    Programs,
    Research,
    Files,
    /// The agent opens it itself.
    Asked,
}

/// A part of a skill that is read only when it is needed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Part {
    pub name: String,
    pub text: String,
}

impl Part {
    fn read(name: &str, text: &str) -> Self {
        Self { name: name.to_owned(), text: plain(text).trim().to_owned() }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Skill {
    pub name: String,
    pub about: String,
    pub text: String,
    pub parts: Vec<Part>,
    /// Says which text this is, its parts among it.
    pub version: String,
    /// It comes from the project.
    pub own: bool,
    goes_with: For,
}

/// Which programs a project is written in, by the names of their files.
static PROGRAMS: LazyLock<GlobSet> = LazyLock::new(|| {
    let usual = [
        "**/*.{rs,go,py,rb,php,java,kt,kts,scala,cs,fs,c,h,cc,cpp,hpp,m,mm,swift,zig,nim,ex,exs,erl,hs,ml,clj,lua,pl,r,jl}",
        "**/*.{js,mjs,cjs,ts,mts,cts,sh,bash,zsh,ps1,sql,proto,graphql,tf,nix}",
        "**/{Makefile,Dockerfile,Containerfile,Justfile,justfile}",
    ];
    globs(usual).unwrap_or_default()
});

fn globs<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Result<GlobSet, String> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        // `*.css` means it wherever it lies.
        let pattern = if pattern.contains('/') { pattern.to_owned() } else { format!("**/{pattern}") };
        let glob = GlobBuilder::new(&pattern).literal_separator(true).build();
        set.add(glob.map_err(|e| format!("`{pattern}` is no file pattern: {e}"))?);
    }
    set.build().map_err(|e| e.to_string())
}

impl For {
    /// Reads `pages`, `programs`, `research` or file patterns.
    fn read(value: &str) -> Result<Self, String> {
        Ok(match value {
            "pages" => Self::Pages,
            "programs" => Self::Programs,
            "research" => Self::Research,
            patterns => Self::Files(
                globs(patterns.split_whitespace())?,
                patterns.split_whitespace().map(str::to_owned).collect(),
            ),
        })
    }

    /// How many of `files` it means.
    fn covers(&self, files: &[String], pages: &Pages) -> usize {
        let is = |f: &&String| match self {
            Self::Pages => pages.shows(f),
            Self::Programs => PROGRAMS.is_match(f.as_str()) && !pages.shows(f),
            Self::Files(set, _) => set.is_match(f.as_str()),
            Self::Research | Self::Asked => false,
        };
        files.iter().filter(is).count()
    }
}

/// One section of the project's standards.
struct Section<'a> {
    title: &'a str,
    /// Nothing: it is for every task.
    goes_with: Option<For>,
    text: String,
}

/// The sections of a project's `standards`: each begins at a heading `## …`, and a line `for: …`
/// right below it says what it is for, in the words a skill uses. What stands before the first
/// heading is for every task.
fn sections(standards: &str) -> Result<Vec<Section<'_>>, String> {
    let mut found = vec![Section { title: "", goes_with: None, text: String::new() }];
    let (mut code, mut below) = (false, false);
    for line in standards.lines() {
        code ^= line.trim_start().starts_with("```");
        if let Some(title) = line.strip_prefix("## ").filter(|_| !code) {
            found.push(Section { title: title.trim(), goes_with: None, text: String::new() });
            below = true;
        } else if let Some(value) = line.strip_prefix("for:").filter(|_| below) {
            let goes_with = For::read(value.trim()).map_err(|why| format!("the section `{}`: {why}", title(&found)))?;
            if let Some(section) = found.last_mut() {
                section.goes_with = Some(goes_with);
            }
            below = false;
            continue;
        } else if !line.trim().is_empty() {
            below = false;
        }
        if let Some(section) = found.last_mut() {
            section.text.push_str(line);
            section.text.push('\n');
        }
    }
    Ok(found)
}

fn title<'a>(sections: &[Section<'a>]) -> &'a str {
    sections.last().map_or("", |s| s.title)
}

/// Whether each section of a project's `standards` says rightly what it is for.
///
/// # Errors
/// The first that does not, and why.
pub(crate) fn check_standards(standards: &str) -> Result<(), String> {
    sections(standards).map(|_| ())
}

/// The part of the project's `standards` that is for `files`; all of it when those are not known.
fn standards_for(standards: &Playbook, research: bool, files: Option<&[String]>, pages: &Pages) -> Playbook {
    let Ok(all) = sections(&standards.text) else { return standards.clone() };
    let (mut text, mut left_out) = (String::new(), Vec::new());
    for section in all {
        let fits = match (&section.goes_with, files) {
            (None, _) => true,
            (Some(For::Research), _) => research,
            (Some(_), Some([])) => !research,
            (Some(goes_with), Some(files)) => goes_with.covers(files, pages) > 0,
            (Some(_), None) => false,
        };
        if fits {
            text.push_str(&section.text);
        } else {
            left_out.push(section.title);
        }
    }
    if !left_out.is_empty() {
        let _ = write!(
            text,
            "\nThe project asks more of other files: {}. When your work gets there, read it first: `read_skill` with \
             the name `{STANDARDS}`.\n",
            left_out.join(", ")
        );
    }
    Playbook { name: standards.name.clone(), text: text.trim().to_owned() }
}

/// The text of a file, whatever system it was written on.
fn plain(file: &str) -> String {
    file.trim_start_matches('\u{feff}').replace("\r\n", "\n")
}

impl Skill {
    /// Reads a `SKILL.md`: `name`, `description` and, in `metadata`, `for` (`pages`, `programs`,
    /// `research` or file patterns), then the text. Anything else at its top is left alone.
    ///
    /// # Errors
    /// It cannot be used: says why.
    fn read(file: &str, parts: Vec<Part>, own: bool) -> Result<Self, String> {
        let file = plain(file);
        let top = file.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n"));
        let (top, text) = top.ok_or("it does not start with its name and description between two lines `---`")?;
        let (mut name, mut about, mut goes_with) = (String::new(), String::new(), For::Asked);
        let mut folded = false;
        for line in top.lines() {
            let inner = line.starts_with([' ', '\t']);
            // A description may go on over several lines.
            if inner && folded {
                about = format!("{about} {}", line.trim()).trim().to_owned();
                continue;
            }
            folded = false;
            let Some((key, value)) = line.trim().split_once(':') else { continue };
            let value = value.trim().trim_matches(['"', '\'']).trim();
            match (inner, key.trim()) {
                (false, "name") => value.clone_into(&mut name),
                (false, "description") => {
                    folded = true;
                    if !matches!(value, "|" | ">" | "|-" | ">-") {
                        value.clone_into(&mut about);
                    }
                }
                (true, "for") => goes_with = For::read(value)?,
                _ => {}
            }
        }
        let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if name.is_empty() || name.len() > 64 || !name.chars().all(allowed) {
            return Err(format!("`{name}` is no name for a skill: use small letters, digits and `-`"));
        }
        if about.is_empty() || text.trim().is_empty() {
            return Err("it has no description or no text".into());
        }
        if text.len() > MAX_TEXT {
            return Err(format!("it holds {} bytes; at most {MAX_TEXT} fit", text.len()));
        }
        let text = text.trim().to_owned();
        let version = version(&text, &parts);
        Ok(Self { name, about: about.chars().take(1024).collect(), text, parts, version, own, goes_with })
    }

    /// Its name and version, as a task remembers it.
    pub(crate) fn id(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }

    /// How it comes to an agent, and the file patterns that decide it, if they do.
    pub(crate) fn comes(&self) -> (Comes, &[String]) {
        match &self.goes_with {
            For::Pages => (Comes::Pages, &[]),
            For::Programs => (Comes::Programs, &[]),
            For::Research => (Comes::Research, &[]),
            For::Files(_, patterns) => (Comes::Files, patterns),
            For::Asked => (Comes::Asked, &[]),
        }
    }

    /// Its text, or its `part`, which may be called `locks`, `locks.md` or `references/locks.md`.
    ///
    /// # Errors
    /// It has no such part: says which it has.
    fn open(&self, part: &str) -> Result<String, String> {
        let names = self.parts.iter().map(|p| format!("`{}`", p.name)).collect::<Vec<_>>().join(", ");
        if part.is_empty() {
            let more = format!("\n\nParts, to open with `part`: {names}.");
            return Ok(format!("{}{}", self.text, if self.parts.is_empty() { "" } else { &more }));
        }
        let wanted = part.strip_prefix(PARTS).unwrap_or(part);
        let wanted = wanted.strip_suffix(".md").unwrap_or(wanted);
        if let Some(part) = self.parts.iter().find(|p| p.name == wanted) {
            return Ok(part.text.clone());
        }
        Err(if self.parts.is_empty() {
            format!("the skill `{}` has no parts; leave `part` out", self.name)
        } else {
            format!("the skill `{}` has no part `{wanted}`. It has: {names}", self.name)
        })
    }
}

/// The version of a skill: another one as soon as its text or one of its parts changes.
fn version(text: &str, parts: &[Part]) -> String {
    let mut all = text.to_owned();
    for part in parts {
        let _ = write!(all, "\0{}\0{}", part.name, part.text);
    }
    Playbook { name: String::new(), text: all }.version()
}

/// What a commit of the project's main says about skills. Every packet needs it, and to list all of a
/// repository for each would cost more than the rest of the packet.
#[derive(Debug, Default)]
pub(crate) struct OnMain {
    commit: String,
    /// Andaime's skills and the project's: one of the project's stands in for one with its name.
    pub skills: Vec<Arc<Skill>>,
    /// Those for files of which the project has none: a packet does not name them.
    idle: HashSet<String>,
    /// Some of the project's files, from all of it.
    sample: Vec<String>,
}

/// The last commit a run was asked about.
#[derive(Debug, Default)]
pub(crate) struct KnownSkills(Mutex<Arc<OnMain>>);

impl KnownSkills {
    fn at(&self, commit: &str) -> Option<Arc<OnMain>> {
        let last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        (last.commit == commit).then(|| Arc::clone(&last))
    }

    fn keep(&self, found: &Arc<OnMain>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(found);
    }
}

impl OnMain {
    /// For the commit with the project's skill files `own` and all its files `names`.
    pub(crate) fn new(project: &str, commit: String, own: &BTreeMap<String, Vec<u8>>, names: Vec<String>) -> Self {
        let mut skills = BUILT_IN.clone();
        for (path, bytes) in own {
            let Some(folder) = path.strip_suffix("/SKILL.md").filter(|folder| !folder.contains('/')) else { continue };
            match Skill::read(&String::from_utf8_lossy(bytes), parts_of(project, folder, own), true) {
                Ok(skill) => {
                    skills.retain(|s| s.name != skill.name);
                    skills.push(Arc::new(skill));
                }
                Err(why) => tracing::warn!(%project, %path, %why, "a skill of the project cannot be used"),
            }
        }
        let none =
            |s: &&Arc<Skill>| matches!(&s.goes_with, For::Files(set, _) if !names.iter().any(|f| set.is_match(f)));
        let idle = skills.iter().filter(none).map(|s| s.name.clone()).collect();
        let files = without_tests(names);
        let every = files.len().div_ceil(LOOKED_AT).max(1);
        Self { commit, skills, idle, sample: files.into_iter().step_by(every).collect() }
    }
}

/// The parts of the skill in `folder`, of the project's skill files `own`.
fn parts_of(project: &str, folder: &str, own: &BTreeMap<String, Vec<u8>>) -> Vec<Part> {
    let below = format!("{folder}/{PARTS}");
    let mut parts = Vec::new();
    for (path, bytes) in own {
        let name = path.strip_prefix(&below).and_then(|file| file.strip_suffix(".md"));
        let Some(name) = name.filter(|name| !name.contains('/')) else { continue };
        if bytes.len() > MAX_TEXT {
            tracing::warn!(%project, %path, bytes = bytes.len(), "a part of a skill is too long to be used");
            continue;
        }
        parts.push(Part::read(name, &String::from_utf8_lossy(bytes)));
    }
    parts
}

/// The skills Andaime comes with, by name.
pub(crate) fn built_in() -> &'static [Arc<Skill>] {
    &BUILT_IN
}

/// What the main of the run's project says about skills now.
async fn on_main(ctx: &RunCtx) -> Arc<OnMain> {
    on_main_of(&ctx.repos, &ctx.settings.project, &ctx.known.skills).await
}

/// What the main of `project` says about skills now; `known` is what was read of it last.
pub(crate) async fn on_main_of(repos: &Repos, project: &str, known: &KnownSkills) -> Arc<OnMain> {
    let read = async {
        let Some(main) = repos.rev(project, MAIN).await? else { return Ok(None) };
        if let Some(found) = known.at(&main) {
            return Ok(Some(found));
        }
        let own = repos.files(project, &main, FOLDER, MAX_BYTES).await?;
        let names = repos.names(project, &main, "").await?;
        let found = Arc::new(OnMain::new(project, main, &own, names));
        known.keep(&found);
        Ok(Some(found))
    };
    let found = read.await.unwrap_or_else(|error: crate::git::GitError| {
        tracing::warn!(%project, %error, "the project's skills could not be read");
        None
    });
    found.unwrap_or_else(|| Arc::new(OnMain::new(project, String::new(), &BTreeMap::new(), Vec::new())))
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

/// The texts, as a part of a longer message. Who reads them without `read_skill` is not told of the
/// parts.
fn texts(skills: &[Arc<Skill>], parts: bool) -> String {
    let mut s = String::new();
    for skill in skills {
        let (mut code, mut told) = (false, true);
        for line in skill.text.lines() {
            code ^= line.trim_start().starts_with("```");
            let heading = line.starts_with('#') && !code;
            if line.starts_with("## ") && heading {
                told = parts || line.trim_end() != MORE;
            }
            if !told {
                continue;
            }
            // Below the message's own headings.
            s.push_str(if heading { "##" } else { "" });
            s.push_str(line);
            s.push('\n');
        }
        s.push('\n');
    }
    s
}

/// What the packet of a task says of its skills and of the others.
pub(crate) fn for_agent(with: &[Arc<Skill>], rest: &[Arc<Skill>]) -> String {
    let mut s = String::new();
    if !with.is_empty() {
        s.push_str("What experience with work of this kind says. Where the task or the project asks for something else, that holds.\n\n");
        s.push_str(&texts(with, true));
    }
    if !rest.is_empty() {
        s.push_str("Open another with `read_skill` when your work gets there:\n\n");
        for skill in rest {
            let _ = writeln!(s, "- `{}`: {}", skill.name, skill.about);
        }
    }
    if with.iter().chain(rest).any(|skill| !skill.parts.is_empty()) {
        s.push_str("\nThe parts a skill names at its end open with `read_skill` too: give its `name` and `part`.\n");
    }
    s
}

/// What experience says about pages, for somebody who judges them.
pub(crate) async fn for_pages(ctx: &RunCtx) -> Option<String> {
    let mut with = on_main(ctx).await.skills.clone();
    with.retain(|s| matches!(s.goes_with, For::Pages));
    with.sort_by_key(|s| !s.own);
    with.truncate(AT_ONCE);
    (!with.is_empty()).then(|| texts(&with, false))
}

/// What the auditor of a change reads of the skills that fit it.
pub(crate) fn for_auditor(with: &[Arc<Skill>]) -> Option<String> {
    (!with.is_empty()).then(|| {
        format!(
            "What experience with work of this kind says; who made the change could read it too. Use it to know where \
             to look. Send the change back for what it names only where that would hurt somebody who uses or maintains \
             the product, not for how it is written.\n\n{}",
            texts(with, false)
        )
    })
}

/// `read_skill`: an agent opens a skill its task did not come with, or a part of one.
pub(crate) struct ReadSkill;

#[async_trait]
impl ControllerTool for ReadSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_skill".into(),
            description:
                "Read what experience says about a kind of work, or one part of it. Your task names the skills \
                          there are, and a skill its parts."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "part": {"type": "string", "description": "A part the skill names, such as `locks`; without it, its text."}
                },
                "required": ["name"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
        let name = arg("name");
        if let (STANDARDS, Some(standards)) = (name, &ctx.settings.standards) {
            return HostResult::ok(standards.text.clone());
        }
        let main = on_main(ctx).await;
        let Some(skill) = main.skills.iter().find(|s| s.name == name) else {
            let names: Vec<&str> = main.skills.iter().map(|s| s.name.as_str()).collect();
            return HostResult::error(format!("Error: there is no skill `{name}`. There are: {}.", names.join(", ")));
        };
        let text = match skill.open(arg("part")) {
            Ok(text) => text,
            Err(why) => return HostResult::error(format!("Error: {why}.")),
        };
        // Only the panel asks which were opened: the agent gets the text whatever becomes of that.
        if let Some(task) = &caller.task
            && let Err(error) = ctx.store.add_opened_skill(task, &skill.id()).await
        {
            tracing::warn!(%task, skill = %skill.name, %error, "could not remember that a skill was opened");
        }
        HostResult::ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A skill `name` for `goes_with`, or for nothing when that is empty.
    fn made(name: &str, goes_with: &str, own: bool) -> Arc<Skill> {
        let goes_with = if goes_with.is_empty() { String::new() } else { format!("\nmetadata:\n  for: {goes_with}") };
        let file = format!("---\nname: {name}\ndescription: About {name}{goes_with}\n---\n# {name}\n\nText.");
        Arc::new(Skill::read(&file, Vec::new(), own).unwrap())
    }

    fn names(skills: &[Arc<Skill>]) -> Vec<&str> {
        skills.iter().map(|s| s.name.as_str()).collect()
    }

    /// The sizes `skills/README.md` asks for.
    const TEXT_AT_MOST: usize = 5_500;
    const PART_AT_MOST: usize = 8_000;
    const PARTS_AT_MOST: usize = 4;

    #[test]
    fn those_andaime_comes_with_can_be_used() {
        assert!(FILES.len() >= 3, "{}", FILES.len());
        assert!(FILES.iter().map(|(folder, ..)| folder).is_sorted());
        for (folder, text, parts) in FILES {
            let read = Skill::read(text, Vec::new(), false).unwrap_or_else(|why| panic!("skills/{folder}: {why}"));
            assert_eq!(read.name, *folder, "a skill is called what its folder is");
            let size = plain(text).len();
            assert!(size <= TEXT_AT_MOST, "skills/{folder}/SKILL.md holds {size} bytes; at most {TEXT_AT_MOST}");
            assert!(parts.len() <= PARTS_AT_MOST, "skills/{folder} has {} parts", parts.len());

            // It names every part it has, and has every part it names.
            let more = read.text.split_once("\n## More\n").map_or("", |(_, more)| more);
            for (part, text) in *parts {
                let size = plain(text).trim().len();
                assert!((1..=PART_AT_MOST).contains(&size), "skills/{folder}/references/{part}.md holds {size} bytes");
                assert!(more.contains(&format!("{PARTS}{part}.md")), "skills/{folder} does not name its part {part}");
            }
            for named in more.split(PARTS).skip(1).filter_map(|rest| rest.split_once(".md")) {
                assert!(parts.iter().any(|(part, _)| *part == named.0), "skills/{folder} names no part `{}`", named.0);
            }
        }
        assert_eq!(BUILT_IN.len(), FILES.len());
    }

    #[test]
    fn a_skill_written_for_other_agents_can_be_read() {
        let file = "---\r\nname: pdf-forms\r\ndescription: >-\r\n  Fills in forms:\r\n  all of them.\r\nlicense: MIT\r\n---\r\n# Forms\r\n\r\nText.\r\n";
        let skill = Skill::read(file, Vec::new(), true).unwrap();
        assert_eq!((skill.name.as_str(), skill.about.as_str()), ("pdf-forms", "Fills in forms: all of them."));
        assert!(matches!(skill.goes_with, For::Asked) && skill.text == "# Forms\n\nText.");
        let with = |top: &str| Skill::read(&format!("---\n{top}\n---\ntext"), Vec::new(), true);
        for bad in ["name: A b\ndescription: x", "name: a", "name: a\ndescription: b\nmetadata:\n  for: \"[\""] {
            assert!(with(bad).is_err(), "{bad}");
        }
        assert!(Skill::read("# No top", Vec::new(), true).is_err());
    }

    #[test]
    fn file_patterns_may_stand_in_quotes() {
        for goes_with in ["\"*.sql db/**\"", "'*.sql db/**'", "*.sql db/**"] {
            let skill = made("databases", goes_with, false);
            assert_eq!(skill.comes(), (Comes::Files, &["*.sql".to_owned(), "db/**".to_owned()][..]), "{goes_with}");
            let files = ["db/seed.txt", "core/a.sql", "core/a.py"].map(str::to_owned);
            assert_eq!(skill.goes_with.covers(&files, &Pages::default()), 2, "{goes_with}");
        }
    }

    #[test]
    fn a_part_opens_by_any_of_its_names_and_changes_the_version() {
        let file =
            "---\nname: databases\ndescription: Data\n---\n# Databases\n\n## More\n\n- `references/locks.md`: waits";
        let with = |parts: &[(&str, &str)]| {
            Skill::read(file, parts.iter().map(|(name, text)| Part::read(name, text)).collect(), false).unwrap()
        };
        let bare = with(&[]);
        assert_eq!(
            bare.version,
            Playbook { name: String::new(), text: bare.text.clone() }.version(),
            "as before parts"
        );
        assert_eq!(bare.open("").unwrap(), bare.text);
        assert!(bare.open("locks").unwrap_err().contains("has no parts"));

        let skill = with(&[("locks", "# Locks\r\n\r\nWait.\r\n"), ("moves", "Step by step.")]);
        for name in ["locks", "locks.md", "references/locks.md"] {
            assert_eq!(skill.open(name).unwrap(), "# Locks\n\nWait.", "{name}");
        }
        assert!(skill.open("").unwrap().ends_with("Parts, to open with `part`: `locks`, `moves`."));
        let unknown = skill.open("references/keys.md").unwrap_err();
        assert_eq!(unknown, "the skill `databases` has no part `keys`. It has: `locks`, `moves`");

        let changed = with(&[("locks", "# Locks\n\nWait longer."), ("moves", "Step by step.")]);
        let same = with(&[("locks", "# Locks\n\nWait."), ("moves", "Step by step.")]);
        assert!(skill.version == same.version && skill.version != changed.version && skill.version != bare.version);
    }

    #[test]
    fn a_task_gets_what_fits_its_files() {
        let skills = [
            made("backend", "programs", false),
            made("databases", "\"*.sql db/**\"", false),
            made("frontend", "pages", false),
            made("looks", "pages", false),
            made("money", "", false),
            made("research", "research", false),
        ];
        let picked = |research, files: &[&str]| {
            let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
            fitting(&skills, research, &files, &Pages::default()).iter().map(|s| s.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(picked(false, &["site/a.css", "site/b.html"]), ["frontend", "looks"]);
        assert_eq!(picked(false, &["core/ledger.py", "core/a.go"]), ["backend"]);
        assert_eq!(picked(false, &["app/page.tsx", "app/list.tsx", "app/api/route.ts"]), ["frontend", "backend"]);
        assert_eq!(picked(false, &["migrations/0004_x.sql"]), ["databases", "backend"], "the one that names it first");
        assert_eq!(picked(true, &["docs/research/a.md"]), ["research"]);
        assert!(picked(false, &["LICENSE", "data.bin"]).is_empty());
        let many: Vec<String> = (0..9).map(|n| format!("app/{n}.tsx")).chain(["build.sh".to_owned()]).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(picked(false, &many), ["frontend", "looks"], "one script among many pages");
    }

    #[test]
    fn a_task_gets_the_standards_for_its_files() {
        let text = "Trust first.\n\n## Look\nfor: pages\n\nOne grid.\n\n## Money\nfor: core/ledger* *.sql\nWhole cents.\n\n\
                    ## Sources\nfor: research\nTwo each.\n\n## Proof\nNo check may skip.\n```\n## not a heading\n```\n";
        let all = Playbook { name: "What counts".into(), text: text.into() };
        let of = |research, files: Option<&[&str]>| {
            let files: Option<Vec<String>> = files.map(|f| f.iter().map(|f| (*f).to_owned()).collect());
            standards_for(&all, research, files.as_deref(), &Pages::default()).text
        };
        let page = of(false, Some(&["site/a.css"]));
        assert!(
            page.starts_with("Trust first.") && page.contains("## Look\n\nOne grid.") && !page.contains("for:"),
            "{page}"
        );
        assert!(page.contains("## Proof\nNo check may skip.\n```\n## not a heading\n```"), "{page}");
        assert!(!page.contains("Whole cents") && page.contains("of other files: Money, Sources."), "{page}");
        assert!(of(false, Some(&["db/x.sql"])).contains("Whole cents."));
        let research = of(true, Some(&["docs/research/a.md"]));
        assert!(research.contains("Two each.") && !research.contains("One grid."), "{research}");
        let unknown = of(false, Some(&[]));
        assert!(unknown.contains("One grid.") && unknown.contains("Whole cents."), "nothing says it is not needed");
        assert!(!of(false, None).contains("One grid."), "it changes no file of the project");

        assert!(check_standards(text).is_ok());
        assert!(check_standards("## Look\nfor: [").unwrap_err().contains("the section `Look`"));
        let plain = Playbook { name: "n".into(), text: "## A\nText for: all".into() };
        assert_eq!(standards_for(&plain, false, Some(&[]), &Pages::default()).text, plain.text);
    }

    #[test]
    fn what_the_project_wrote_comes_first() {
        let own = "---\nname: ledger\ndescription: Money\nmetadata:\n  for: core/ledger*\n---\n# Ledger\n```sh\n# all\nmake\n```\nCount twice.\n\n## More\n\n- `references/rounding.md`: cents\n\n## Last\n\nSee.";
        let own = Skill::read(own, vec![Part::read("rounding", "Half up.")], true).unwrap();
        let skills = [made("backend", "programs", false), made("frontend", "pages", false), Arc::new(own)];
        let files = ["core/a.py", "core/b.py", "core/ledger.py"].map(str::to_owned);
        let with = fitting(&skills, false, &files, &Pages::default());
        assert_eq!(names(&with), ["ledger", "backend"]);

        let told = for_agent(&with, &skills[1..2]);
        for part in [
            "### ledger\n",
            "```sh\n# all\nmake\n```\nCount twice.",
            "#### More\n",
            "### backend",
            "- `frontend`: About frontend",
            "give its `name` and `part`",
        ] {
            assert!(told.to_lowercase().contains(&part.to_lowercase()), "{part}: {told}");
        }
        assert!(!for_agent(&skills[..2], &[]).contains("`part`"), "none of them has any");
        let judged = for_auditor(&with).unwrap();
        assert!(judged.contains("Count twice.") && judged.contains("#### Last\n\nSee."), "{judged}");
        assert!(!judged.contains("rounding"), "who cannot open a part is not told of it: {judged}");
        assert!(for_auditor(&[]).is_none());
        assert_eq!(ids(&with)[0].split_once('@').unwrap().1.len(), 8);
    }

    #[tokio::test]
    async fn a_project_brings_its_own_and_a_folder_is_looked_into() {
        let kit = crate::run::testkit::Kit::new().await;
        let git = crate::run::tools::testgit::TestGit::new(&kit).await;
        let own = "---\nname: backend\ndescription: Ours\nmetadata:\n  for: programs\n---\nAs we do it.";
        let long = "x".repeat(MAX_TEXT + 1);
        let files = [
            (".agents/skills/backend/SKILL.md", own),
            (".agents/skills/backend/more.md", "not a skill"),
            (".agents/skills/backend/references/queues.md", "One at a time."),
            (".agents/skills/backend/references/long.md", &long),
            (".agents/skills/broken/SKILL.md", "no top"),
            ("core/api/a.py", "1"),
            ("core/tests/test_a.py", "2"),
            ("web/parts/a.css", "3"),
        ];
        let main = git.commit_all_on(&git.rev("main").unwrap(), "task/T-9", &files);
        git.push(&main, "main");

        let id = kit.add_task("Mend the core").await;
        let mut task = kit.ctx.store.task(&id).await.unwrap().unwrap();
        task.data.files = vec!["core/**".into()];
        let (with, rest) = of_task(&kit.ctx, &task, &[]).await;
        assert_eq!((names(&with)[0], with[0].own, with[0].parts.len()), ("backend", true, 1));
        assert!(names(&rest).contains(&"frontend") && !names(&rest).contains(&"backend"), "{:?}", names(&rest));
        task.data.files = vec!["web/parts/**".into()];
        assert!(names(&of_task(&kit.ctx, &task, &[]).await.0).contains(&"frontend"));
        assert_eq!(of_task(&kit.ctx, &task, &["core/api/a.py".into()]).await.0[0].name, "backend", "what it changed");
        task.data.files.clear();
        let any = files_of(&kit.ctx, &task, &[]).await;
        assert!(any.contains(&"core/api/a.py".into()) && any.contains(&"web/parts/a.css".into()), "{any:?}");
        assert!(!any.contains(&"core/tests/test_a.py".into()), "{any:?}");
        assert_eq!(of_task(&kit.ctx, &task, &[]).await.0.len(), 2, "it may change any file, so it reads two");
        task.kind = "research".into();
        assert!(files_of(&kit.ctx, &task, &[]).await.is_empty());
    }

    #[tokio::test]
    async fn a_skill_for_files_nobody_has_is_not_named_but_opens() {
        let kit = crate::run::testkit::Kit::new().await;
        let git = crate::run::tools::testgit::TestGit::new(&kit).await;
        let own = "---\nname: ledgers\ndescription: Money\nmetadata:\n  for: \"*.ledger books/**\"\n---\nCount twice.";
        let main =
            git.commit_all_on(&git.rev("main").unwrap(), "task/T-9", &[(".agents/skills/ledgers/SKILL.md", own)]);
        git.push(&main, "main");
        let id = kit.add_task("Mend the core").await;
        let mut task = kit.ctx.store.task(&id).await.unwrap().unwrap();
        let told = async |task: &TaskRow, changed: &[String]| {
            let (with, rest) = of_task(&kit.ctx, task, changed).await;
            with.iter().chain(&rest).any(|s| s.name == "ledgers")
        };
        task.data.files = vec!["core/a.py".into()];
        assert!(!told(&task, &[]).await, "no file of the project or the task is one");
        let known = kit.ctx.known.skills.at(&main).expect("what main holds is remembered");
        assert!(Arc::ptr_eq(&known, &on_main(&kit.ctx).await), "and not read again");
        task.data.files = vec!["core/a.py".into(), "books/**".into()];
        assert!(told(&task, &[]).await, "the task will make some");
        task.data.files = vec!["core/a.py".into()];
        assert!(told(&task, &["books/2026.txt".into()]).await, "it made one");
        task.data.description = "Write the sums to `books/sums.txt`.".into();
        assert!(told(&task, &[]).await, "it is asked for one");
        task.data.description.clear();

        let more = git.commit_all_on(&main, "task/T-10", &[("old/a.ledger", "1")]);
        git.push(&more, "main");
        assert!(told(&task, &[]).await, "main has one now");

        let caller =
            Caller { agent: "a".into(), session: 1, role: andaime_agent::Role::Builder, task: Some(id.clone()) };
        let read = async |args: Value| ReadSkill.call(&kit.ctx, &caller, "x", &args).await;
        assert_eq!(read(json!({"name": "ledgers"})).await.content, "Count twice.");
        let none = read(json!({"name": "cooking"})).await;
        assert!(none.is_error && none.content.contains("There are: ") && none.content.contains("ledgers"), "{none:?}");
        assert!(read(json!({"name": "ledgers", "part": "keys"})).await.is_error);

        // What it opened is kept once, and not what it came with.
        let opened = async || kit.ctx.store.task(&id).await.unwrap().unwrap();
        let ledgers = known.skills.iter().find(|s| s.name == "ledgers").unwrap().id();
        read(json!({"name": "ledgers"})).await;
        assert_eq!(opened().await.data.skills_opened, std::slice::from_ref(&ledgers));
        let backend = known.skills.iter().find(|s| s.name == "backend").unwrap();
        kit.ctx.store.set_task_skills(&id, &ids(std::slice::from_ref(backend))).await.unwrap();
        read(json!({"name": "backend"})).await;
        let kept = opened().await;
        assert_eq!((kept.data.skills, kept.data.skills_opened), (vec![backend.id()], vec![ledgers]));
        assert_eq!(kept.title, "Mend the core");
    }
}
