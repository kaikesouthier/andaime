//! One skill: how its `SKILL.md` is read, and what it is for.

use super::MAX_TEXT;
use crate::run::pages::Pages;
use andaime_agent::Playbook;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Serialize;
use std::fmt::Write as _;
use std::sync::LazyLock;

/// Where a skill's parts lie, below its folder.
pub(super) const PARTS: &str = "references/";

/// What a skill is for.
#[derive(Clone, Debug)]
pub(super) enum For {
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
    pub(super) fn read(name: &str, text: &str) -> Self {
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
    pub(super) goes_with: For,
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
    pub(super) fn read(value: &str) -> Result<Self, String> {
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
    pub(super) fn covers(&self, files: &[String], pages: &Pages) -> usize {
        let is = |f: &&String| match self {
            Self::Pages => pages.shows(f),
            Self::Programs => PROGRAMS.is_match(f.as_str()) && !pages.shows(f),
            Self::Files(set, _) => set.is_match(f.as_str()),
            Self::Research | Self::Asked => false,
        };
        files.iter().filter(is).count()
    }
}

/// The text of a file, whatever system it was written on.
pub(super) fn plain(file: &str) -> String {
    file.trim_start_matches('\u{feff}').replace("\r\n", "\n")
}

impl Skill {
    /// Reads a `SKILL.md`: `name`, `description` and, in `metadata`, `for` (`pages`, `programs`,
    /// `research` or file patterns), then the text. Anything else at its top is left alone.
    ///
    /// # Errors
    /// It cannot be used: says why.
    pub(super) fn read(file: &str, parts: Vec<Part>, own: bool) -> Result<Self, String> {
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
    pub(super) fn open(&self, part: &str) -> Result<String, String> {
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
pub(super) fn version(text: &str, parts: &[Part]) -> String {
    let mut all = text.to_owned();
    for part in parts {
        let _ = write!(all, "\0{}\0{}", part.name, part.text);
    }
    Playbook { name: String::new(), text: all }.version()
}
