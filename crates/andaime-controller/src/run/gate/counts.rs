//! Test counts from a check's output: the summary lines of cargo test, cargo nextest, pytest,
//! unittest, jest, vitest and go test. Output with none of them has no counts.

use andaime_store::TestCounts;

/// The passed and failed tests the output reports, summed over every summary line found
/// (cargo test prints one per test binary, unittest prints `Ran N tests` with a result line).
/// `None` when no runner's summary is in it.
#[must_use]
pub fn parse(output: &str) -> Option<TestCounts> {
    each(output).into_iter().reduce(|sum, found| TestCounts {
        passed: sum.passed.saturating_add(found.passed),
        failed: sum.failed.saturating_add(found.failed),
    })
}

/// The counts of every summary line, as they stand.
#[must_use]
pub fn each(output: &str) -> Vec<TestCounts> {
    let mut all = Vec::new();
    let mut unittest_ran: Option<u32> = None;
    for raw in output.lines() {
        let line = strip_ansi(raw);
        let t = line.trim();
        // unittest: a `Ran N tests in 0.01s` line followed by `OK`/`OK (skipped=…)` or
        // `FAILED (failures=…, errors=…)`. `Ran N` includes skipped tests, so a skipped-only run
        // has passed == 0 and is rejected as "ran no test" by the done-test judge.
        if let Some(ran) = unittest_ran_line(t) {
            unittest_ran = Some(ran);
            continue;
        }
        if t.is_empty() {
            continue;
        }
        if let Some(ran) = unittest_ran.take()
            && let Some(found) = unittest_result_line(t, ran)
        {
            all.push(found);
            continue;
        }
        all.extend(summary(&line));
    }
    all
}

/// `Ran 3 tests in 0.01s` / `Ran 1 test in 0.001s` -> the number of tests.
fn unittest_ran_line(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("Ran ")?;
    let (n, tail) = rest.split_once(' ')?;
    if !(tail == "test" || tail.starts_with("test ") || tail.starts_with("tests ")) {
        return None;
    }
    if !tail.contains(" in ") {
        return None;
    }
    n.parse::<u32>().ok()
}

/// The unittest result line following `Ran N tests`: `OK`, `OK (skipped=2)`,
/// `FAILED (failures=1, errors=2, skipped=1)`.
fn unittest_result_line(line: &str, ran: u32) -> Option<TestCounts> {
    let detail = if line == "OK" || line.starts_with("OK (") || line.starts_with("OK\t") {
        line.strip_prefix("OK").unwrap_or_default()
    } else if line.starts_with("FAILED") {
        line.strip_prefix("FAILED").unwrap_or_default()
    } else {
        return None;
    };
    let mut failures = 0u32;
    let mut errors = 0u32;
    let mut skipped = 0u32;
    for part in detail.trim_matches(|c: char| c == '(' || c == ')' || c == ' ').split(',') {
        let Some((key, value)) = part.trim().split_once('=') else { continue };
        let Ok(n) = value.trim().parse::<u32>() else { continue };
        match key.trim() {
            "failures" => failures = n,
            "errors" => errors = n,
            "skipped" => skipped = n,
            _ => {}
        }
    }
    let failed = failures.saturating_add(errors);
    let passed = ran.saturating_sub(failed).saturating_sub(skipped);
    Some(TestCounts { passed, failed })
}

/// The counts of one line, if it is a summary line of a runner Andaime knows.
fn summary(line: &str) -> Option<TestCounts> {
    // go test: one line per top-level test (subtests are indented).
    if line.starts_with("--- PASS:") {
        return Some(TestCounts { passed: 1, failed: 0 });
    }
    if line.starts_with("--- FAIL:") {
        return Some(TestCounts { passed: 0, failed: 1 });
    }
    let t = line.trim();
    // cargo test: `test result: ok. 12 passed; 0 failed; 1 ignored; …`
    if let Some(rest) = t.strip_prefix("test result:") {
        return Some(pairs(rest));
    }
    // cargo nextest: `Summary [   1.2s] 10 tests run: 8 passed, 2 failed, 1 skipped`
    if t.starts_with("Summary [")
        && let Some((_, rest)) = t.split_once("tests run:")
    {
        return Some(pairs(rest));
    }
    // jest: `Tests:       1 failed, 4 passed, 5 total`
    if let Some(rest) = t.strip_prefix("Tests:") {
        return Some(pairs(rest));
    }
    // vitest: `Tests  2 failed | 10 passed (12)` (not `Test Files  …`)
    if let Some(rest) = t.strip_prefix("Tests ") {
        let c = pairs(rest);
        return (c != TestCounts::default() || rest.contains(" passed") || rest.contains(" failed")).then_some(c);
    }
    pytest(t)
}

/// pytest: `===== 5 passed, 2 failed, 1 error in 0.12s =====`; `-q` drops the `=`.
fn pytest(line: &str) -> Option<TestCounts> {
    let core = line.trim_matches(|c| c == '=' || c == ' ');
    let (items, time) = core.rsplit_once(" in ")?;
    let secs = time.split_whitespace().next()?.strip_suffix('s')?;
    secs.parse::<f64>().ok()?;
    let mut any = false;
    for item in items.split(", ") {
        let mut words = item.split_whitespace();
        let (Some(n), Some(_word), None) = (words.next(), words.next(), words.next()) else { return None };
        n.parse::<u32>().ok()?;
        any = true;
    }
    any.then(|| pairs(items))
}

/// Sums every `<number> <word>` pair: `passed` counts as passed; `failed`, `error(s)` and
/// `timed out` count as failed. Other words (skipped, ignored, total) are left out.
fn pairs(text: &str) -> TestCounts {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut c = TestCounts::default();
    for pair in words.windows(2) {
        let [n, word] = pair else { continue };
        let Ok(n) = n.parse::<u32>() else { continue };
        match word.trim_matches(|ch: char| !ch.is_ascii_alphabetic()) {
            "passed" => c.passed = c.passed.saturating_add(n),
            "failed" | "error" | "errors" | "timed" => c.failed = c.failed.saturating_add(n),
            _ => {}
        }
    }
    c
}

/// `line` without ANSI color sequences (`ESC [ … letter`).
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(passed: u32, failed: u32) -> Option<TestCounts> {
        Some(TestCounts { passed, failed })
    }

    #[test]
    fn cargo_test_sums_every_binary() {
        let out = "running 3 tests\ntest a ... ok\n\ntest result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; \
                   0 filtered out; finished in 0.01s\n\n   Doc-tests x\ntest result: FAILED. 3 passed; 2 failed; 0 \
                   ignored; 0 measured; 0 filtered out; finished in 0.20s\n";
        assert_eq!(parse(out), counts(15, 2));
    }

    #[test]
    fn cargo_nextest() {
        let out = "    Starting 13 tests across 2 binaries\n        PASS [   0.01s] a::b\n────────────\n     \
                   Summary [   1.769s] 13 tests run: 10 passed (1 slow), 2 failed, 1 timed out, 39 skipped\n";
        assert_eq!(parse(out), counts(10, 3));
        assert_eq!(parse("     Summary [   0.5s] 3 tests run: 3 passed, 0 skipped"), counts(3, 0));
    }

    #[test]
    fn pytest_with_and_without_rules() {
        let out = "collected 9 items\n\ntest_a.py ..F.\n=========== short test summary info ===========\nFAILED \
                   test_a.py::test_x - assert 1 == 2\n===== 5 passed, 2 failed, 1 error, 1 skipped in 0.12s =====\n";
        assert_eq!(parse(out), counts(5, 3));
        assert_eq!(parse("3 passed, 1 warning in 2.50s (0:00:02)"), counts(3, 0));
        assert_eq!(parse("========== 1 failed in 0.01s =========="), counts(0, 1));
        assert_eq!(parse("no tests ran in 0.01s"), None);
    }

    #[test]
    fn unittest_counts_ran_pass_fail_error_and_skipped() {
        let ok = "----------------------------------------------------------------------\nRan 2 tests in 0.001s\n\n\
                  OK (skipped=1)\n";
        assert_eq!(parse(ok), counts(1, 0), "skipped tests count in Ran but not as passed");
        assert_eq!(parse("Ran 5 tests in 0.012s\n\nOK\n"), counts(5, 0));
        assert_eq!(parse("Ran 5 tests in 0.012s\n\nFAILED (failures=2, errors=1, skipped=1)\n"), counts(1, 3));
        assert_eq!(parse("Ran 1 test in 0.001s\n\nOK (skipped=1)\n"), counts(0, 0));
        assert_eq!(parse("Ran 0 tests in 0.000s\n\nOK\n"), counts(0, 0));
        assert_eq!(
            parse("Ran 2 tests in 0.001s\n\nOK\n...\nRan 3 tests in 0.002s\n\nOK\n"),
            counts(5, 0),
            "two unittest runs in one command sum"
        );
        assert_eq!(parse("Ran 3 tests in 0.001s\n"), None, "a Ran line without a result has no verdict");
    }

    #[test]
    fn jest_and_vitest() {
        let jest = "Test Suites: 1 failed, 2 passed, 3 total\nTests:       1 failed, 1 skipped, 4 passed, 6 total\n\
                    Snapshots:   0 total\nTime:        1.2 s\n";
        assert_eq!(parse(jest), counts(4, 1));
        let vitest =
            " Test Files  1 failed | 3 passed (4)\n      Tests  2 failed | 10 passed (12)\n   Start at  12:00:00\n";
        assert_eq!(parse(vitest), counts(10, 2));
        assert_eq!(
            parse("\u{1b}[2m      Tests \u{1b}[22m \u{1b}[1m\u{1b}[32m12 passed\u{1b}[39m\u{1b}[22m (12)"),
            counts(12, 0)
        );
    }

    #[test]
    fn go_test_counts_top_level_tests() {
        let out = "=== RUN   TestA\n--- PASS: TestA (0.00s)\n=== RUN   TestB\n    --- FAIL: TestB/sub (0.00s)\n--- FAIL: \
                   TestB (0.00s)\n--- PASS: TestC (0.01s)\nFAIL\nFAIL\texample.com/x\t0.012s\n";
        assert_eq!(parse(out), counts(2, 1));
    }

    #[test]
    fn output_without_a_summary_has_no_counts() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("Compiling x\nFinished in 3s\nall good, 3 files checked\n"), None);
        assert_eq!(parse("ok  \texample.com/x\t0.01s\n"), None);
    }
}
