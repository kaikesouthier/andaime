//! What an agent hears when the merge gate sent its work back.
//!
//! The gate keeps up to some 20,000 characters of a reason, and a task may come back several
//! times. An agent that is given all of it has little room left for its work, so it reads what
//! names the failure, and a line for each earlier time. The rest is in a file ([`super::aside`]).

use super::aside::BACK;
use super::packet::start_of;
use andaime_core::failure::{Names, is_passing_line, names_failure};
use std::collections::HashSet;
use std::fmt::Write as _;

/// The most of the gate's last entries that are read for their reasons.
pub(super) const REASONS_READ: u32 = 12;
/// The most characters of the newest reason in the message.
const NEWEST_CHARS: usize = 1_800;
/// The earlier reasons told, and the most characters of each.
const EARLIER_TOLD: usize = 4;
const EARLIER_CHARS: usize = 200;
/// The most characters of one line of a log.
const LINE_CHARS: usize = 300;
/// The lines after one that names a failure that belong to it: what was expected, and what came.
const AFTER: usize = 6;
/// How the gate starts a reason that lists what the auditor found.
const AUDIT: &str = "The audit sent it back:\n- ";

/// What an agent may do about a point of an auditor's that is wrong.
const WRONG_POINT: &str = "\n\nIs one of these points wrong, or does it ask for what is not there? Never make something \
                           up to get past it. Leave it, and say in `done` when you call `finish` what you looked at \
                           and what it shows: the next reviewer looks there too.";

/// The gate's reasons as an agent is told them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Told {
    pub text: String,
    /// Some of what the gate said was left out.
    pub cut: bool,
}

/// Tells `reasons`, the newest first. `None` if there is none.
pub(super) fn told(reasons: &[String]) -> Option<Told> {
    let (newest, earlier) = reasons.split_first()?;
    let newest = newest.trim();
    let mut text = shortened(newest, NEWEST_CHARS);
    let mut cut = text != newest;
    let mut lines: Vec<(String, usize)> = Vec::new();
    for reason in earlier.iter().map(|r| r.trim()).filter(|r| !r.is_empty()) {
        let line = in_a_line(reason);
        cut |= line != reason;
        match lines.iter_mut().find(|(known, _)| *known == line) {
            Some((_, times)) => *times += 1,
            None => lines.push((line, 1)),
        }
    }
    cut |= lines.len() > EARLIER_TOLD;
    if !lines.is_empty() {
        text.push_str("\n\nWhy it came back before, the latest first. Do not bring that back:\n");
        for (line, times) in lines.iter().take(EARLIER_TOLD) {
            let often = if *times > 1 { format!("({times} times) ") } else { String::new() };
            let _ = write!(text, "\n- {often}{line}");
        }
    }
    Some(Told { text, cut })
}

/// What an agent hears when the work on `task` comes back: what to do, how the latest main went in
/// (`synced`), and the gate's reasons. `laid`: what was left out is in [`BACK`].
pub(super) fn came_back(task: &str, told: Option<&Told>, synced: &str, laid: bool) -> String {
    let Some(told) = told else {
        return format!("The work on {task} came back unmerged. Check it, then call `finish` again. {synced}");
    };
    let more = if laid && told.cut { format!("\n\nAll the gate said: `{BACK}`.") } else { String::new() };
    let wrong = if told.text.contains(AUDIT.trim_end_matches("\n- ")) { WRONG_POINT } else { "" };
    format!(
        "The merge gate sent the work on {task} back. Mend the cause, run the part that failed yourself, then call \
         `finish` again. {synced}\n\nThe gate's reason:\n\n{}{wrong}{more}",
        told.text
    )
}

/// What an agent hears that is at work on `task` again when a check of the gate's fails after all.
pub(super) fn found_late(task: &str, found: &str) -> String {
    format!(
        "The merge gate's checks of the work on {task} ran on after it came back, and one failed too. Mend that as well \
         before you call `finish` again:\n\n{}",
        shortened(found.trim(), NEWEST_CHARS)
    )
}

/// `reason` in at most `max` characters: whole if it fits; else some of each point an auditor made,
/// or the lines of a log that say most.
fn shortened(reason: &str, max: usize) -> String {
    if reason.chars().count() <= max {
        return reason.to_owned();
    }
    let Some(points) = reason.strip_prefix(AUDIT) else { return telling_lines(reason, max) };
    let points: Vec<&str> = points.split("\n- ").collect();
    let head = AUDIT.trim_end_matches("\n- ");
    // The short ones leave their room to the long ones.
    let mut by_length: Vec<usize> = points.iter().map(|p| p.chars().count() + 3).collect();
    by_length.sort_unstable();
    let mut room = max.saturating_sub(head.len());
    let mut each = room;
    for (i, length) in by_length.iter().enumerate() {
        each = room / (by_length.len() - i);
        if *length > each {
            break;
        }
        room -= length;
    }
    let points: Vec<String> = points.iter().map(|p| format!("\n- {}", start_of(p, each.saturating_sub(3)))).collect();
    format!("{head}{}", points.concat())
}

/// The lines of a failed check's report that say most, in at most `max` characters: which check it
/// was, the lines that name a failure, what follows each of them, and the end.
fn telling_lines(report: &str, max: usize) -> String {
    let lines: Vec<String> = report
        .lines()
        .filter(|l| !l.trim().is_empty() && !is_passing_line(l))
        .map(|l| l.trim_end().chars().take(LINE_CHARS).collect())
        .collect();
    let that = |want: Names| -> Vec<usize> {
        lines.iter().enumerate().filter(|(_, l)| names_failure(l) == Some(want)).map(|(i, _)| i).collect()
    };
    let (failures, errors) = (that(Names::Failure), that(Names::Error));
    let first = if failures.is_empty() { &errors } else { &failures };
    let after = first.iter().flat_map(|i| i + 1..=i + AFTER);
    let mut taken: Vec<usize> = Vec::new();
    let mut known: HashSet<&str> = HashSet::new();
    let mut left = max;
    // A hundred failed tests must leave room for what one of them says.
    let steps: [(Vec<usize>, usize); 4] = [
        (std::iter::once(0).chain(first.iter().copied()).collect(), max / 2),
        (after.collect(), 0),
        (errors.clone(), 0),
        ((0..lines.len()).rev().collect(), 0),
    ];
    for (step, keep) in steps {
        for i in step {
            let Some(line) = lines.get(i) else { continue };
            // The line, its end, and the mark of a gap before it.
            let length = line.chars().count() + GAP.len() + 1;
            if left < keep + length || taken.contains(&i) || !known.insert(line) {
                continue;
            }
            left -= length;
            taken.push(i);
        }
    }
    taken.sort_unstable();
    let mut text = String::new();
    let mut next = 0;
    for i in taken {
        if i > next {
            text.push_str(GAP);
        }
        text.push_str(lines.get(i).map_or("", String::as_str));
        text.push('\n');
        next = i + 1;
    }
    text.truncate(text.trim_end().len());
    text
}

/// What stands for lines that were left out.
const GAP: &str = "[…]\n";

/// `reason` in one line: which check failed and the first line that says why, or the start of what
/// an auditor found.
fn in_a_line(reason: &str) -> String {
    let named = |want: Names| reason.lines().skip(1).find(|l| !is_passing_line(l) && names_failure(l) == Some(want));
    let line = match named(Names::Failure).or_else(|| named(Names::Error)) {
        Some(why) if !reason.starts_with(AUDIT) => {
            format!("{} {}", reason.lines().next().unwrap_or_default().trim(), why.trim())
        }
        _ => reason.to_owned(),
    };
    start_of(&line, EARLIER_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the gate says of a failed check: the start of its sentence, then `log`.
    fn check(log: &str) -> String {
        format!("The check `Unit` failed on main merged with your branch (exit code 1):\n{log}")
    }

    fn long_log() -> String {
        let mut log: Vec<String> = (0..40).map(|i| format!("collecting part {i} of the tests")).collect();
        log.push("FAIL: test_expiry (tests.test_links.Links)".into());
        log.push("Traceback (most recent call last):".into());
        log.push("  File \"tests/test_links.py\", line 31, in test_expiry".into());
        log.push("AssertionError: 200 != 404".into());
        log.extend((0..60).map(|i| format!("test_{i} ... ok")));
        log.extend((0..60).map(|i| format!("closing part {i} of the tests")));
        log.push("Ran 61 tests in 3.2s".into());
        check(&log.join("\n"))
    }

    #[test]
    fn a_short_reason_is_told_whole() {
        let one = told(&["  the tests fail\nin a.py ".to_owned()]).unwrap();
        assert_eq!(one, Told { text: "the tests fail\nin a.py".into(), cut: false });
        assert_eq!(told(&[]), None);
        let back = came_back("T-007", Some(&one), "The latest main is merged.", false);
        assert!(back.contains("sent the work on T-007 back") && back.ends_with("in a.py"), "{back}");
        assert!(back.contains("again. The latest main is merged.\n"), "{back}");
        assert!(came_back("T-007", None, "", false).contains("came back unmerged"));
    }

    #[test]
    fn of_a_long_log_the_failure_is_told_and_what_it_says() {
        let one = told(&[long_log()]).unwrap();
        assert!(one.cut && one.text.chars().count() <= NEWEST_CHARS, "{}", one.text);
        for part in [
            "The check `Unit` failed on main merged with your branch (exit code 1):\n[…]\nFAIL: test_expiry",
            "line 31, in test_expiry\nAssertionError: 200 != 404\n",
            "Ran 61 tests in 3.2s",
        ] {
            assert!(one.text.contains(part), "{part}\n---\n{}", one.text);
        }
        assert!(!one.text.contains("... ok"), "{}", one.text);

        // Many failures leave room for what the first of them says.
        let many: Vec<String> =
            (0..200).map(|i| format!("FAILED tests/test_{i}.py::test_x\n  got {i}, wanted {}", i + 1)).collect();
        let one = told(&[check(&many.join("\n"))]).unwrap();
        assert!(one.text.contains("FAILED tests/test_0.py::test_x\n  got 0, wanted 1\n"), "{}", one.text);
        assert!(one.text.chars().count() <= NEWEST_CHARS, "{}", one.text);

        // Nothing names a failure: the end is the best there is.
        let silent = told(&[check(&"something else\n".repeat(400))]).unwrap();
        assert!(silent.text.ends_with("something else"), "{}", silent.text);
    }

    #[test]
    fn of_an_audit_every_point_is_told() {
        let long = "The table is cut off at 375 px. ".repeat(30);
        let points: Vec<String> = (0..5).map(|i| format!("\n- Point {i}: {long}")).collect();
        let reason =
            format!("The audit sent it back:{}\n- A short one: FAILED is no word for a page.", points.concat());
        let one = told(std::slice::from_ref(&reason)).unwrap();
        for i in 0..5 {
            assert!(one.text.contains(&format!("\n- Point {i}: The table is cut off")), "{}", one.text);
        }
        assert!(one.text.ends_with("\n- A short one: FAILED is no word for a page."), "{}", one.text);
        let length = one.text.chars().count();
        assert!(one.cut && length <= NEWEST_CHARS && length > NEWEST_CHARS * 3 / 4, "{length}: {}", one.text);
        let again = told(&["conflicts in a.py".into(), reason]).unwrap();
        assert!(again.text.contains("\n- The audit sent it back: - Point 0: The table"), "{}", again.text);
        assert!(came_back("T-007", Some(&one), "", true).ends_with("\n\nAll the gate said: `.andaime/sent-back.md`."));
        assert!(!came_back("T-007", Some(&one), "", false).contains(".andaime"), "it could not be laid");
        assert!(came_back("T-007", Some(&one), "", false).contains("Never make something up to get past it"));
        let log = came_back("T-007", told(&[long_log()]).as_ref(), "", false);
        assert!(!log.contains("make something up"), "a check is not argued with: {log}");
    }

    #[test]
    fn earlier_reasons_are_a_line_each_and_the_same_one_is_told_once() {
        let reasons = ["The page is empty.".to_owned(), long_log(), "Conflicts in: a.py.".to_owned(), long_log()];
        let one = told(&reasons).unwrap();
        assert!(one.text.starts_with("The page is empty.\n\nWhy it came back before"), "{}", one.text);
        let lines: Vec<&str> = one.text.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(
            lines,
            [
                "- (2 times) The check `Unit` failed on main merged with your branch (exit code 1): FAIL: test_expiry \
                 (tests.test_links.Links)",
                "- Conflicts in: a.py."
            ]
        );
        assert!(one.cut);
        let many: Vec<String> = (0..9).map(|i| format!("Reason {i}")).collect();
        let one = told(&many).unwrap();
        assert!(one.cut && one.text.contains("Reason 4") && !one.text.contains("Reason 5"), "{}", one.text);
    }
}
