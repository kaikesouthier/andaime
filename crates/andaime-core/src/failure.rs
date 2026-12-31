//! Which lines of a command's output say that something failed or passed, in the words that test
//! runners, compilers and shells share. A worker keeps the failing ones of an output too long to
//! keep whole, and the merge gate shows them to whoever has to fix it.

/// How plainly a line of output names a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
    /// A failed test, an assertion, a panic, a traceback or a syntax error.
    Failure,
    /// An error message: passing tests print those too, so they give way to the lines above.
    Error,
}

/// Whether a line of output says that something passed (`PASS: name`, `ok 3 - name`,
/// `test name ... ok`, `name PASSED [ 10%]`, `✓ name`) and names no failure of its own.
#[must_use]
pub fn is_passing_line(line: &str) -> bool {
    let t = line.trim().trim_start_matches(['-', '[', '(', ' ']);
    let word_end = t.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(t.len());
    let (word, rest) = t.split_at(word_end);
    match word {
        "ok" => return true,
        // `PASS: 312 FAIL: 2` counts; it is not one thing that passed.
        "PASS" | "PASSED" | "OK" => {
            return !rest.trim_start_matches([':', '=', ' ', '\t']).starts_with(|c: char| c.is_ascii_digit());
        }
        _ => {}
    }
    if t.starts_with(['✓', '✔', '√']) {
        return true;
    }
    (t.ends_with("... ok") || has_word(t, "PASSED")) && names_failure(t) != Some(Names::Failure)
}

/// Whether, and how plainly, a line names a failure, in the words test runners, compilers and
/// shells share. A count of zero (`FAILED: 0`, `no failures`) names none, and so does the word in
/// prose (`request failed`, `failed on main merged with your branch`): lower case and title case
/// count only where a runner sums a failure up (`1 failed`, `Tests: 1 failed`, `failed:`,
/// `fails=2`, `.NET`'s `Failed TestX`), while a runner's capitals name it anywhere.
#[must_use]
pub fn names_failure(line: &str) -> Option<Names> {
    let t = line.trim_start();
    let lower = t.to_ascii_lowercase();
    if says_failed(t)
        || ["FAILS", "FAILING"].iter().any(|word| has_word(t, word))
        || names_a_summary_failure(t, &lower)
        || t.starts_with("Traceback")
        || t.starts_with("panic:")
        || t.contains("panicked at")
        || t.contains("AssertionError")
        || t.contains("SyntaxError")
        || has_word(&lower, "syntax error")
        || has_word(&lower, "syntax errors")
    {
        return Some(Names::Failure);
    }
    if has_word(&lower, "error")
        || has_word(&lower, "errors")
        || has_error_colon(&lower)
        || lower.contains("error[")
        || lower.starts_with("fatal:")
    {
        return Some(Names::Error);
    }
    None
}

/// Whether a line that names a failure is the word of whoever ran the tests (`FAIL: name`, `not ok 3 - name`,
/// `✗ name`, unittest's `ERROR: test_name`). A traceback, an assertion or an error message may as well be what a
/// test that passed has printed.
#[must_use]
pub fn is_the_runners_word(line: &str) -> bool {
    let t = line.trim_start();
    says_failed(t) || (t.starts_with("ERROR") && has_word(t, "ERROR") && names_a_test(t))
}

/// Whether `text` has a test's name: a token that begins with `test` (`test_a`, `tests.test_a.C`),
/// not those letters inside another word (`latest`, `contest`).
fn names_a_test(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("test").any(|(at, _)| !lower.get(..at).unwrap_or_default().ends_with(in_word))
}

/// Whether a line says in a runner's own words that something failed: its words in capitals or its
/// symbols, not prose (`request failed`) or letters in another word.
fn says_failed(t: &str) -> bool {
    ["FAIL", "FAILED", "FAILURE", "FAILURES"].iter().any(|w| has_word(t, w))
        || t.starts_with("not ok")
        || t.starts_with(['✗', '✘', '✕'])
}

/// Whether `line` names a failure in a runner's summary, in lower or title case: a count
/// (`1 failed`, `Tests: 1 failed`, `1 example, 1 failure`, `2 tests failing`), a field (`failed:`,
/// `fails=2`), or `.NET`'s `Failed TestX`. The words in prose (`request failed`, `failed to
/// connect`, `failed on main merged with…`) name no failure. `lower` is `line` in ASCII lower case,
/// so both share their byte offsets.
fn names_a_summary_failure(line: &str, lower: &str) -> bool {
    ["fail", "failed", "fails", "failing", "failure", "failures"].iter().any(|word| {
        lower.match_indices(word).any(|(at, _)| {
            let before = lower.get(..at).unwrap_or_default();
            let after = lower.get(at + word.len()..).unwrap_or_default();
            !before.ends_with(in_word)
                && !after.starts_with(in_word)
                && !says_none(before, after)
                && (after_a_field(after)
                    || after_a_count(before)
                    || is_dotnet_failed_test(
                        line.get(..at).unwrap_or_default(),
                        line.get(at + word.len()..).unwrap_or_default(),
                    ))
        })
    })
}

/// Whether the word is a field, which a summary sets a count after (`failed: 1`, `fails=2`); a
/// count of zero after it is left to [`says_none`].
fn after_a_field(after: &str) -> bool {
    after.starts_with(':') || after.starts_with('=')
}

/// Whether a nonzero count stands before the word, as in `1 failed`, `Tests: 1 failed`,
/// `2 tests failing` or `1 example, 1 failure`.
fn after_a_count(before: &str) -> bool {
    let number = |token: &str| {
        let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        (!token.is_empty() && token.bytes().all(|b| b.is_ascii_digit())).then(|| token.bytes().any(|b| b != b'0'))
    };
    let mut tokens = before.split_whitespace().rev();
    let Some(last) = tokens.next() else { return false };
    if let Some(nonzero) = number(last) {
        return nonzero;
    }
    let unit = last.trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase();
    let measured =
        ["test", "tests", "example", "examples", "file", "files", "case", "cases", "spec", "specs", "suite", "suites"];
    measured.contains(&unit.as_str()) && tokens.next().and_then(number) == Some(true)
}

/// Whether the word is `.NET`'s `Failed` at the start of a line, before a test's name
/// (`Failed TestX [12 ms]`); a lower-case word after it is prose (`Failed to compile`).
fn is_dotnet_failed_test(before: &str, after: &str) -> bool {
    if !before.is_empty() || !after.starts_with(|c: char| c.is_whitespace()) {
        return false;
    }
    after
        .split_whitespace()
        .next()
        .and_then(|name| name.chars().next())
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether the word matched in `line` is a count of zero after it (`FAILED: 0`) or follows one of
/// the words that say there are none (`0`, `no`, `without`, `zero`): `no failures`.
fn says_none(before: &str, after: &str) -> bool {
    let count: String = after.trim_start_matches([':', '=', ' ']).chars().take_while(char::is_ascii_digit).collect();
    let zero_after = !count.is_empty() && count.chars().all(|c| c == '0');
    let zero_before = before.split_whitespace().next_back().is_some_and(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        word == "0" || ["no", "without", "zero"].iter().any(|none| word.eq_ignore_ascii_case(none))
    });
    zero_after || zero_before
}

/// Whether `line` has `word` standing alone, and not as a count of zero (`FAILED: 0`, `0 failed`,
/// `no failures`).
fn has_word(line: &str, word: &str) -> bool {
    line.match_indices(word).any(|(at, _)| {
        let before = line.get(..at).unwrap_or_default();
        let after = line.get(at + word.len()..).unwrap_or_default();
        !before.ends_with(in_word) && !after.starts_with(in_word) && !says_none(before, after)
    })
}

/// Whether `line` has `error:` after a word, as `ValueError:` or `my_error:` does, and not as a
/// count of zero (`error: 0`).
fn has_error_colon(line: &str) -> bool {
    line.match_indices("error:").any(|(at, _)| {
        let before = line.get(..at).unwrap_or_default();
        let after = line.get(at + "error:".len()..).unwrap_or_default();
        !says_none(before, after)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_errors_and_passes_are_told_apart() {
        for line in
            ["FAIL: tests/test_a.py (exit 1)", "  FAILED (failures=1)", "not ok 3 - x", "Traceback (most recent):"]
        {
            assert_eq!(names_failure(line), Some(Names::Failure), "{line}");
            assert!(!is_passing_line(line), "{line}");
        }
        assert_eq!(names_failure("error: no such file"), Some(Names::Error));
        for line in ["PASS: tests/test_a.py", "ok 3 - x", "test a ... ok", "\u{2713} works"] {
            assert!(is_passing_line(line) && names_failure(line).is_none(), "{line}");
        }
        assert_eq!(names_failure("passed: 12, FAILED: 0"), None);
    }

    #[test]
    fn runner_words_are_told_in_any_case_and_panics_are_failures() {
        for line in [
            "Failed TestX [12 ms]",
            "Failed! - Failed: 1, Passed: 0",
            "Tests: 1 failed, 1 total",
            "Tests  2 failed | 10 passed (12)",
            "1 failed, 2 passed",
            "1 example, 1 failure",
            "SUMMARY: 3 failures",
            "panic: test timed out after 10m0s",
            "panic: runtime error: index out of range",
        ] {
            assert_eq!(names_failure(line), Some(Names::Failure), "{line}");
        }
        for line in ["error: no such file", "Error: bad input", "ERROR: latest version unavailable"] {
            assert_eq!(names_failure(line), Some(Names::Error), "{line}");
        }
    }

    #[test]
    fn counts_of_zero_name_no_failure() {
        for line in [
            "0 failed",
            "0 failures",
            "0 error",
            "0 errors",
            "FAILED: 0",
            "passed: 12, FAILED: 0",
            "Passed!  - Failed:     0, Passed:     5",
            "1 example, 0 failures",
            "error: 0",
            "error:0",
            "errors: 0",
            "errors=0",
            "failing: 0",
            "fails: 0",
            "no failures",
            "no failure",
            "no errors",
            "no error",
            "without failures",
            "without errors",
            "zero failures",
            "zero errors",
            "no fails",
            "no failing tests",
            "(no failures)",
        ] {
            assert_eq!(names_failure(line), None, "{line}");
        }
    }

    #[test]
    fn plural_errors_are_named_errors() {
        for line in [
            "Found 3 errors",
            "errors: 1",
            "errors=1",
            "3 errors found",
            "errors: 12, warnings: 0",
            "ValueError: bad input",
            "my_error: bad input",
        ] {
            assert_eq!(names_failure(line), Some(Names::Error), "{line}");
        }
    }

    #[test]
    fn fails_and_failing_are_failures_but_not_a_runners_word() {
        for line in [
            "1 failed",
            "Tests: 1 failed, 1 total",
            "Tests  2 failed | 10 passed (12)",
            "1 failed, 2 passed",
            "=== 1 failed, 2 passed in 0.12s ===",
            "1 example, 1 failure",
            "SUMMARY: 3 failures",
            "2 tests failing",
            "failing: 1",
            "failed: expected 404, got 200",
            "fails=2",
            "Failed TestX [12 ms]",
            "Failed! - Failed: 1, Passed: 0",
        ] {
            assert_eq!(names_failure(line), Some(Names::Failure), "{line}");
            assert!(!is_the_runners_word(line), "{line}");
        }
        for line in [
            "0 failing",
            "0 fails",
            "fails: 0",
            "failing: 0",
            "0 failed",
            "0 tests failed",
            "1 example, 0 failures",
            "Passed!  - Failed:     0, Passed:     5",
        ] {
            assert_eq!(names_failure(line), None, "{line}");
        }
    }

    #[test]
    fn a_word_of_failure_in_prose_names_none() {
        for line in [
            "The check `Unit` failed on main merged with your branch (exit code 1):",
            "The project's done-test failed on main merged with T-1: 2 != 1",
            "request failed",
            "failed to connect",
            "Failed to compile",
            "connect failed",
            "the update failed and will retry",
            "test_foo fails",
            "the build failing here",
            "a failed attempt",
        ] {
            assert_eq!(names_failure(line), None, "{line}");
            assert!(!is_the_runners_word(line), "{line}");
        }
        for line in ["FAIL: tests/test_a.py (exit 1)", "FAILED tests/test_a.py::test_x", "test a ... FAILED"] {
            assert_eq!(names_failure(line), Some(Names::Failure), "{line}");
        }
        assert_eq!(names_failure("error: failing check"), Some(Names::Error), "the error names it, not `failing`");
    }

    #[test]
    fn the_word_of_a_runner_is_told_from_what_a_test_printed() {
        for line in [
            "FAIL: tests/a.py",
            "--- FAIL: TestX (0.00s)",
            "= FAILURES =",
            "not ok 3 - x",
            "ERROR: test_a (t.A)",
            "ERROR: setUpClass (tests.test_a.C)",
            "ERROR: tests/test_a.py",
            "ERROR: TestCase is broken",
        ] {
            assert!(is_the_runners_word(line), "{line}");
        }
        for line in [
            "Traceback (most recent call last):",
            "AssertionError: 1 != 2",
            "ERROR: no route",
            "ERROR: latest version unavailable",
            "ERROR: contest entry missing",
            "ERROR: greatest hits unavailable",
            "ERROR: attest is missing",
            "FAILED: 0",
            "request failed",
            "Failed TestX [12 ms]",
            "panic: test timed out",
        ] {
            assert!(!is_the_runners_word(line), "{line}");
        }
    }

    #[test]
    fn test_names_need_a_boundary_after_error() {
        for line in ["ERROR: latest version unavailable", "ERROR: contest entry missing"] {
            assert_eq!(names_failure(line), Some(Names::Error), "{line}");
            assert!(!is_the_runners_word(line), "{line}");
        }
        assert_eq!(names_failure("failed to connect"), None, "prose names no failure");
        assert!(!is_the_runners_word("failed to connect"), "prose is no runner's word");
    }
}
