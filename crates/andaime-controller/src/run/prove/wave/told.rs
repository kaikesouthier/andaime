//! What the agents of a first wave are told, and the one that reads their plan.

mod form;
mod plan;

pub(super) use form::lacks_form;
pub(super) use plan::for_planner;

use super::paper::{PLAN, READABLE};
use super::parts::{self, Part};
use super::{Doc, Piece, State, Wave};
use std::fmt::Write as _;

/// A brief up to this long, in characters, stands in the task's text.
const BRIEF_CHARS: usize = 6_000;
/// The most of a brief that the reader of the plan is shown.
const BRIEF_TO_CHECK: usize = 40_000;
/// The most of what each of the others builds that a builder is told, in characters.
const OTHERS_CHARS: usize = 160;

/// What the owner wants, for the texts of the wave.
pub(super) struct Wish<'a> {
    pub brief: &'a str,
    /// The file it lies in, in the agent's checkout.
    pub file: &'a str,
    /// What the owner was asked already, each with what holds.
    pub asked: &'a [String],
}

pub(super) fn cut(text: &str, most: usize) -> String {
    let start: String = text.chars().take(most).collect();
    if start.len() < text.len() { format!("{} …", start.trim_end()) } else { start }
}

impl Wish<'_> {
    fn told(&self) -> String {
        let brief = self.brief.trim();
        let more = if brief.chars().count() > BRIEF_CHARS {
            format!(" (how it begins; all of it is in `{}`: read it first)", self.file)
        } else {
            String::new()
        };
        let mut s = format!("\n### What the owner wants{more}\n\n{}\n", quoted(&cut(brief, BRIEF_CHARS)));
        if !self.asked.is_empty() {
            let _ = write!(
                s,
                "\n### What the owner was asked already\n\nEach with what holds now. Do not ask again.\n\n- {}\n",
                self.asked.join("\n- ")
            );
        }
        s
    }
}

/// Where a plan made by hand has its documents.
const BESIDE: &str = "\nWhat the plan rests on is in `docs/research/` and `docs/plan/`, and in `docs/parts/` where it \
                      has parts.\n";

/// How long a file of the wave may be: nothing is left out for it. `folder`: where what needs more room
/// goes.
fn room(folder: &str) -> String {
    format!(
        "- Leave nothing out to save room, and use plain, short sentences. Only a single file should be readable in \
         one go, up to about {READABLE} characters: what needs more goes into further files, `{folder}/<what>.md`, \
         each named here in a line that says what is in it."
    )
}

/// What the agent that builds `piece` is told. `first`: it also makes what all others stand on.
pub(super) fn for_piece(piece: &Piece, first: bool, others: &[&Piece], left: &str) -> String {
    let folders = piece.folders.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ");
    let mut s = format!(
        "You build one piece of the first slice of this project, in {folders}, while {} others build the rest of it at \
         the same time:\n\n{}\n\nThe plan `{PLAN}` says under `## Parts` what the part \"{}\" is, what it gives the \
         others and what it takes from them. Read that first, and the documents it names.\n",
        others.len(),
        quoted(&piece.says),
        piece.name
    );
    if !piece.why.is_empty() {
        let _ = writeln!(s, "\nThe one who had this before you did not get it to main: {}", piece.why.trim());
    }
    s.push_str(left);
    s.push_str(if first {
        "\n### You make the frame too\n\nAll others stand on it, so bring it to main first and small: the files at the \
         root, the scripts and programs that `## How it starts` runs (a program may answer with little yet, but it \
         starts, says when it is ready and reads its settings), `ci.sh` with the project's quick checks, which the \
         machine runs before every merge, and a `README.md` that names the tools.\n"
    } else {
        "\n### Somebody else makes the frame\n\nThe files at the root and the scripts that `## How it starts` runs are \
         another agent's. If they are not on main when you need them, work without them in your folders, and do not \
         make a second way to build or start the product.\n"
    });
    s.push_str(
        "\n### How\n\n- Stay in your folders. What the others make is not there yet: build against the names, addresses \
         and forms the plan gives, exactly as they stand there. Where the plan leaves something open, take the simplest \
         and say so in your report.\n- Only what the first slice needs, but real: no page that pretends, no stand-in \
         for another part that stays in the product.\n- Pages are made of the shared parts the plan names, by their \
         names, and get no colours, cards or buttons of their own, even while those are not there yet.\n- Leave quick tests of your own beside it, and finish as soon as \
         they pass: soon and small is worth more than complete.\n",
    );
    if !others.is_empty() {
        let list: Vec<String> = others
            .iter()
            .map(|p| format!("- {} ({}): {}\n", p.name, p.folders.join(", "), cut(&p.says, OTHERS_CHARS)))
            .collect();
        let _ = write!(s, "\n### What the others build\n\n{}", list.concat());
    }
    s
}

fn quoted(text: &str) -> String {
    text.lines().map(|l| if l.is_empty() { ">".to_owned() } else { format!("> {l}") }).collect::<Vec<_>>().join("\n")
}

/// What the agent that writes `doc` is told.
pub(super) fn for_writer(wave: &Wave, doc: &Doc, wish: &Wish<'_>, there: bool) -> String {
    let mut s = if wave.there {
        format!(
            "You write one document and nothing else: `{}`. The project has a plan, `{PLAN}`, and is built by it. What \
             you find out is brought into it as soon as it is there, and others may wait for it: half an hour is \
             plenty.\n",
            doc.file
        )
    } else {
        format!(
            "You write one document and nothing else: `{}`. {} agents write one each at the same time, every one about \
             something else. From all of them one plan is made (`{PLAN}`), and whoever builds the project later looks \
             things up in yours. Nothing is built before that, so do not keep others waiting: half an hour is \
             plenty.\n",
            doc.file,
            wave.docs.len()
        )
    };
    if there {
        s.push_str("\nAn earlier version of it is there. Bring it up to date; do not start over.\n");
    }
    if !doc.why.is_empty() {
        let _ = writeln!(s, "\nThe one who had it before you brought no document: {}", doc.why.trim());
    }
    if let Some(from) = &doc.from {
        let _ = writeln!(
            s,
            "\nYour subject is a question that `{from}` left open. Answer it as far as it can be answered: read that \
             document first if it is on main."
        );
    } else {
        s.push_str(
            "\nThe subject is the same for every kind of project. Fit it to this one: ask what it means here. If it \
             does not matter here, say so in the document's first line and take instead the most important thing about \
             this project that no other subject below covers.\n",
        );
    }
    let _ = write!(
        s,
        r"
### How

- Look things up instead of remembering them: search the web, read the pages themselves, read source code, try
  something small in your checkout where that answers it. Every number and every claim about others has its source or
  the command that gave it.
- Decide. A list of possibilities helps nobody: say what the project does, and why. Where two ways are equally good,
  take the simpler one.
- What you could not find out stands under `## Not found`. Never fill a gap with a guess.
- About two pages are read best.
{}
- No keys, tokens or passwords.
- Leave no notes: the document is what the others read.

The document has this form, and `finish` checks it:

```
# {}

One or two sentences: what matters most.

## Decisions

- **What the project does**: why. (source)

## Not found

- What you looked for, and where. Or: None.

## Open questions

- One sentence each, the most important first. Only what could change what is built and what somebody can find out by
  looking or trying: another agent gets each of the first three. Or: None.
```
",
        room(doc.file.trim_end_matches(".md")),
        doc.title
    );
    s.push_str(&wish.told());
    let others: Vec<String> =
        wave.docs.iter().filter(|d| d.file != doc.file).map(|d| format!("- {}: `{}`\n", d.title, d.file)).collect();
    if !others.is_empty() {
        let _ = write!(s, "\n### What the others write about\n\n{}", others.concat());
    }
    if wave.by_hand {
        s.push_str(BESIDE);
    }
    s
}

/// What the agent is told that joins the documents of one area to a `part` of the plan.
pub(super) fn for_joiner(wave: &Wave, part: &Part, wish: &Wish<'_>, there: bool) -> String {
    let file = &part.doc.file;
    let mut s = format!(
        "Many agents have found things out and planned, each about one subject. That is too much for one agent to keep \
         in mind, so several join it at the same time, each one area. Yours is: {}. You write `{file}`. Of all parts \
         one map is made then, `{PLAN}`, and whoever builds something reads the map and the one part it belongs to. \
         Nothing is built before that, so do not keep others waiting.\n",
        part.doc.title
    );
    if there {
        s.push_str("\nAn earlier version of it is there. Bring it up to what the documents say now.\n");
    }
    if !part.doc.why.is_empty() {
        let _ = writeln!(s, "\nThe one who had this before you did not bring it: {}", part.doc.why.trim());
    }
    let title = |file: &String| wave.docs.iter().find(|d| d.file == *file).map_or("", |d| d.title.as_str());
    let documents: Vec<String> = part.of.iter().map(|file| format!("- `{file}`: {}\n", title(file))).collect();
    let others: Vec<String> = parts::areas().map(|a| format!("- {a}\n")).collect();
    let _ = write!(
        s,
        r"
### Your documents

{}
### The areas

{}
### How

- Read all of your documents to their end, with the further files they name, before you write.
- Keep everything that decides something: forms, names, numbers and limits, exactly as they are, each with the document
  it is from. Who builds reads your part and not the documents.
- Where documents contradict one another or the brief, decide, and correct the document that is wrong.
- If your area is about several folders of the product, give each a further file, so that who builds it needs only that.
{}
- What only the owner can know: say what holds until they answer, and name it under `## Open questions` in a line that
  begins with `Owner:`.

The part has this form, and `finish` checks it:

```
# {}

One or two sentences: what matters most.

## Decided

- What is done and how, with forms and numbers. (document)

## Settled

- Where documents contradicted one another: what holds, why, and which document was corrected. Or: None.

## Needs from others

- What this area needs from another one, in which form. Or: None.

## First piece

The smallest piece of this area that is of use by itself, and how one sees that it works.

## Open questions

- One sentence each, the most important first: what somebody can find out by looking or trying. Another agent gets each.
  Or: None.
```
",
        documents.concat(),
        others.concat(),
        room(file.trim_end_matches(".md")),
        part.doc.title
    );
    s.push_str(&wish.told());
    s
}

/// What the auditor is asked about the plan `text`.
pub(super) fn for_reviewer(wave: &Wave, brief: &str, text: &str) -> String {
    let documents: Vec<String> = wave
        .docs
        .iter()
        .filter(|d| d.state == State::There)
        .map(|d| format!("- `{}`: {}\n", d.file, d.title))
        .collect();
    let mut s = String::from(
        "Many agents wrote a document each before the project is built, and one of them made this plan of all of it. \
         Every builder will work by it. Your checkout has the documents and the plan as they are to become; the plan stands \
         below as well.\n\nRead \
         the brief, the plan, and those documents you need to judge it. Send it back only for what would lead the \
         builders wrong:\n\n- it contradicts the brief, or leaves out something the brief asks for;\n- it passes over \
         something important that a document found out, or states something a document shows to be wrong;\n- two parts \
         need the same files, or what one gives the other is not said clearly enough to build both at once;\n- the \
         order cannot work, or the first slice is of no use by itself;\n- how it starts, or the folders and names of one \
         part, do not fit the other parts;\n- the owner is asked what the brief answers \
         already or what the agents can decide.\n\nTaste, wording and details that can be settled while building are no \
         reasons, and neither is its length. Name for each reason the place in the plan and what it should say.\n",
    );
    if !wave.parts.is_empty() {
        let parts: Vec<String> = wave.parts.iter().map(|p| format!("- `{}`: {}\n", p.doc.file, p.doc.title)).collect();
        let _ = write!(
            s,
            "\nThe documents were joined in parts first, and the plan is a map of these. Read the parts, and a document \
             only where you doubt one. Where the map says something else than a part, the part was mended with it: \
             what the map says holds.\n\n{}",
            parts.concat()
        );
    }
    if wave.there && !wave.plan.what.is_empty() {
        let _ = write!(
            s,
            "\nThe project is built by this plan already. It was changed now because of this:\n\n- {}\n\nJudge whether \
             it follows that, and whether it still fits together. What it said before is no reason to send it back.\n",
            wave.plan.what.join("\n- ")
        );
    }
    if !wave.missed.is_empty() {
        let _ = write!(s, "\nIt was sent back before for this:\n\n- {}\n", wave.missed.join("\n- "));
    }
    let _ = write!(
        s,
        "\n## The brief\n\n{}\n\n## The documents\n\n{}\n## The plan, `{PLAN}`\n\n{}\n",
        quoted(&cut(brief.trim(), BRIEF_TO_CHECK)),
        documents.concat(),
        quoted(text.trim())
    );
    s
}
