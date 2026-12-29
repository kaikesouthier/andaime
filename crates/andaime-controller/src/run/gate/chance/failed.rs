//! What a check says of its failures: which tests, which cases of them, and whether two are the same.

use super::book::read_book;
use super::notes::{CASES_SAID, SAID_BYTES, excerpt};
use crate::run::gate::failure::clip;
use andaime_core::ToolOutput;
use andaime_core::failure::{Names, is_passing_line, names_failure};
use andaime_tools::has_every_failure;
use std::collections::{BTreeMap, BTreeSet};

/// The most bytes of a test's name that are compared.
pub(super) const NAME_BYTES: usize = 160;

/// Whether a test of main failed as it does with a change: it said the same, or the same case in it failed. A
/// check shows a piece of a long report, and seldom the same one. Seen live: main and each change in turn had
/// their connection refused in the same two cases, one in ten said so in words that are alike, and the others
/// waited for another main.
pub(super) fn same_failure(name: &str, main: &str, said: &str) -> bool {
    alike(name, main, said) || !cases(main).is_disjoint(&cases(said))
}

/// Whether a file that failed twice failed on other cases each time, and said something else.
///
/// Seen live: a change broke one case of a file. Run by itself that file failed on another case, for the list of the
/// files to run was in its way, and it did on main too. So the change landed, and main failed for hours.
pub(super) fn other_cases(name: &str, first: &str, second: &str) -> bool {
    let (one, other) = (cases(first), cases(second));
    !one.is_empty() && !other.is_empty() && one.is_disjoint(&other) && !alike(name, first, second)
}

/// The cases that failed in what was said of a file.
pub(super) fn cases(said: &str) -> BTreeSet<String> {
    said.lines().skip(1).filter_map(|line| case_of(line.trim())).collect()
}

/// The case that a line below the name of a failed test tells of: the runner's word for it, or a frame in it.
fn case_of(line: &str) -> Option<String> {
    if let Some((_, function)) = line.rsplit_once(", in ").filter(|_| line.starts_with("File ")) {
        return function.starts_with("test").then(|| comparable(function)).flatten();
    }
    let named = ["ERROR: ", "FAIL: "].into_iter().find_map(|word| line.strip_prefix(word));
    let named = named.or_else(|| says_a_test_failed(line).then_some(line))?;
    comparable(named.split(" (").next().unwrap_or(named))
}

/// Whether a test that failed twice said the same: three in five of the words that either has are in
/// both. Its own name and what every failed run says do not count, and saying nothing is not the same.
pub(super) fn alike(name: &str, one: &str, other: &str) -> bool {
    let words = |text: &str| -> BTreeSet<String> {
        let words = text.split(|c: char| !c.is_alphabetic()).map(str::to_ascii_lowercase);
        words.filter(|w| w.chars().count() > 2 && !COMMON.contains(&w.as_str())).collect()
    };
    let own = words(name);
    let [one, other] = [one, other].map(|text| words(text).difference(&own).cloned().collect::<BTreeSet<_>>());
    let both = one.intersection(&other).count();
    both > 0 && both.saturating_mul(5) >= one.union(&other).count().saturating_mul(3)
}

/// The tests a failed command's output names, in a form two runs share: their numbers (a line, a
/// duration, an exit code) are left out. Without a line that names a test, the assertions and
/// errors stand in for it.
pub(super) fn tests_named(output: &str) -> BTreeSet<String> {
    let mut named = [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()];
    let [tests, failures, errors] = &mut named;
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty() && !is_passing_line(l)) {
        let Some(names) = names_failure(line) else { continue };
        let Some(name) = comparable(line) else { continue };
        let group = match names {
            Names::Failure if says_a_test_failed(line) => &mut *tests,
            Names::Failure => &mut *failures,
            Names::Error => &mut *errors,
        };
        group.insert(name);
    }
    named.into_iter().find(|group| !group.is_empty()).unwrap_or_default()
}

/// The failed tests an output names, without those that stand below another, as [`failed_lines`] has them.
pub(super) fn whole_tests(out: &ToolOutput) -> BTreeSet<String> {
    failed_lines(out).unwrap_or_default().into_iter().filter_map(comparable).collect()
}

/// The failed tests a gate's report names: each in the form two reports share, with its line. A list of tests
/// has them without their numbers; a line that has them is worth more to whoever looks for the test.
pub(crate) fn reported(report: &str) -> BTreeMap<String, String> {
    let lines: Vec<&str> = report.lines().map(|line| line.strip_prefix("- ").unwrap_or(line)).collect();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for line in failed_lines(&ToolOutput::ok(lines.join("\n"))).unwrap_or_default() {
        let Some(name) = comparable(line) else { continue };
        let known = found.entry(name).or_insert_with(|| line.to_owned());
        if known.contains('#') {
            line.clone_into(known);
        }
    }
    found
}

/// Whether every test that failed in `out` did so in what is told of another run, too.
pub(in crate::run) fn no_worse(out: &ToolOutput, theirs: &str) -> bool {
    let mine = whole_tests(out);
    !mine.is_empty() && mine.is_subset(&whole_tests(&ToolOutput::ok(theirs)))
}

/// The lines of an output that name a failed test, without those that stand below another: a runner that
/// names a file and what failed in it says so once for the file, and what is said of the file has the rest.
/// `None` for an output that was cut so short that a failure may be missing, or that names one no other run
/// can be compared with: that may be what matters.
pub(in crate::run::gate) fn failed_lines(out: &ToolOutput) -> Option<Vec<&str>> {
    let (tests, all) = lines_that_failed(out);
    all.then_some(tests)
}

/// The failed tests of `out` that nothing is known of, each by its line: none that failed by chance before, or on
/// main. Others may have failed too.
pub(in crate::run::gate) async fn unknown<'a>(ctx: &crate::run::RunCtx, out: &'a ToolOutput) -> Vec<&'a str> {
    let book = read_book(ctx).await;
    let new = |line: &&str| comparable(line).is_some_and(|name| !book.contains_key(&name));
    lines_that_failed(out).0.into_iter().filter(new).collect()
}

/// The lines of an output that name a failed test, as [`failed_lines`] has them, though more may have failed.
pub(in crate::run::gate) fn seen(out: &ToolOutput) -> Vec<&str> {
    lines_that_failed(out).0
}

/// What [`failed_lines`] has, and whether that is all.
pub(super) fn lines_that_failed(out: &ToolOutput) -> (Vec<&str>, bool) {
    let mut tests = Vec::new();
    let mut above: Option<usize> = None;
    let mut all = !out.truncated || has_every_failure(&out.content);
    for line in out.content.lines().filter(|l| !l.trim().is_empty()) {
        let deep = line.len() - line.trim_start().len();
        if above.is_some_and(|above| deep > above) {
            continue;
        }
        let test = line.trim();
        let fails = !is_passing_line(line) && names_failure(test).is_some() && says_a_test_failed(test);
        above = fails.then_some(deep);
        match comparable(test).filter(|_| fails) {
            Some(_) => tests.push(test),
            // A test without a name to compare it by. `FAILED (failures=1)` only counts those above it.
            None if fails && !test.starts_with("FAILED") && !test.starts_with("test result") => all = false,
            None => {}
        }
    }
    (tests, all)
}

/// What `output` says of the test `name`: the start of it, and the cases in it that failed further down.
pub(super) fn said_of(output: &str, name: &String) -> String {
    let mut said = excerpt(output, &BTreeSet::from([name]), SAID_BYTES).0.trim().to_owned();
    let mut told: BTreeSet<String> = said.lines().skip(1).filter_map(|line| case_of(line.trim())).collect();
    let mut deep = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let at = line.len() - line.trim_start().len();
        if deep.is_none_or(|deep| at <= deep) {
            deep = comparable(line.trim()).filter(|named| named == name).map(|_| at);
        } else if let Some(case) = case_of(line.trim())
            && told.len() < CASES_SAID
            && told.insert(case.clone())
        {
            said.push_str("\n  FAIL: ");
            said.push_str(&case);
        }
    }
    said
}

/// Whether a line that names a failure is a runner's own word about a test (`FAIL: name`,
/// `test name ... FAILED`, `not ok 3 - name`, `✗ name`), rather than what an assertion said.
pub(super) fn says_a_test_failed(line: &str) -> bool {
    line.starts_with("FAIL")
        || line.starts_with("not ok")
        || line.starts_with(['✗', '✘', '✕'])
        || line.ends_with("FAILED")
        || line.contains(" FAILED ")
}

/// `line` without its numbers and without what pytest adds after a test's name; `None` when no
/// word in it says which test it was (`FAILED (failures=1)`).
pub(in crate::run::gate) fn comparable(line: &str) -> Option<String> {
    let line = if line.starts_with("FAILED ") { line.split(" - ").next().unwrap_or(line) } else { line };
    let mut name = String::with_capacity(line.len().min(NAME_BYTES));
    for c in line.chars() {
        let c = if c.is_ascii_digit() { '#' } else { c };
        if !(c == '#' && name.ends_with('#')) {
            name.push(c);
        }
    }
    let telling = name
        .split(|c: char| !c.is_alphabetic())
        .any(|word| word.chars().count() > 2 && !COMMON.contains(&word.to_ascii_lowercase().as_str()));
    telling.then(|| clip(&name, NAME_BYTES).to_owned())
}

/// Words every failed run has, whichever test failed.
const COMMON: [&str; 34] = [
    "fail",
    "failed",
    "failure",
    "failures",
    "error",
    "errors",
    "test",
    "tests",
    "suite",
    "suites",
    "file",
    "files",
    "result",
    "results",
    "passed",
    "pass",
    "skipped",
    "ignored",
    "measured",
    "filtered",
    "out",
    "exit",
    "code",
    "total",
    "and",
    "the",
    "with",
    "traceback",
    "most",
    "recent",
    "call",
    "last",
    "assertionerror",
    "summary",
];

#[cfg(test)]
#[path = "failed_tests.rs"]
mod tests;
