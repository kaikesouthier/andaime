//! What the agent is told that puts the plan together, or makes the map of its parts.

use super::form::{FORM_OF_MAP, FORM_OF_PARTS, about_form, form_of_start};
use super::{BESIDE, Wish, room};
use crate::run::prove::wave::paper::{MAX_ASKS, PLAN};
use crate::run::prove::wave::{Doc, State, Wave, parts};
use std::fmt::Write as _;

/// What the agent that puts the plan together is told, or brings it up to what was said since.
pub(in crate::run::prove::wave) fn for_planner(wave: &Wave, wish: &Wish<'_>, there: bool) -> String {
    let mut s = task(wave, there);
    if !wave.plan.why.is_empty() {
        let _ = writeln!(s, "\nThe one who had this before you brought no plan: {}", wave.plan.why.trim());
    }
    s.push_str(&papers(wave));
    if wave.by_hand {
        s.push_str(HOW_TO_MEND);
    } else if wave.parted {
        s.push_str(&how_to_map());
    } else {
        s.push_str(&how_to_plan());
    }
    s.push_str(&wish.told());
    s
}

/// What is to be made: a plan, a map of its parts, or what is there brought up to date. `there`: an earlier plan is.
fn task(wave: &Wave, there: bool) -> String {
    let mut s = String::new();
    if wave.there {
        let _ = write!(
            s,
            "The project has a plan, `{PLAN}`, and it is built by it. Something it rests on has changed:\n\n- {}\n\nBring \
             the plan up to it, and the documents in `docs/parts/`, `docs/research/` and `docs/plan/` where they say \
             something else now. If the plan is a map of parts, read it and then only the parts this touches. Leave \
             everything else as it is: a part of it is built already.\n",
            wave.plan.what.join("\n- ")
        );
    } else if wave.parted {
        let _ = writeln!(
            s,
            "Many agents have found things out and planned, each about one subject, and others joined that in parts. \
             You read all parts and make one map of them: `{PLAN}`. Whoever builds something reads the map and the one \
             part it belongs to, and nobody builds before the map is there."
        );
        if there {
            s.push_str("\nAn earlier plan is there. Put the map in its place, and keep what still holds.\n");
        }
        changed_meanwhile(&mut s, wave);
    } else {
        let _ = writeln!(
            s,
            "Many agents have found things out and planned, each about one subject. You read all of it and make one plan \
             of it: `{PLAN}`. Every agent that builds the project works by it, and nobody builds before it is there."
        );
        if there {
            s.push_str("\nAn earlier plan is there. Bring it up to what the documents say now.\n");
        }
        changed_meanwhile(&mut s, wave);
    }
    s
}

/// All that can be read and what is missing: the documents, by how far each is, and the questions nobody took.
fn papers(wave: &Wave) -> String {
    let mut s = String::new();
    let named = |state: fn(&Doc) -> bool| -> String {
        wave.docs.iter().filter(|d| state(d)).map(|d| format!("- `{}`: {}\n", d.file, d.title)).collect()
    };
    let documents = named(|d| d.state == State::There);
    if wave.parted {
        s.push_str(&parts_and_documents(wave));
    } else if !documents.is_empty() {
        let _ = write!(s, "\n### The documents\n\n{documents}");
    }
    if wave.by_hand {
        s.push_str(BESIDE);
    }
    let under_way = named(|d| matches!(d.state, State::Open | State::Written));
    if !under_way.is_empty() {
        let _ = write!(s, "\nNot on main yet, and not waited for:\n\n{under_way}");
    }
    let without = named(|d| d.state == State::Without);
    if !without.is_empty() {
        let _ = write!(s, "\nNobody brought these, so decide on them yourself:\n\n{without}");
    }
    if !wave.left.is_empty() {
        let _ = write!(s, "\nOpen questions nobody looked into:\n\n- {}\n", wave.left.join("\n- "));
    }
    s
}

/// How a plan is brought up to date. It has the form its writer gave it.
const HOW_TO_MEND: &str = "\n### How\n\n\
     - Keep the form the plan has. Change what is not true any more where it stands, and add nothing about what was \
     changed: the plan says what holds now.\n\
     - Take out of its open questions, and out of those of its parts, what is answered. What still only looking or trying \
     can answer stays there, one point of a list each: another agent gets each of them.\n\
     - Decide everything that can be decided, and leave nothing out to save room.\n";

/// How the plan is made from the documents.
fn how_to_plan() -> String {
    format!(
        r"
### How

- Where documents disagree, decide, and say which one you follow and why.
- Cut the project into parts so that many agents can build at the same time: each part has its own folder, and what it
  gives the others is written down so exactly that both sides can be built from it at once.
- The brief goes before every document. What it asks for and no document covers belongs in the plan too.
- Do not repeat the documents: name the file where the details are.
{}
- If a part of the project needs a file of its own, that is `docs/parts/<part>.md`. Then `## Parts` names its folder and
  that file in one line, and whoever changes the folder is told to read the file.
{}

The plan has this form, and `finish` checks it. Another agent compares it with the brief and the documents.

{}
````
# The plan: <the project in a few words>

What it is, in two or three sentences.

## Decisions

- **What was decided**: why, and which document it follows where they disagreed.

{}{FORM_OF_PARTS}
## Order

1. The first slice, then the rest: what is built when, what waits for what, and how each step is known to work.

## Open questions

- What nobody knows yet, what could change what is built, and what only looking or trying can answer: another agent
  gets each of them while the building begins. Leave this part out if there is nothing.

{FOR_THE_OWNER}
````
",
        decide(),
        room(parts::FOLDER),
        about_form(false),
        form_of_start(),
    )
}

/// What was said while the documents of a first plan were written.
fn changed_meanwhile(s: &mut String, wave: &Wave) {
    if !wave.plan.what.is_empty() {
        let what = wave.plan.what.join("\n- ");
        let _ = write!(s, "\nThis changed while they wrote, and goes before what they say:\n\n- {what}\n");
    }
}

fn decide() -> String {
    format!(
        "- Decide everything that can be decided. Ask the owner only what the brief leaves open and only they can know: \
         what it\n  may cost, whom it is for, what it is called, what they would be sorry to have done otherwise. At \
         most {MAX_ASKS} questions,\n  and the plan works with the first answer until they choose."
    )
}

/// The last part of the plan's form.
const FOR_THE_OWNER: &str = "## For the owner

### The question in one line, at most 120 characters?

A sentence on why it matters. Or, instead of any question: None.

- A label: what it means (this one holds until they answer)
- Another label: what it means";

/// The parts of the plan, and the documents nobody joined.
fn parts_and_documents(wave: &Wave) -> String {
    let mut s = String::from("\n### The parts\n\n");
    for part in wave.parts.iter().filter(|p| p.doc.state == State::There) {
        let _ = writeln!(s, "- `{}`: {}, of {} documents", part.doc.file, part.doc.title, part.of.len());
    }
    let lost: Vec<&str> =
        wave.parts.iter().filter(|p| p.doc.state != State::There).flat_map(|p| &p.of).map(String::as_str).collect();
    if !lost.is_empty() {
        let _ = write!(s, "\nNobody joined these, so read them yourself:\n\n- `{}`\n", lost.join("`\n- `"));
    }
    s
}

/// How the map of the parts is made.
fn how_to_map() -> String {
    format!(
        r"
### How

- Read every part to its end, with the further files it names. Look into the documents behind them only where parts
  disagree or something is missing.
- Where parts disagree, decide, and mend the part that is wrong: whoever reads only one of them must read what holds.
- Cut the product so that many agents can build at the same time: each piece has its own folder. If what the builders of
  a folder need is spread over several parts, write a file for them, `docs/parts/<part>/<folder>.md`.
- The brief goes before every part. What it asks for and no part covers belongs under `## Not covered`, with what is
  done about it.
{}
{}

The map has this form, and `finish` checks it. Another agent compares it with the brief and the parts.

{}
````
# The map: <the project in a few words>

What it is, in two or three sentences.

{}{FORM_OF_MAP}
## Between the parts

What one gives the other: the exact forms, names and types, so that both sides can be built from it at once.

## Rules for all

- What everybody keeps to, whatever they build.

## Order

1. The first slice, then the rest: what is built when, what waits for what, and how each step is known to work.

## Not covered

- What the brief asks for and no part says, or: None.

## Risks

- What could go wrong, and how one would notice early.

{FOR_THE_OWNER}
````
",
        decide(),
        room(parts::FOLDER),
        about_form(true),
        form_of_start(),
    )
}
