//! What the one who approves a test is told.

use super::{contract, files, head, programs, with_names};
use crate::run::prove::Recipe;
use crate::run::prove::draft::{Draft, folder};
use andaime_store::OutcomeRow;
use std::fmt::Write as _;

/// So many of the things asked for before does the next reader of a test see.
const SHOWN_ASKED: usize = 12;
/// So much of what its writer says to that.
const ANSWER_CHARS: usize = 1_500;

/// What the one who approves a test is told. `report`: what came of trying it. `asked`: what was asked
/// for when it was sent back before, the newest last. `says`: what its writer says now that it is done.
pub(in crate::run::prove) fn for_reviewer(
    row: &OutcomeRow,
    draft: &Draft,
    (now, machines): (Option<&Recipe>, &[String]),
    (report, asked, says): (&str, &[&str], &str),
) -> String {
    let shown = contract(&with_names(row, &draft.names));
    let mut s = format!(
        "# Review the test of an outcome\n\nThis is no change to merge. An agent wrote a test: a program that uses \
         the finished product from outside and says which steps of an outcome are true. From now on builders work until it \
         passes, without seeing it, and the owner is told \"this works\" when it does. You decide whether it may be \
         trusted with that. Your workspace is the project as it is on main; the product need not do any of this yet.\n\n\
         ## The outcome\n\n{shown}\n"
    );
    s.push_str(&started(draft, now));
    s.push_str(&tried(&folder(&row.id), draft, report));
    s.push_str(&to_judge(machines.first()));
    s.push_str(&sent_back(asked, says));
    s
}

/// How the product is started `now`, and what the test changes about that.
fn started(draft: &Draft, now: Option<&Recipe>) -> String {
    let mut more = serde_json::to_value(&draft.more).unwrap_or_default();
    if let Some(fields) = more.as_object_mut() {
        fields.retain(|name, v| {
            name != "files"
                && !(v.is_null() || v == "" || v == 0 || v == &serde_json::json!([]) || v == &serde_json::json!({}))
        });
    }
    let mut s = format!(
        "## How the product is started\n\n{}\n\nThe test changes this:\n\n```json\n{more:#}\n```\n\nIt says the outcome \
         cannot work without: {}. `run`: `{}`, at most {} s.\n\n",
        now.map_or_else(
            || "Nothing was said about it before: whoever builds the product makes this true.".to_owned(),
            |r| format!("Today, {}.", programs(r))
        ),
        draft.proof.through.join(", "),
        draft.proof.run,
        draft.proof.secs
    );
    if !draft.proof.env.is_empty() {
        let _ = write!(
            s,
            "For this test alone, these settings are different (`$REAL_<name>` is the real service behind a stand-in), and \
             builders learn of it only by the names: `{}`\n\n",
            serde_json::json!(draft.proof.env)
        );
    }
    s
}

/// What came of trying it, and the test's files, which lie in `dir`.
fn tried(dir: &str, draft: &Draft, report: &str) -> String {
    let test = draft.proof.files.iter().map(|f| ("test", f));
    let stand_ins = draft.more.files.iter().map(|f| ("stand-ins", f));
    let pretend = draft.proof.pretend.iter().flat_map(|p| &p.files).map(|f| ("pretend", f));
    format!(
        "## What came of trying it\n\nThe machine ran it on a small pretend product, on that product with each fault, and \
         on the real one:\n\n{}\n## Its files\n\nAll of them lie in your workspace in `{dir}/`, beside the project: the \
         machine put them there, and nobody has to commit them. There too is `given/robot.py`, the machine's own, \
         which reads pages, fills in forms by the words on them, and makes values that are new in every run. \
         `given/recipe.json` is the whole recipe as this test makes it, and `given/stand-ins/` holds the stand-ins that \
         it leaves as they are. In a run they all lie together with the test's own in `$PROOF`.\n\n{}",
        report.trim_end().to_owned() + "\n",
        files(test.chain(stand_ins).chain(pretend))
    )
}

/// The reasons to send it back. `machine`: the variable of the service that gives whole machines, if there is one.
fn to_judge(machine: Option<&String>) -> String {
    let machine = machine.map_or_else(String::new, |name| {
        format!(
            "- **It only plays a whole machine**: `${name}` gives every test real ones, and a step about a fresh server, \
             a reboot, a power cut or a second machine is tried in a folder, always or when the test finds no machine. \
             Each run has one, those above with the pretend product too. Ask for one way, on a machine: never that \
             such a step gives up (`Later`) without one, for then no run could end well.\n"
        )
    });
    format!(
        "## Judge\n\nSend it back when one of these is true, and say in which step and how to mend it:\n\n\
         - **It can be pleased without doing it.** A step passes although what it says is not true: it believes a page \
         where it should ask a second witness, uses values that are the same in every run, or leaves out what the words \
         promise (\"exactly once\", \"only theirs\", \"after a restart\").\n\
         - **An honest product would fail it.** It looks for something that is neither in the steps nor in the names, \
         demands an exact text or order where another is as good, or gives too little time. Read what it said on the \
         real product and look there in the source: where the product rightly refuses what the test does, such as a \
         name in a field for an e-mail address, the test is wrong.\n\
         - **The names are wrong for this project**: they contradict its goal, its documents or what it has already \
         (check the two or three that matter most in the workspace), prescribe how the inside works, or demand what only \
         a test would use: a button that plays a crash, an address that runs commands on a customer's server. Built, that \
         is a hole in the product.\n\
         - **A stand-in is not like the real service**: it accepts what that refuses, answers at addresses that no real \
         one has, so that an honest product could never use it, or was made from this project's own client. Its file \
         names the public description it follows; look there (`web_fetch`) if something seems off.\n\
         - **A stand-in plays what the product starts itself**, such as a game server, or a part of the product. An honest \
         product starts the thing and never asks one that runs already. It has to be a program in `stand-ins/bin/` under \
         the real one's name: the product finds that first in `PATH`, and it notes in `$RUN` how it was started.\n\
         - **The faults miss the point**: the ones that would hurt a customer most in this outcome are not among them, or \
         something that a step says is broken by none of them (\"in 10 seconds and under 150 MB\", with slow ones only): then \
         the test may not even look at it.\n\
         - **The recipe is made easier than real use**: a debug or test mode, a check switched off.\n\
         - **It treats the pretend product differently** from the real one, or stops programs in another way than with \
         `robot.switch_off`: what it was tried on then says nothing.\n\
         - What it tells a builder when it fails gives away the run's values or how it checks behind the product's back, \
         or is too little to act on.\n{machine}\n\
         What the product does not have today is no reason: a page, an address or a field of the steps and the names \
         that is not in its source yet is what builders make until this test passes. Name everything else you find now: \
         it is sent back only a few times. Style is no reason. Approve a test you would \
         trust, even if you would have written it differently. Then call `verdict` once."
    )
}

/// What it was sent back for before, if it was, and what its writer says to that.
fn sent_back(asked: &[&str], says: &str) -> String {
    let latest = asked.get(asked.len().saturating_sub(SHOWN_ASKED)..).unwrap_or_default();
    if latest.is_empty() {
        return String::new();
    }
    let list: Vec<String> = latest.iter().map(|asked| format!("- {}", asked.trim().replace('\n', "\n  "))).collect();
    let says = match says.trim() {
        "" => String::new(),
        says => format!(
            "Its writer says now:\n\n> {}\n\nWhere that shows that a reason was mistaken, it counts no more. ",
            head(says, ANSWER_CHARS).replace('\n', "\n> ")
        ),
    };
    format!(
        "\n\n## It was sent back before\n\nFor this, the newest last:\n\n{}\n\n{says}See whether that is mended. Ask for \
         something new only if the test would be wrong without it, and never for the opposite of what was asked for.",
        list.join("\n")
    )
}
