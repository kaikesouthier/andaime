//! The text of an auditor's packet, part by part.

use super::{Beside, LEFT_OUT, REPORT_CHARS, changed_files};
use crate::run::gate::{fetches, rounds, sources};
use crate::run::pages::named;
use crate::run::prove::{doors, pleasing};
use crate::run::undone;
use andaime_store::TaskRow;
use std::fmt::Write as _;

/// The packet with these parts: what earlier audits asked for, what the tries found, the skills and
/// the change. Checks may still be running alongside the audit (it starts right after the task
/// done-test passes), so it says they are configured on the merged tree rather than claiming they
/// already passed.
pub(super) fn with_parts(
    t: &TaskRow,
    diff: &serde_json::Value,
    checks: &[String],
    pages: &[String],
    beside: &Beside,
    [points, tried, skills, patch]: [&str; 4],
) -> String {
    let d = &t.data;
    let mut p = format!("# Review task {}: {}\n\n", t.id, t.title);
    let sections: [(&str, &str); 15] = [
        ("Description", &d.description),
        ("What was first asked for", &beside.asked),
        ("The outcome", &beside.outcome),
        ("What the tries of it found", tried),
        ("Outcomes it changes", &beside.claims),
        ("Contract", &d.contract),
        ("Done-test", &d.done_test),
        ("Work of this kind", skills),
        ("Files the task was expected to change", &expected(&d.files)),
        ("Files no agent can change", &owned(beside)),
        ("What its builder was told", &builder_told(beside)),
        ("Checks configured on the merged tree", &configured(checks)),
        ("Services it may use", beside.services.as_deref().unwrap_or_default()),
        ("What its builder reports", &reported(t)),
        ("What earlier audits asked for", points),
    ];
    for (title, body) in sections {
        if !body.trim().is_empty() {
            let _ = write!(p, "## {title}\n\n{}\n\n", body.trim());
        }
    }
    p.push_str(&change(diff, patch));
    p.push_str(&look_at(pages, beside));
    p.push_str(&questions(patch, beside));
    p.push_str(
        "Your workspace is the merged tree: main with this task's branch merged in. Read files there when the diff \
         is not enough, then call `verdict` once.",
    );
    p
}

fn expected(files: &[String]) -> String {
    if files.is_empty() {
        return "Any file.".to_owned();
    }
    format!("{}\n\nOthers may change too, where the task cannot be done right without it.", files.join("\n"))
}

/// Which files are the owner's, if any are.
fn owned(beside: &Beside) -> String {
    let Some(owners) = &beside.owners else { return String::new() };
    format!(
        "{owners}: the owner's. The machine puts back what an agent changes there. So nothing in them is a reason to \
         send this back, also where the task or an earlier audit asks for it: judge the rest."
    )
}

/// What the owner and the overseer told its builder, if they did.
fn builder_told(beside: &Beside) -> String {
    if beside.told.is_empty() {
        return String::new();
    }
    format!(
        "{}\n\nThe overseer shares out the work: what it gave to another task or told the builder to leave is not \
         missing here, also where the description or an earlier audit asks for it. The owner's word goes before both.",
        beside.told
    )
}

fn configured(checks: &[String]) -> String {
    if checks.is_empty() {
        return "No checks are configured; the change merges only if this audit approves.".to_owned();
    }
    format!(
        "{} (configured on the same merged tree; the gate runs them alongside this audit and merges only if \
         they all pass)",
        checks.join(", ")
    )
}

/// The change itself.
fn change(diff: &serde_json::Value, patch: &str) -> String {
    let files = changed_files(diff);
    let stat = diff.get("stat").and_then(|s| s.as_str()).unwrap_or_default();
    let mut text = format!(
        "## The change\n\nFiles changed: {}\n\n```\n{}\n```\n\n```diff\n{}\n```\n\n",
        if files.is_empty() { "none".to_owned() } else { files.join(", ") },
        stat.trim_end(),
        patch
    );
    if diff.get("truncated").and_then(serde_json::Value::as_bool) == Some(true) || patch.ends_with(LEFT_OUT) {
        text.push_str("The diff was cut to fit. Read the changed files in the workspace for the rest.\n\n");
    }
    text
}

/// How to look at the `pages` that the change shows on, if there are any.
fn look_at(pages: &[String], beside: &Beside) -> String {
    if pages.is_empty() {
        return String::new();
    }
    let how = match &beside.shown {
        Some(how) => how.trim_end(),
        None => "How to build and serve the project is in its README or its scripts.",
    };
    format!(
        "## Look at it\n\nThis change shows on a page: {}. Before you approve, call `look` on the pages it \
         changes, on a phone and on a desktop, and judge what you see as a demanding visitor would. {how}\n\n",
        named(pages)
    )
}

/// What else the auditor has to answer, as the change and what is known beside it ask for it.
fn questions(patch: &str, beside: &Beside) -> String {
    let asked = [
        sources::named(patch).then(|| sources::QUESTION.to_owned()),
        sources::never_opened(&beside.unopened),
        undone::question(&beside.undone),
        fetches::question(patch, &beside.brief),
        doors::of_the_change(patch),
        pleasing::of_the_change(patch),
        (!beside.rounds.is_empty()).then(|| rounds::question(beside.rounds.len())),
    ];
    asked.into_iter().flatten().collect()
}

/// What the builder of `t` said at `finish`. Many tasks ask for something there: what was measured, what
/// was tried, what is left. Who judges the change without it misses that each time anew.
fn reported(t: &TaskRow) -> String {
    let field = |name: &str| {
        let said = t.data.result.as_ref()?.get(name)?.as_str()?.trim();
        (!said.is_empty()).then(|| said.chars().take(REPORT_CHARS).collect::<String>())
    };
    let named = [("done", "Done"), ("tests", "Tests"), ("next", "Left to do"), ("blockers", "In the way")];
    let said: Vec<String> =
        named.iter().filter_map(|(name, title)| Some(format!("{title}: {}", field(name)?))).collect();
    if said.is_empty() {
        return String::new();
    }
    let said: String = said.join("\n").chars().take(REPORT_CHARS).collect();
    let quoted: String = said.lines().map(|line| format!("> {line}\n")).collect();
    format!(
        "Where the task asks for something in the report, such as numbers, what was tried or a cause, it is here. About \
         the code these are claims: the change says whether they are true.\n\n{quoted}"
    )
}
