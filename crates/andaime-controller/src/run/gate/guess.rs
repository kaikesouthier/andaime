//! Which change broke a group's check, as far as its output tells.
//!
//! The lines that name the failure often name the test, and the change at fault has a file that is
//! called like it. On 434 failures of a real project, each put into a group with five other changes of
//! those days, this named somebody in a quarter of the groups, and was right in nine of ten. A wrong
//! guess costs little: the others are checked too, and nobody is sent back for a guess.

use super::failure::{BEFORE, NAMES};
use std::collections::{BTreeSet, HashMap};

/// So much must speak against a change, and so many times as much as against the next one.
const ENOUGH: f64 = 4.0;
const AHEAD: f64 = 2.0;
/// The most lines that are read.
const LINES: usize = 40;
/// So much of an output is read that names no failure by itself.
const UNNAMED_CHARS: usize = 4_000;
/// What stands in paths and in failures everywhere, and tells nobody apart.
const COMMON: &[&str] = &[
    "and",
    "app",
    "assert",
    "assertion",
    "assertionerror",
    "call",
    "client",
    "core",
    "error",
    "exception",
    "exit",
    "fail",
    "failed",
    "failure",
    "false",
    "file",
    "for",
    "from",
    "index",
    "init",
    "json",
    "last",
    "lib",
    "line",
    "main",
    "mod",
    "most",
    "node",
    "none",
    "not",
    "page",
    "pages",
    "python",
    "recent",
    "route",
    "routes",
    "server",
    "spec",
    "src",
    "test",
    "tests",
    "the",
    "traceback",
    "true",
    "unittest",
    "with",
];

/// The one of `members`, each given by the files it changed, that the failure in `report` points at.
/// `None` when it points at nobody, or at more than one.
pub(super) fn at_fault(report: &str, members: &[Vec<String>]) -> Option<usize> {
    let lines: Vec<BTreeSet<String>> = failing(report).map(words).collect();
    let said: BTreeSet<&String> = lines.iter().flatten().collect();
    let files: Vec<Vec<BTreeSet<String>>> =
        members.iter().map(|files| files.iter().map(|f| words(f)).collect()).collect();
    // A word that many of them have in their paths says less about each.
    let mut had: HashMap<&String, f64> = HashMap::new();
    for of in &files {
        for word in of.iter().flatten().collect::<BTreeSet<_>>() {
            *had.entry(word).or_default() += 1.0;
        }
    }
    let worth = |word: &String| had.get(word).map_or(0.0, |n| 1.0 / n);
    let against = |of: &Vec<BTreeSet<String>>| {
        let all: BTreeSet<&String> = of.iter().flatten().collect();
        let any: f64 = all.iter().filter(|w| said.contains(*w)).map(|w| worth(w)).sum();
        // Two words of one path in one line are no chance: that is the name of the test.
        let named = of.iter().flat_map(|file| lines.iter().map(move |line| (file, line)));
        let named = named.map(|(file, line)| file.intersection(line).collect::<Vec<_>>()).filter(|w| w.len() > 1);
        any + named.map(|w| w.into_iter().map(|w| 2.0 * worth(w)).sum()).fold(0.0, f64::max)
    };
    let mut ranked: Vec<(usize, f64)> = files.iter().map(against).enumerate().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let (first, most) = *ranked.first()?;
    let next = ranked.get(1).map_or(0.0, |r| r.1);
    (most >= ENOUGH && most >= AHEAD * next).then_some(first)
}

/// Before the tests of a report that main passes, where main fails others of it: only these say who is at fault.
pub(super) const OWN: &str = "But main passes these, which fail with this work:\n";

/// Before the tests of a report that failed each time, where others passed the last time.
pub(super) const TWICE: &str = "What failed each time:\n";

/// The lines of a gate's report that name the failure.
fn failing(report: &str) -> impl Iterator<Item = &str> {
    let report = report.split_once(OWN).or_else(|| report.split_once(TWICE)).map_or(report, |(_, own)| own);
    let named = report.split_once(NAMES).map(|(_, rest)| rest.split_once(BEFORE).map_or(rest, |(lines, _)| lines));
    let cut = report.char_indices().nth(UNNAMED_CHARS).map_or(report.len(), |(at, _)| at);
    let text = named.unwrap_or_else(|| report.get(..cut).unwrap_or(report));
    let tells = |line: &&str| {
        let line = line.to_lowercase();
        ["fail", "error", "assert", "not ok", "✗"].iter().any(|word| line.contains(word))
    };
    text.lines().filter(tells).take(LINES)
}

/// The words of a path or a line that may tell changes apart, `camelCase` taken apart too.
fn words(text: &str) -> BTreeSet<String> {
    let (mut found, mut word, mut small) = (BTreeSet::new(), String::new(), false);
    for c in text.chars().chain([' ']) {
        if !c.is_ascii_alphanumeric() || (small && c.is_ascii_uppercase()) {
            let whole = std::mem::take(&mut word);
            if whole.len() > 2 && !whole.bytes().all(|b| b.is_ascii_digit()) && !COMMON.contains(&whole.as_str()) {
                found.insert(whole);
            }
        }
        if c.is_ascii_alphanumeric() {
            word.push(c.to_ascii_lowercase());
        }
        small = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members() -> Vec<Vec<String>> {
        let of = |files: &[&str]| files.iter().map(|f| (*f).to_owned()).collect();
        vec![
            of(&["core/server.py", "core/billing/invoice.py", "tests/test_billing_invoice_number.py"]),
            of(&["core/server.py", "panel/app/api/account/sessions/route.ts", "tests/test_account_sessions_api.py"]),
            of(&["core/server.py", "tools/look/walk.mjs"]),
        ]
    }

    #[test]
    fn the_failing_test_names_the_change_that_is_called_like_it() {
        let report = "The check `ci` failed on main merged with T-1, T-2, T-3 (exit code 1):\n\
                      The lines that name the failure:\n\
                      FAIL: test_account_sessions_api (tests.panel_api.Sessions)\n\
                      AssertionError: 404 != 200\n\n\
                      What came right before the first of them:\nerror billing invoice number is fine\n";
        assert_eq!(at_fault(report, &members()), Some(1));
    }

    #[test]
    fn a_failure_that_fits_nobody_or_everybody_names_nobody() {
        let report = |line: &str| format!("The lines that name the failure:\n{line}\n");
        assert_eq!(at_fault(&report("FAIL: test_dns_zone_import"), &members()), None);
        assert_eq!(at_fault(&report("FAILED core/server.py: error in main"), &members()), None);
        assert_eq!(at_fault("ok, all of it passed: account sessions", &members()), None, "no line fails");
        let both = "FAIL: test_account_sessions_api\nFAIL: test_billing_invoice_number";
        assert_eq!(at_fault(&report(both), &members()), None);
        assert_eq!(at_fault(&report("FAIL: x"), &[]), None);
        let once = format!("{}\n{TWICE}- FAIL: test_billing_invoice_number", report(both));
        assert_eq!(at_fault(&once, &members()), Some(0), "the other one passed when it ran again");
    }

    #[test]
    fn words_come_from_paths_and_names_of_every_style() {
        let of = |text| words(text).into_iter().collect::<Vec<_>>();
        assert_eq!(of("panel/app/(panel)/sites/[id]/SiteCard.tsx"), ["card", "panel", "site", "sites", "tsx"]);
        assert_eq!(of("tests/test_a5_step4_end_session.py: line 312"), ["end", "session", "step4"]);
        assert!(of("v2 404 in main()").is_empty());
    }
}
