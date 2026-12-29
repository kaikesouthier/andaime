//! What code reads in the documents of a first wave: whether each has the form that was asked for, the
//! questions it leaves open, how the product starts, the parts it is built in at once, and what the plan
//! asks the owner.

use crate::run::prove::{Recipe, START_SECS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The plan of the whole project.
pub(super) const PLAN: &str = "docs/PLAN.md";
/// A file of up to so many characters is read well in one go. Nothing is refused for being longer: its
/// writer is told once that it can be parted ([`remark`]).
pub(super) const READABLE: usize = 12_000;
/// More bytes than this are not read: nobody wrote that.
pub(super) const READ_BYTES: usize = 4 << 20;
/// So many open questions of a document, and of a plan at a time, are looked into; those beyond are
/// named to whoever makes the plan. And the most the plan asks the owner.
pub(super) const MAX_OPEN: usize = 3;
pub(super) const MAX_OPEN_OF_PLAN: usize = 20;
pub(super) const MAX_ASKS: usize = 3;
/// What a document, the plan, a part of it and the map of the parts are made of.
const DOC_PARTS: [&str; 3] = [DECISIONS, "Not found", OPEN];
const PLAN_PARTS: [&str; 4] = [DECISIONS, PARTS, "Order", OWNER];
const PART_PARTS: [&str; 5] = ["Decided", "Settled", "Needs from others", "First piece", OPEN];
const MAP_PARTS: [&str; 7] = [PARTS, "Between the parts", "Rules for all", "Order", "Not covered", "Risks", OWNER];
const DECISIONS: &str = "Decisions";
const OPEN: &str = "Open questions";
const OWNER: &str = "For the owner";
const START: &str = "How it starts";
const PARTS: &str = "Parts";
/// What a build and the start of a program may take where the plan does not say.
const BUILD_SECS: u32 = 600;
/// What a line of a part begins with that says what the first slice needs of it.
const SLICE: &str = "first slice:";
/// The line a part begins with.
const HEADING: &str = "### its name: `its-folder/`";
/// A file's name takes so many words of the question it answers.
const NAME_WORDS: usize = 6;

/// One way the owner can decide.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Way {
    pub label: String,
    pub means: String,
}

/// What the plan leaves to the owner. The first way holds until they answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Ask {
    pub asks: String,
    pub about: String,
    pub ways: Vec<Way>,
}

/// What one agent builds of the first slice while others build the rest of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Slice {
    /// The part of the plan it is of.
    pub part: String,
    /// Its folders, each with a `/` at its end.
    pub folders: Vec<String>,
    pub says: String,
}

/// The lines below the heading `## name`, up to the next one of its level. `None`: it has no such part.
fn part<'a>(text: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let heading = |line: &str| line.strip_prefix("## ").map(|h| h.trim().trim_end_matches(':').to_lowercase());
    let mut lines = text.lines().skip_while(|line| heading(line).is_none_or(|h| h != name.to_lowercase()));
    lines.next()?;
    // A single `#` may be a remark in an example.
    Some(lines.take_while(|line| !line.starts_with("## ")).collect())
}

/// `text` in one line, without marks for bold and code.
fn plain(text: &str) -> String {
    text.replace(['*', '`'], "").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The points of a list, each with the lines that belong to it.
fn points(lines: &[&str]) -> Vec<String> {
    let mut points: Vec<String> = Vec::new();
    for line in lines {
        let start = line.trim_start();
        let number = start.trim_start_matches(|c: char| c.is_ascii_digit());
        let numbered = if number.len() < start.len() { number.strip_prefix(". ") } else { None };
        match start.strip_prefix("- ").or_else(|| start.strip_prefix("* ")).or(numbered) {
            Some(point) if line.len() - start.len() < 2 => points.push(point.trim().to_owned()),
            _ if start.is_empty() => {}
            _ => {
                if let Some(last) = points.last_mut() {
                    *last = format!("{last} {}", start.trim_end());
                }
            }
        }
    }
    points.retain(|p| !is_none(p));
    points
}

/// Whether somebody wrote that there is nothing.
fn is_none(text: &str) -> bool {
    ["none", "nothing", "no open questions", "-", ""]
        .contains(&plain(text).trim_end_matches('.').to_lowercase().as_str())
}

/// The questions a plan leaves open that somebody can find out, whatever form it has: the points below a
/// heading that says so. What only the owner knows is not among them.
pub(super) fn open_of_plan(text: &str) -> Vec<String> {
    let level = |line: &str| {
        let says = line.trim_start_matches('#');
        Some(line.len() - says.len()).filter(|n| (1..=6).contains(n) && says.starts_with(' '))
    };
    let (mut open, mut below) = (Vec::new(), None);
    for line in text.lines() {
        match (level(line), below) {
            (Some(n), Some(at)) if n > at => {}
            (Some(n), _) => {
                let says = line.to_lowercase();
                below = (says.contains("open question") && !says.contains("owner")).then_some(n);
            }
            (None, Some(_)) => open.push(line),
            (None, None) => {}
        }
    }
    let mut open = points(&open);
    open.retain(|q| !q.to_lowercase().contains("owner"));
    open.iter().map(|q| plain(q)).collect()
}

/// What to say of `files`, each with its characters, to whoever wrote them. `None`: each can be read in
/// one go. `folder`: where what needs more room goes.
pub(super) fn remark(files: &[(String, usize)], folder: &str) -> Option<String> {
    let long = files.iter().filter(|(_, chars)| *chars > READABLE);
    let long: Vec<String> = long.map(|(file, chars)| format!("`{file}` has {chars} characters")).collect();
    (!long.is_empty()).then(|| {
        format!(
            "one remark before it is taken: {}, and up to about {READABLE} are read well in one go. Leave nothing \
             out for it, but part it: what can stand by itself goes into files in `{folder}/`, each named in a line \
             where it was. If it is better in one piece, call `finish` again: it is taken as it is.",
            long.join(", ")
        )
    })
}

/// What is wrong with the title and the parts of `text`. How long it is, is no fault.
fn faults(text: &str, parts: &[&str]) -> Vec<String> {
    let mut faults = Vec::new();
    if !text.trim_start().starts_with("# ") {
        faults.push("it does not begin with its title: a line `# …`".to_owned());
    }
    let lacks = |name: &&&str| part(text, name).is_none_or(|lines| lines.iter().all(|l| l.trim().is_empty()));
    for name in parts.iter().filter(lacks) {
        faults.push(format!("the part `## {name}` is missing or empty; where there is nothing, write \"None.\""));
    }
    faults
}

/// The open questions of a document that has its form.
///
/// # Errors
/// What its writer has to mend.
pub(super) fn read_doc(text: &str) -> Result<Vec<String>, Vec<String>> {
    let wrong = faults(text, &DOC_PARTS);
    if wrong.is_empty() { Ok(part(text, OPEN).map(|lines| points(&lines)).unwrap_or_default()) } else { Err(wrong) }
}

/// How the plan says that the whole product is built and started. `None`: it does not say so.
///
/// # Errors
/// What is wrong with it.
pub(super) fn read_start(text: &str) -> Option<Result<Recipe, String>> {
    let lines = part(text, START)?;
    let mut lines = lines.into_iter().map(str::trim).skip_while(|l| *l != "```json");
    lines.next()?;
    let block: Vec<&str> = lines.take_while(|l| !l.starts_with("```")).collect();
    let mut recipe: Recipe = match serde_json::from_str(&block.join("\n")) {
        Ok(recipe) => recipe,
        Err(why) => return Some(Err(why.to_string())),
    };
    for (secs, usual) in [(&mut recipe.build_secs, BUILD_SECS), (&mut recipe.start_secs, START_SECS)] {
        if *secs == 0 {
            *secs = usual;
        }
    }
    // Their programs would have to lie beside the plan: whoever writes the first test that needs one makes it.
    if !recipe.files.is_empty() || !recipe.stand_ins.is_empty() {
        return Some(Err("leave `files` and `stand_ins` out: those who write the tests make them".to_owned()));
    }
    if !recipe.packages.is_empty() {
        return Some(Err("leave `packages` out: what the product needs stands in its `Aptfile`".to_owned()));
    }
    Some(recipe.check().map(|()| recipe))
}

/// The folders that `text` names between backticks, each with a `/` at its end.
fn folders(text: &str) -> Vec<String> {
    let named = text.split('`').skip(1).step_by(2).map(str::trim).filter(|f| f.ends_with('/'));
    named.map(|f| f.trim_start_matches("./").to_owned()).collect()
}

/// Whether `folder` is one below the root of the repository.
fn is_folder(folder: &str) -> bool {
    let name = |n: &str| !n.is_empty() && n != ".." && n != "." && !n.contains(['*', '?', '{', '\\', ' ']);
    folder.strip_suffix('/').is_some_and(|f| f.split('/').all(name))
}

/// What the first slice needs of each part of the plan, in the order it has them. The first of them also
/// makes what all others stand on.
///
/// # Errors
/// What its writer has to mend, or that it does not name its parts this way.
pub(super) fn read_slices(text: &str) -> Result<Vec<Slice>, Vec<String>> {
    let lines = part(text, PARTS).unwrap_or_default();
    let is_table = headings(&lines).is_empty() && lines.iter().any(|l| l.trim().starts_with('|'));
    let (mut wrong, slices) = if is_table { slices_of_table(&lines) } else { slices_of_text(&lines) };
    if wrong.is_empty() && slices.is_empty() {
        wrong.push("no part says what the first slice needs of it: `First slice: …`".to_owned());
    }
    for folder in slices.iter().flat_map(|s| &s.folders).filter(|f| !is_folder(f)) {
        wrong.push(format!("`{folder}` is no folder of the repository"));
    }
    for (n, one) in slices.iter().enumerate() {
        let meets = |other: &&Slice| {
            let both =
                |a: &String| other.folders.iter().any(|b| a.starts_with(b.as_str()) || b.starts_with(a.as_str()));
            one.folders.iter().any(both)
        };
        if let Some(other) = slices.iter().skip(n + 1).find(meets) {
            wrong.push(format!(
                "\"{}\" and \"{}\" are built at the same time in one folder ({}): give each its own",
                one.part,
                other.part,
                one.folders.join(", ")
            ));
        }
    }
    if wrong.is_empty() { Ok(slices) } else { Err(wrong) }
}

/// What is wrong with parts that each have a heading, and what the first slice needs of them.
fn slices_of_text(lines: &[&str]) -> (Vec<String>, Vec<Slice>) {
    let (mut wrong, mut slices) = (Vec::new(), Vec::new());
    let parts = headings(lines);
    if parts.is_empty() {
        wrong.push(format!("`## {PARTS}` has no parts. Each begins with a line like {HEADING}"));
    }
    for (lines, heading) in lines.split(|line| line.starts_with("### ")).skip(1).zip(parts) {
        let name = plain(heading.split('`').next().unwrap_or_default()).trim_end_matches([':', ' ']).to_owned();
        let own = folders(heading);
        if own.is_empty() {
            wrong
                .push(format!("the part \"{}\" names no folder. It begins with a line like {HEADING}", plain(heading)));
        }
        for line in lines {
            let line = line.trim_start().trim_start_matches(['-', '*', ' ']);
            let is_slice = line.get(..SLICE.len()).is_some_and(|start| start.eq_ignore_ascii_case(SLICE));
            let says = line.get(SLICE.len()..).unwrap_or_default().trim_start_matches('*').trim();
            if !is_slice || is_none(says) {
                continue;
            }
            // One of several names its folder first.
            let first = if says.starts_with('`') { folders(says).into_iter().take(1).collect() } else { Vec::new() };
            let folders = if first.is_empty() { own.clone() } else { first };
            slices.push(Slice { part: name.clone(), folders, says: says.to_owned() });
        }
    }
    (wrong, slices)
}

/// The same of the table that a map of parts has, with a row for each folder.
fn slices_of_table(lines: &[&str]) -> (Vec<String>, Vec<Slice>) {
    let cells = |line: &&str| -> Vec<String> {
        line.trim().trim_matches('|').split('|').map(|cell| cell.trim().to_owned()).collect()
    };
    let mut rows = lines.iter().filter(|l| l.trim().starts_with('|')).map(cells);
    let head = rows.next().unwrap_or_default();
    let column = |name: &str| head.iter().position(|cell| cell.to_lowercase().contains(name));
    let (Some(folder), Some(slice)) = (column("folder"), column("first slice")) else {
        let lacks = format!("the table in `## {PARTS}` has a column `Folder` and a column `First slice`");
        return (vec![lacks], Vec::new());
    };
    let is_line = |cell: &str| cell.chars().all(|c| matches!(c, '-' | ':'));
    let (mut wrong, mut slices) = (Vec::new(), Vec::new());
    for row in rows {
        let cell = |n: usize| row.get(n).map_or("", String::as_str);
        let says = cell(slice);
        if is_line(says) || is_none(says) {
            continue;
        }
        let names = cell(folder).split([',', ' ']).map(|f| f.trim_matches('`').trim_start_matches("./"));
        let names = names.map(|f| f.trim_end_matches(['*', '/'])).filter(|f| !f.is_empty());
        let folders: Vec<String> = names.map(|f| format!("{f}/")).collect();
        let part = plain(cell(0));
        if folders.is_empty() {
            wrong.push(format!("the part \"{part}\" names no folder in the table of `## {PARTS}`"));
        }
        slices.push(Slice { part, folders, says: says.to_owned() });
    }
    (wrong, slices)
}

fn headings<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    lines.iter().filter_map(|l| l.strip_prefix("### ")).collect()
}

/// Whether the plan says how the product starts and what its parts are.
///
/// # Errors
/// What its writer has to mend.
pub(super) fn read_form(text: &str) -> Result<(), Vec<String>> {
    let mut wrong = match read_start(text) {
        Some(Err(why)) => vec![format!("the block in `## {START}` cannot be used: {why}")],
        None => vec![format!("there is no `## {START}` with a block that begins with ```json")],
        Some(Ok(_)) => Vec::new(),
    };
    wrong.extend(read_slices(text).err().unwrap_or_default());
    if wrong.is_empty() { Ok(()) } else { Err(wrong) }
}

/// Looks whether a part of the plan has its form.
///
/// # Errors
/// What its writer has to mend.
pub(super) fn read_part(text: &str) -> Result<(), Vec<String>> {
    let wrong = faults(text, &PART_PARTS);
    if wrong.is_empty() { Ok(()) } else { Err(wrong) }
}

/// What the plan leaves to the owner, if it has its form: that of a map if it was made of parts.
///
/// # Errors
/// What its writer has to mend.
pub(super) fn read_plan(text: &str, of_parts: bool) -> Result<Vec<Ask>, Vec<String>> {
    let mut wrong = faults(text, if of_parts { &MAP_PARTS } else { &PLAN_PARTS });
    if of_parts && super::parts::rows(text).is_empty() {
        wrong.push(format!(
            "the table in `## Parts` has for each part its folder and its file in `{}/`, so that whoever changes the \
             folder finds the file",
            super::parts::FOLDER
        ));
    }
    match read_asks(text) {
        Ok(asks) if wrong.is_empty() => return Ok(asks),
        Ok(_) => {}
        Err(more) => wrong.extend(more),
    }
    Err(wrong)
}

/// The same of a plan whose form is its writer's own: only a title is asked of it, and what it leaves to
/// the owner is taken where it can be made out.
///
/// # Errors
/// It has no title.
pub(super) fn read_any_plan(text: &str) -> Result<Vec<Ask>, Vec<String>> {
    let wrong = faults(text, &[]);
    if wrong.is_empty() { Ok(read_asks(text).unwrap_or_default()) } else { Err(wrong) }
}

fn read_asks(text: &str) -> Result<Vec<Ask>, Vec<String>> {
    let (mut wrong, mut asks): (Vec<String>, Vec<Ask>) = (Vec::new(), Vec::new());
    let lines = part(text, OWNER).unwrap_or_default();
    for section in lines.split(|line| line.starts_with("### ")).skip(1).zip(titles(&lines)) {
        let (lines, asks_for) = section;
        let ways = points(lines);
        let about = lines.iter().take_while(|l| !l.trim_start().starts_with("- ")).map(|l| l.trim());
        let about = about.collect::<Vec<_>>().join(" ").trim().to_owned();
        let way = |point: &String| {
            let (label, means) = point.split_once(": ").unwrap_or((point, ""));
            Way { label: plain(label), means: plain(means) }
        };
        asks.push(Ask { asks: asks_for, about, ways: ways.iter().map(way).collect() });
    }
    if asks.len() > MAX_ASKS {
        wrong.push(format!(
            "it asks the owner {} questions: decide what you can and keep the {MAX_ASKS} only they can answer",
            asks.len()
        ));
    }
    for ask in &asks {
        let fits = |w: &Way| (1..=40).contains(&w.label.chars().count()) && !w.means.is_empty();
        if !(2..=3).contains(&ask.ways.len()) || !ask.ways.iter().all(fits) {
            wrong.push(format!(
                "\"{}\" needs two or three answers, each a line `- label: what it means`, with a label of at most 40 \
                 characters, the one that holds until they answer first",
                ask.asks
            ));
        }
        if ask.asks.chars().count() > 120 {
            wrong.push(format!("the question \"{}\" is too long for a card: at most 120 characters", ask.asks));
        }
    }
    if asks.is_empty() && !lines.iter().all(|l| is_none(l)) {
        wrong.push(format!(
            "each question in `## {OWNER}` begins with a line `### the question`; if there is none, write \"None.\""
        ));
    }
    if wrong.is_empty() { Ok(asks) } else { Err(wrong) }
}

fn titles(lines: &[&str]) -> Vec<String> {
    headings(lines).into_iter().map(plain).collect()
}

/// Words that say nothing of what a question is about.
const SMALL: [&str; 40] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "has", "have", "how", "in",
    "is", "it", "its", "many", "much", "of", "on", "or", "should", "that", "the", "their", "there", "they", "this",
    "to", "we", "what", "when", "which", "who", "with", "would",
];

/// What `question` is about, in the order it says it.
fn about(question: &str) -> Vec<String> {
    let words = question.split(|c: char| !c.is_alphanumeric()).map(str::to_lowercase);
    words.filter(|w| w.chars().count() > 1 && !SMALL.contains(&w.as_str())).collect()
}

/// Whether two questions ask for the same.
pub(super) fn same(a: &str, b: &str) -> bool {
    let (a, b): (BTreeSet<String>, BTreeSet<String>) = (about(a).into_iter().collect(), about(b).into_iter().collect());
    let (both, all) = (a.intersection(&b).count(), a.union(&b).count());
    all > 0 && both * 10 >= all * 6
}

/// The file for the answer to `question`, which none of `taken` is.
pub(super) fn file_for(question: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let words: Vec<String> = about(question)
        .into_iter()
        .map(|w| w.chars().filter(char::is_ascii_alphanumeric).take(16).collect::<String>())
        .filter(|w| !w.is_empty())
        .take(NAME_WORDS)
        .collect();
    let name = if words.is_empty() { "question".to_owned() } else { words.join("-") };
    let first = format!("docs/research/q-{name}.md");
    if !taken(&first) {
        return first;
    }
    (2..).map(|n| format!("docs/research/q-{name}-{n}.md")).find(|file| !taken(file)).unwrap_or(first)
}

#[cfg(test)]
#[path = "paper_tests.rs"]
mod tests;
