//! What the agent is told that makes the list of outcomes from the brief.

use super::{Again, BRIEF_CHARS, Ground};
use crate::run::prove::MAX_OUTCOMES;
use crate::run::prove::look::list::{FEWEST_STEPS, FIRST_STEPS, FOLDER, MAX_QUESTIONS, MOST_STEPS};
use std::fmt::Write as _;

/// What the writer of the list is told. `brief`: numbered; `files`: where it lies. `again`: why an
/// existing list is changed. `open`: what the last reader of an earlier try still missed.
pub(in crate::run::prove::look) fn for_writer(
    brief: &str,
    files: &[String],
    ground: Ground,
    again: Option<&Again>,
    open: &[String],
) -> String {
    let mut s = String::from(
        "The owner wrote a **brief**: what they want, in their words. You turn it into the project's **outcomes**: a list \
         of what someone can do with the finished product, each with steps by which a program that uses the product from \
         outside can tell whether it is true. You build nothing. From your list the machine has the tests written and \
         the product built, and nobody asks what is not in it.\n\n",
    );
    if let Some(again) = again {
        s.push_str(&again.told());
        s.push('\n');
    }
    s.push_str(&the_brief(brief, files, ground, again.is_some()));
    s.push_str(&own_folder());
    s.push_str(&fields());
    s.push_str(&good_list(ground));
    s.push_str(&questions());
    s.push_str(FINISH);
    if !open.is_empty() {
        let _ = write!(
            s,
            "\n### An earlier try\n\nThe list in your folder is from an agent before you. Whoever read it missed:\n\n- {}\n",
            open.join("\n- ")
        );
    }
    s
}

/// Where the brief lies and what else there is to look at, with the brief itself if it is short. `again`: the
/// project has a list.
fn the_brief(brief: &str, files: &[String], ground: Ground, again: bool) -> String {
    let given: Vec<String> = files.iter().map(|f| format!("`{FOLDER}/{f}`")).collect();
    let mut s = format!(
        "### The brief\n\nIt lies in {}, with a number before every line that counts. {}{}\n",
        given.join(" and "),
        if ground == Ground::Bare {
            "The repository holds nothing else yet: there is no code and nothing is decided but what the brief says."
        } else {
            "Look at what the repository has already: its documents and what is built. Use its names for things."
        },
        if again { "" } else { " Read all of it before you write." },
    );
    if brief.chars().count() <= BRIEF_CHARS {
        let quoted: String = brief.lines().map(|l| format!("> {l}\n")).collect();
        let _ = write!(s, "\n{quoted}");
    }
    s
}

/// The files the list is written into, and their form.
fn own_folder() -> String {
    format!(
        r#"
### Your folder: `{FOLDER}/`

Write only there. One file for each outcome, `outcomes/<ID>.json` (a short name in capital letters, such as `BUY`):

```json
{{
  "rank": 4,
  "says": "A visitor buys a pot by card and gets a mail about it",
  "kind": "journey",
  "needs": ["OPEN"],
  "from": [5, "8-9"],
  "quotes": ["pay by card"],
  "steps": [
    {{"says": "They pay by card and see that the order is placed"}},
    {{"says": "The card was charged exactly that amount, once", "behind": true}},
    {{"says": "The order is still there after a restart", "after_restart": true}}
  ],
  "stand_ins": ["card payments"],
  "not_here": ["That real money arrives"]
}}
```

And `rest.json`:

```json
{{
  "aside": [{{"lines": [1, "12-13"], "why": "The owner says it comes later"}}],
  "questions": [{{
    "asks": "Do you ship outside the country?", "lines": [15], "outcomes": ["BUY"],
    "options": [{{"label": "Only inside", "means": "The form takes addresses in your country only"}},
                {{"label": "Everywhere", "means": "The form asks for the country"}}]
  }}]
}}
```
"#
    )
}

/// What each field of an outcome is for.
fn fields() -> String {
    format!(
        r#"
- `says`: one sentence in the words of the one it is for: a visitor, a customer, an engineer, another program. At most
  160 characters.
- `kind`: `journey` (someone gets something done), `list` (many cases of one thing), `guard` (what must never happen),
  `measure` (faster, smaller, cheaper than something) or `approval` (only a person can say it: how it looks and feels).
- `steps`: {FEWEST_STEPS} to {MOST_STEPS}, each one thing that is true or not, in the order they are done, each at most 200
  characters. `behind`: seen in stored data or at an outside service, which no page can fake. `after_restart`: looked at
  after the product was restarted. Use it wherever something is kept. A step may be days or months later: the tests can
  move the clock.
- `needs`: the outcomes that must work first. `"BUY:3"` where the first 3 steps of BUY are enough. What only a later
  step needs stands with that step: `{{"says": "…", "needs": ["BUY:1"]}}`. Whatever waits is built later, so name no
  more than is true. `rank`: the order they are built in, 1 first, each number once.
- `from`: the lines it comes from. `quotes`: some words of those lines, copied word for word.
- `stand_ins`: outside services it needs. A small program plays each in the tests. `not_here`: what cannot be shown so.
"#
    )
}

/// What a list is like that can be built from.
fn good_list(ground: Ground) -> String {
    let waits = if ground == Ground::Stands {
        "The others do not wait for it, for the project began with work of its owner's: they are built side by side. \
         Things of one kind, each in a place of its own, need nothing of each other."
    } else {
        "Everything waits for it."
    };
    format!(
        r#"
### A good list

- **Whole.** Every numbered line is in `from` of an outcome or in `aside` with the reason why nothing has to be shown for
  it: a heading, a word of welcome, something for later. What is hard is no reason. A wish about how the work is done
  inside ("clean code", "each test gets a machine of its own") is set aside; what someone notices of it is not. So is
  what the owner does themself, such as publishing the code or signing a contract: the product does not do it.
- **Nothing made up.** What the brief does not ask for is no outcome, however useful.
- **From outside.** No step names files, functions, tables or a technology, unless the brief does. "The page is fast" is no
  step; "the page of 1,000 pots answers within a second" is.
- **Not to be fooled.** Ask of every outcome: could all steps be true while the owner says that it does not work? Then a
  step is missing: a second witness, what is still so after a restart, what must not happen twice or for somebody else.
- **The first one** (rank 1) is the thinnest thing that shows that the whole product stands: it starts, someone uses its
  first page or command, and it is still so after a restart. At most {FIRST_STEPS} steps, no `needs`, no outside service.
  {waits} A first one that is on the list already stays as it is.
- **In slices.** Each brings something someone can use, from what they touch down to what is stored: "sign-up works", not
  "the database is there". At most {MAX_OUTCOMES}, and as few as say it all; a page of brief gives about 5 to 15.
- **What is counted** (cases, tests, sources, documents, speed) the owner sees on their page: the outcome that counts it
  has a step that the project's own command writes the numbers of its last run to `docs/progress.json`. One that finds
  things keeps each in `docs/findings/*.jsonl` the same way. They come from a run, never by hand; the skill `results`
  has the form.
- **Looks and feel** are never dropped: an `approval` whose steps say of which pages the owner is shown pictures, and what
  they should see in them. Nothing may need an `approval`.
"#
    )
}

/// What the owner is asked, and what not.
fn questions() -> String {
    format!(
        r"
### Questions

The brief leaves things open. Where a wrong guess would be expensive to change later, ask: at most {MAX_QUESTIONS}, short, with 2 or
3 answers. **The first answer holds until the owner answers**, and your steps are written for it, so take the simplest
that does no harm. Decide everything else yourself. Name the line that leaves it open, and the outcomes that change with
the answer.
"
    )
}

/// How the writer hands the list in.
const FINISH: &str = r"
### Finish

Call `finish`. The machine checks the list and tells you everything that is wrong at once; then another agent compares
it with the brief. If the brief does not say what is to be built at all, call `finish` with `blocked` and say what is
missing.
";
