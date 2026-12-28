//! Making the plan in two steps. One agent keeps about seventy thousand characters in mind, and the
//! documents of a wave may be many times that. Where they are too many for one, several agents join them
//! first, each one area, and write a part of the plan ([`FOLDER`]). Then one makes a map of the parts,
//! [`PLAN`]: who builds something reads the map and the part it belongs to ([`part_for`]).

use super::paper::PLAN;
use super::{DEEP, Doc, GATHER_MS, State, Wave};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Where the parts of a plan are.
pub(super) const FOLDER: &str = "docs/parts";
/// The documents are joined in two steps when they have more characters than this together.
const JOIN_AT: usize = 100_000;
/// So many characters one agent joins, unless a single document has more.
const AREA_CHARS: usize = 70_000;

/// Subjects that belong together, and are joined by one agent if they are not too long for it.
struct Area {
    name: &'static str,
    title: &'static str,
    of: [&'static str; 5],
}

const AREAS: [Area; 4] = [
    Area {
        name: "product",
        title: "What it is, for whom, and how it looks and speaks",
        of: [
            "docs/research/people.md",
            "docs/research/others.md",
            "docs/research/feel.md",
            "docs/plan/look-and-words.md",
            "docs/plan/first-slice.md",
        ],
    },
    Area {
        name: "building",
        title: "How it is built: its parts, their borders, data and interfaces",
        of: [
            "docs/plan/architecture.md",
            "docs/plan/data.md",
            "docs/plan/interfaces.md",
            "docs/research/building-blocks.md",
            "docs/research/standards.md",
        ],
    },
    Area {
        name: "safety",
        title: "Security, law, faults and known traps",
        of: [
            "docs/plan/security.md",
            "docs/research/security.md",
            "docs/research/law.md",
            "docs/plan/faults.md",
            "docs/research/traps.md",
        ],
    },
    Area {
        name: "proof",
        title: "Tests, limits, speed and running it",
        of: [
            "docs/plan/tests.md",
            "docs/research/test-data.md",
            "docs/research/limits.md",
            "docs/plan/budgets.md",
            "docs/plan/running.md",
        ],
    },
];

/// The areas with what each is about, for those who write one.
pub(super) fn areas() -> impl Iterator<Item = &'static str> {
    AREAS.iter().map(|a| a.title)
}

/// A part of the plan, made of the documents `of` one area.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Part {
    pub doc: Doc,
    pub area: usize,
    pub of: Vec<String>,
}

/// The files beside `file` that take what needs more room: `docs/plan/data/**` for `docs/plan/data.md`.
pub(super) fn beside(file: &str) -> String {
    format!("{}/**", file.trim_end_matches(".md"))
}

impl Part {
    /// What the one that makes it may write: the part, and those of its documents that turn out wrong.
    pub(super) fn files(&self) -> Vec<String> {
        [&self.doc.file].into_iter().chain(&self.of).flat_map(|file| [file.clone(), beside(file)]).collect()
    }
}

impl Wave {
    /// The first document of the chain of questions that led to `doc`, by its place among all.
    fn root(&self, doc: &Doc) -> usize {
        let place = |file: &str| self.docs.iter().position(|d| d.file == file);
        let mut at = place(&doc.file).unwrap_or(0);
        for _ in 0..=DEEP {
            let Some(from) = self.docs.get(at).and_then(|d| d.from.as_deref()).and_then(place) else { break };
            at = from;
        }
        at
    }

    fn area_of(&self, doc: &Doc) -> usize {
        let root = self.docs.get(self.root(doc)).map_or("", |d| d.file.as_str());
        AREAS.iter().position(|a| a.of.contains(&root)).unwrap_or(0)
    }

    /// Whether `doc` comes too late for the part it belongs to.
    pub(super) fn is_past(&self, doc: &Doc) -> bool {
        let area = self.area_of(doc);
        self.parts.iter().any(|p| p.area == area)
    }

    /// Begins the parts whose documents are all there, once these are too many to be joined in one step.
    pub(super) fn begin_parts(&mut self, cluster: &str) {
        if self.by_hand || self.there || self.lost || self.plan.task.is_some() {
            return;
        }
        let there = |d: &&Doc| d.state == State::There;
        if !self.parted && self.docs.iter().filter(there).map(|d| d.chars).sum::<usize>() <= JOIN_AT {
            return;
        }
        self.parted = true;
        for (n, area) in AREAS.iter().enumerate() {
            let mine: Vec<&Doc> = self.docs.iter().filter(|d| self.area_of(d) == n).collect();
            let waits = |d: &&Doc| matches!(d.state, State::Open | State::Written) || !d.leads.is_empty();
            if self.parts.iter().any(|p| p.area == n) || self.worked < GATHER_MS && mine.iter().any(waits) {
                continue;
            }
            // A question stays with the document it came from.
            let mut mine: Vec<&Doc> = mine.into_iter().filter(there).collect();
            mine.sort_by_key(|d| self.root(d));
            let mut packs: Vec<(usize, Vec<String>)> = Vec::new();
            for doc in mine {
                match packs.last_mut().filter(|(chars, _)| chars + doc.chars <= AREA_CHARS) {
                    Some((chars, of)) => {
                        *chars += doc.chars;
                        of.push(doc.file.clone());
                    }
                    None => packs.push((doc.chars, vec![doc.file.clone()])),
                }
            }
            for (i, (_, of)) in packs.into_iter().enumerate() {
                let (more, which) =
                    if i == 0 { Default::default() } else { (format!("-{}", i + 1), format!(" ({})", i + 1)) };
                let doc = Doc {
                    file: format!("{FOLDER}/{}{more}.md", area.name),
                    title: format!("{}{which}", area.title),
                    cluster: cluster.to_owned(),
                    ..Doc::default()
                };
                self.parts.push(Part { doc, area: n, of });
            }
        }
    }

    /// The parts that are not there yet.
    pub(super) fn parts_under_way(&self) -> usize {
        self.parts.iter().filter(|p| matches!(p.doc.state, State::Open | State::Written)).count()
    }
}

/// The words of `text` that can be the path of a file or a folder.
fn paths(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || "/._-*".contains(c)))
        .map(|p| p.trim_start_matches("./").trim_end_matches(['*', '/', '.']))
        .filter(|p| !p.is_empty())
}

/// The file of a part that `path` names, as the map or as a page beside it would.
fn part_file(path: &str) -> Option<String> {
    let below = path.strip_prefix("docs/").unwrap_or(path).strip_prefix("parts/")?;
    std::path::Path::new(below).extension().is_some_and(|e| e == "md").then(|| format!("{FOLDER}/{below}"))
}

/// What the map `plan` says about folders: each with the file of the part it belongs to. It is read in
/// any form that has both in one line; in a table with a column for the folder, that column counts.
pub(super) fn rows(plan: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut column = None;
    for line in plan.lines().map(str::trim) {
        let cells: Vec<&str> =
            if line.starts_with('|') { line.trim_matches('|').split('|').collect() } else { Vec::new() };
        if cells.is_empty() {
            column = None;
        }
        let Some(file) = paths(line).find_map(part_file) else {
            column = cells.iter().position(|c| c.to_lowercase().contains("folder")).or(column);
            continue;
        };
        let folders = column.and_then(|n| cells.get(n));
        let known = folders.is_some();
        for path in paths(folders.unwrap_or(&line)) {
            if part_file(path).is_none() && (known || path.contains('/')) {
                rows.push((path.to_owned(), file.clone()));
            }
        }
    }
    rows
}

/// The one part of the map `plan` that a task on `files` belongs to. `None`: the map does not tell, or
/// they belong to several alike.
pub(super) fn part_for(plan: &str, files: &[String]) -> Option<String> {
    let rows = rows(plan);
    let mut votes: BTreeMap<&str, usize> = BTreeMap::new();
    for file in files {
        let base = file.split('*').next().unwrap_or_default().trim_start_matches("./").trim_end_matches('/');
        let holds =
            |folder: &str| base.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        let fits = || rows.iter().filter(|(folder, _)| holds(folder));
        let nearest = fits().map(|(folder, _)| folder.len()).max();
        let mut parts: Vec<&str> =
            fits().filter(|(folder, _)| Some(folder.len()) == nearest).map(|(_, part)| part.as_str()).collect();
        parts.dedup();
        if let [part] = parts[..] {
            *votes.entry(part).or_default() += 1;
        }
    }
    let most = votes.values().max()?;
    let mut first = votes.iter().filter(|(_, n)| *n == most);
    let part = first.next()?.0;
    first.next().is_none().then(|| (*part).to_owned())
}

/// Whether the plan is a map of parts.
pub(super) fn is_map(plan: &str) -> bool {
    paths(plan).any(|p| part_file(p).is_some())
}

/// What `task` is told of the plan of the whole project, whose text is `plan`. `part`: the one it belongs
/// to.
pub(super) fn where_to_read(plan: &str, part: Option<&str>) -> String {
    match part {
        Some(part) => format!(
            "The map of the whole project is `{PLAN}`, and your task belongs to the part in `{part}`. Read these two \
             before you begin and keep to them: they are enough. The other documents, in `{FOLDER}/`, `docs/plan/` and \
             `docs/research/`, are for looking things up."
        ),
        None if is_map(plan) => format!(
            "The map of the whole project is `{PLAN}`: read it before you begin and keep to it. The parts it names and \
             the other documents, in `docs/plan/` and `docs/research/`, are for looking things up."
        ),
        None => format!(
            "The plan of the whole project is `{PLAN}`; what it rests on is in `docs/plan/` and `docs/research/`. Read \
             the parts your task touches before you begin, and keep to them."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::lenses::LENSES;
    use super::*;

    #[test]
    fn every_subject_belongs_to_one_area() {
        for lens in &LENSES {
            assert_eq!(AREAS.iter().filter(|a| a.of.contains(&lens.file)).count(), 1, "{}", lens.file);
        }
        assert_eq!(AREAS.iter().map(|a| a.of.len()).sum::<usize>(), LENSES.len());
    }

    /// A wave whose twenty documents are there, with `chars` characters each.
    fn written(chars: usize) -> Wave {
        let mut wave = Wave::new(1, 60, ("study", "plan"), 0);
        wave.docs.iter_mut().for_each(|d| (d.state, d.chars) = (State::There, chars));
        wave
    }

    #[test]
    fn documents_are_joined_in_areas_once_they_are_too_many_for_one_agent() {
        let mut small = written(5_000);
        small.begin_parts("plan");
        assert!(!small.parted && small.parts.is_empty(), "one step is enough for them");

        // What came from a question belongs to the document that asked, and an area waits for its own only.
        let mut wave = written(8_000);
        let law = wave.docs.iter().position(|d| d.file == "docs/research/law.md").unwrap();
        wave.look_into("Who may scan a device?".into(), "docs/research/law.md".into(), 1, "study".into());
        wave.look_into("Since when?".into(), "docs/research/q-may-scan-device.md".into(), 2, "study".into());
        assert_eq!(wave.root(&wave.docs[21]), law);
        wave.begin_parts("plan");
        let begun: Vec<&str> = wave.parts.iter().map(|p| p.doc.file.as_str()).collect();
        assert_eq!(begun, ["docs/parts/product.md", "docs/parts/building.md", "docs/parts/proof.md"]);
        assert!(wave.parts.iter().all(|p| p.of.len() == 5 && p.doc.cluster == "plan"));
        assert!(wave.is_past(&wave.docs[0]) && !wave.is_past(&wave.docs[21]));

        // Too long for one agent: two of them share it, and nothing is left out.
        for doc in &mut wave.docs[20..] {
            (doc.state, doc.chars) = (State::There, 20_000);
        }
        wave.begin_parts("plan");
        wave.begin_parts("plan");
        let (first, second) = (&wave.parts[3], &wave.parts[4]);
        assert_eq!((wave.parts.len(), first.of.len() + second.of.len()), (5, 7));
        assert_eq!((second.doc.file.as_str(), second.area), ("docs/parts/safety-2.md", 2));
        assert_eq!(second.doc.title, "Security, law, faults and known traps (2)");
        assert_eq!(first.files()[..3], ["docs/parts/safety.md", "docs/parts/safety/**", "docs/research/traps.md"]);

        // After a while it goes on with what is there.
        let mut slow = written(8_000);
        slow.docs[0].state = State::Open;
        slow.begin_parts("plan");
        assert_eq!(slow.parts.len(), 3);
        slow.worked = GATHER_MS;
        slow.begin_parts("plan");
        assert_eq!((slow.parts.len(), slow.parts[3].of.len()), (4, 4));
    }

    const MAP: &str = "# Map\n\nThe parts are in `docs/parts/`.\n\n| Part | Folder | File |\n|---|---|---|\n\
                       | Scanner | `scan` | [scan](parts/scan.md) |\n| Panel | web/panel/, web/shared | docs/parts/panel.md |\n\
                       | Login | `web/panel/login/**` | docs/parts/login.md |\n\n## Order\n\n- `src/store/` is first: \
                       `docs/parts/store.md`, by read/write speed.\n- `tools/` has no part.\n";

    #[test]
    fn a_task_is_told_the_one_part_its_files_belong_to() {
        let part = |files: &[&str]| part_for(MAP, &files.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>());
        assert_eq!(part(&["scan/src/**"]).as_deref(), Some("docs/parts/scan.md"));
        assert_eq!(part(&["scan/**", "web/shared/a.ts", "scan/b.rs"]).as_deref(), Some("docs/parts/scan.md"));
        assert_eq!(part(&["web/panel/login/form.ts"]).as_deref(), Some("docs/parts/login.md"), "the nearest folder");
        assert_eq!(part(&["src/store/db.rs"]).as_deref(), Some("docs/parts/store.md"), "a list does as well");
        for unclear in [&["scanner/x.rs"][..], &["scan/a.rs", "web/panel/b.ts"], &["tools/x"], &["**"], &[]] {
            assert_eq!(part(unclear), None, "{unclear:?}");
        }
        assert!(is_map(MAP) && !is_map("# Plan\n\n- `core`: `src/core/`, see `docs/plan/data.md`.\n"));
    }
}
