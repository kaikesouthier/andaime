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
/// shells share. A count of zero (`FAILED: 0`) names none.
#[must_use]
pub fn names_failure(line: &str) -> Option<Names> {
    let t = line.trim_start();
    let lower = t.to_ascii_lowercase();
    if says_failed(t)
        || t.starts_with("Traceback")
        || t.contains("panicked at")
        || t.contains("AssertionError")
        || t.contains("SyntaxError")
        || lower.contains("syntax error")
    {
        return Some(Names::Failure);
    }
    if has_word(t, "ERROR") || lower.contains("error:") || lower.contains("error[") || lower.starts_with("fatal:") {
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
    says_failed(t) || (t.starts_with("ERROR") && has_word(t, "ERROR") && t.to_ascii_lowercase().contains("test"))
}

/// Whether a line without spaces before it says in a runner's words that something failed.
fn says_failed(t: &str) -> bool {
    ["FAIL", "FAILED", "FAILURE", "FAILURES"].iter().any(|w| has_word(t, w))
        || t.starts_with("not ok")
        || t.starts_with(['✗', '✘', '✕'])
}

/// Whether `line` has `word` standing alone, and not as a count of zero.
fn has_word(line: &str, word: &str) -> bool {
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices(word).any(|(at, _)| {
        let before = line.get(..at).unwrap_or_default();
        let after = line.get(at + word.len()..).unwrap_or_default();
        if before.ends_with(in_word) || after.starts_with(in_word) {
            return false;
        }
        let count: String =
            after.trim_start_matches([':', '=', ' ']).chars().take_while(char::is_ascii_digit).collect();
        let zero_after = !count.is_empty() && count.chars().all(|c| c == '0');
        let zero_before = before.split_whitespace().next_back() == Some("0");
        !(zero_after || zero_before)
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
    fn the_word_of_a_runner_is_told_from_what_a_test_printed() {
        for line in
            ["FAIL: tests/a.py", "--- FAIL: TestX (0.00s)", "= FAILURES =", "not ok 3 - x", "ERROR: test_a (t.A)"]
        {
            assert!(is_the_runners_word(line), "{line}");
        }
        for line in ["Traceback (most recent call last):", "AssertionError: 1 != 2", "ERROR: no route", "FAILED: 0"] {
            assert!(!is_the_runners_word(line), "{line}");
        }
    }
}
