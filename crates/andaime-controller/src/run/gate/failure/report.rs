//! What the owner of a failed command gets of its output.

use super::environment::ran_out_of_time;
use andaime_core::ToolOutput;
use andaime_core::failure::{Names, is_passing_line, is_the_runners_word, names_failure};
use serde_json::Value;
use std::fmt::Write as _;

/// A failed command's output up to this many bytes goes to the owner whole.
pub(super) const REPORT_WHOLE: usize = 4096;
/// The most lines naming a failure a report lists, and their bytes together.
const REPORT_NAMED: usize = 20;
const REPORT_NAMED_BYTES: usize = 1536;
/// The bytes of output a report shows from the first of those lines on, and from the end.
const REPORT_CONTEXT_BYTES: usize = 2048;
/// The bytes of output right before the first of those lines: a script that sums up what it found
/// (`FAIL: unexpected findings above`) names the failure after it has told it.
const REPORT_BEFORE_BYTES: usize = 1536;
const REPORT_TAIL_BYTES: usize = 512;
/// How Python begins to tell where an error came from.
pub(super) const TRACEBACK: &str = "Traceback (most recent call last):";
/// The most bytes of one line in a report.
pub(super) const REPORT_LINE_BYTES: usize = 400;
/// How the lines begin that git and npm print for people, such as for every checkout of a commit. Eight of those
/// took half of a report, and the second failure was not in it.
const ADVICE: &[&str] = &[
    "npm notice",
    "npm warn deprecated ",
    "hint:",
    "Note: switching to '",
    "You are in 'detached HEAD' state.",
    "changes and commit them, and you can discard any commits you make in this",
    "state without impacting any branches by switching back to a branch.",
    "If you want to create a new branch to retain commits you create, you may",
    "do so (now or later) by using -c with the switch command. Example:",
    "  git switch -",
    "Or undo this operation with:",
    "Turn off this advice by setting config variable ",
];

/// How a [`failure_report`] begins, and what comes after the lines it lists first.
pub(in crate::run::gate) const NAMES: &str = "The lines that name the failure:";
pub(in crate::run::gate) const BEFORE: &str = "What came right before the first of them:";

/// What the owner of a failed command gets of its output: a short one whole; of a long one the
/// lines that name a failure, what came right before the first of them, the output from there on,
/// and the end, each cut to a bound. A script that goes on after a failure buries it under the lines of everything that
/// passed after it, so those lines are left out, and the advice of git and npm, and the end alone is never trusted to show it.
/// Tests that pass print tracebacks too, so what a runner says of a failed test comes before them.
#[must_use]
pub(in crate::run::gate) fn failure_report(output: &str) -> String {
    let output = output.trim_end();
    if output.len() <= REPORT_WHOLE {
        return output.to_owned();
    }
    let advice = |l: &str| ADVICE.iter().any(|a| l.starts_with(a));
    let says_something = |l: &&str| !l.trim().is_empty() && !is_passing_line(l) && !advice(l);
    let lines: Vec<&str> = output.lines().filter(says_something).collect();
    let named: Vec<(usize, Names)> =
        lines.iter().enumerate().filter_map(|(i, l)| names_failure(l).map(|n| (i, n))).collect();
    let plain = || named.iter().filter(|(_, n)| *n == Names::Failure).map(|(i, _)| *i);
    let errors = || named.iter().filter(|(_, n)| *n == Names::Error).map(|(i, _)| *i);
    // `FAILED (failures=1)` counts what was told above it.
    let told = named
        .iter()
        .map(|(i, _)| *i)
        .find(|i| lines.get(*i).is_some_and(|l| is_the_runners_word(l) && !l.trim_start().starts_with("FAILED (")));
    let Some(first) = told.or_else(|| plain().chain(errors()).next()) else {
        // Nothing names a failure: the end is the best there is.
        let rest = if lines.is_empty() { output.to_owned() } else { lines.join("\n") };
        return crate::run::gate::attempt::tail(&rest, REPORT_WHOLE);
    };
    let line = |i: usize| clip(lines.get(i).copied().unwrap_or_default().trim_end(), REPORT_LINE_BYTES);

    // The first line of a traceback says nothing by itself: it is listed only where there is nothing else.
    let bare = |i: &usize| lines.get(*i).is_some_and(|l| l.trim() == TRACEBACK);
    let all_bare = named.iter().all(|(i, _)| bare(i));
    let mut listed: Vec<usize> = Vec::new();
    let mut bytes = 0;
    let from_first_on = plain().filter(|i| *i >= first).chain(plain().filter(|i| *i < first));
    for i in from_first_on.chain(errors()).filter(|i| all_bare || !bare(i)).take(REPORT_NAMED) {
        bytes += line(i).len() + 1;
        if bytes > REPORT_NAMED_BYTES {
            break;
        }
        listed.push(i);
    }
    listed.sort_unstable_by_key(|i| (*i < first, *i));
    let mut report = format!("{NAMES}\n");
    for i in &listed {
        report.push_str(line(*i));
        report.push('\n');
    }
    if named.len() > listed.len() {
        let _ = writeln!(report, "[… and {} more like these]", named.len() - listed.len());
    }

    let mut from = first;
    let mut bytes = 0;
    while from > 0 {
        bytes += line(from - 1).len() + 1;
        if bytes > REPORT_BEFORE_BYTES {
            break;
        }
        from -= 1;
    }
    if from < first {
        report.push('\n');
        report.push_str(BEFORE);
        report.push('\n');
        for i in from..first {
            report.push_str(line(i));
            report.push('\n');
        }
    }

    report.push_str("\nThe output from the first of them on, without the lines that passed:\n");
    let mut next = first;
    let mut bytes = 0;
    while next < lines.len() {
        bytes += line(next).len() + 1;
        if bytes > REPORT_CONTEXT_BYTES {
            break;
        }
        report.push_str(line(next));
        report.push('\n');
        next += 1;
    }

    let mut end = lines.len();
    let mut bytes = 0;
    while end > next {
        bytes += line(end - 1).len() + 1;
        if bytes > REPORT_TAIL_BYTES {
            break;
        }
        end -= 1;
    }
    if end < lines.len() {
        report.push_str("\nThe end of the output:\n");
        for i in end..lines.len() {
            report.push_str(line(i));
            report.push('\n');
        }
    }
    report.truncate(report.trim_end().len());
    report
}

/// The first line of `output` that names a failure, if any does: a runner's word before what a test printed.
#[must_use]
pub(in crate::run::gate) fn first_failing_line(output: &str) -> Option<&str> {
    let first = |tells: &dyn Fn(&str) -> bool| output.lines().map(str::trim).find(|l| !is_passing_line(l) && tells(l));
    first(&|l| names_failure(l).is_some() && is_the_runners_word(l) && !l.starts_with("FAILED ("))
        .or_else(|| first(&|l| names_failure(l) == Some(Names::Failure)))
        .or_else(|| first(&|l| names_failure(l) == Some(Names::Error)))
}

/// How a failed command ended, for the sentence that names it.
#[must_use]
pub(in crate::run::gate) fn how_it_ended(out: &ToolOutput) -> String {
    let meta = &out.metadata;
    if ran_out_of_time(out) {
        return "it timed out".to_owned();
    }
    match (meta.get("exit_code").and_then(Value::as_i64), meta.get("signal").and_then(Value::as_i64)) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None) => "no exit code".to_owned(),
    }
}

/// The start of `text`, at most `max` bytes, on a character boundary.
pub(in crate::run::gate) fn clip(text: &str, max: usize) -> &str {
    let mut at = max.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text.get(..at).unwrap_or_default()
}
