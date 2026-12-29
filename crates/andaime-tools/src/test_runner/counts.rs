//! The counts of a run, read from what each runner prints at its end.

/// The most lines of output inspected for counts (the summary is at the end).
const SUMMARY_TAIL_LINES: usize = 20;

/// Counts parsed from a test run's output. For unittest, `total` is the `Ran N tests` line and
/// `passed` is what remains after failures, errors and skips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct TestCounts {
    pub(super) passed: u32,
    pub(super) failed: u32,
    pub(super) errors: u32,
    pub(super) skipped: u32,
    pub(super) total: u32,
}

pub(super) fn framework_hint(command: &str) -> &'static str {
    let lower = command.to_ascii_lowercase();
    if lower.contains("unittest") {
        "unittest"
    } else if lower.contains("pytest") {
        "pytest"
    } else if lower.contains("cargo") && lower.contains("test") {
        "cargo"
    } else if lower.contains("go test") {
        "go"
    } else if lower.contains("npm") || lower.contains("node") || lower.contains("jest") || lower.contains("vitest") {
        "node"
    } else {
        ""
    }
}

pub(super) fn parse_counts(output: &str, hint: &str) -> Option<TestCounts> {
    match hint {
        "unittest" => {
            if let Some(counts) = parse_unittest(output) {
                return Some(counts);
            }
        }
        "pytest" => {
            if let Some(counts) = parse_pytest(output) {
                return Some(counts);
            }
        }
        "cargo" => {
            if let Some(counts) = parse_cargo(output) {
                return Some(counts);
            }
        }
        "node" => {
            if let Some(counts) = parse_node(output) {
                return Some(counts);
            }
        }
        "go" => {
            if let Some(counts) = parse_go(output) {
                return Some(counts);
            }
        }
        _ => {}
    }
    parse_unittest(output)
        .or_else(|| parse_pytest(output))
        .or_else(|| parse_cargo(output))
        .or_else(|| parse_node(output))
        .or_else(|| parse_go(output))
}

pub(super) fn parse_unittest(output: &str) -> Option<TestCounts> {
    let mut total: Option<u32> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Ran ")
            && let Some((num, tail)) = rest.split_once(' ')
            && tail.starts_with("test")
            && let Ok(n) = num.parse::<u32>()
        {
            total = Some(n);
        }
    }
    let total = total?;
    let mut counts = TestCounts { total, ..TestCounts::default() };
    for line in output.lines() {
        let trimmed = line.trim();
        let detail = if trimmed.starts_with("FAILED") || trimmed.starts_with("OK") {
            trimmed.split_once('(').and_then(|(_, rest)| rest.rsplit_once(')')).map(|(inside, _)| inside)
        } else {
            None
        };
        let Some(detail) = detail else { continue };
        for token in detail.split(',') {
            let Some((key, value)) = token.split_once('=') else { continue };
            let Ok(value) = value.trim().parse::<u32>() else { continue };
            match key.trim() {
                "failures" => counts.failed = value,
                "errors" => counts.errors = value,
                "skipped" => counts.skipped = value,
                _ => {}
            }
        }
    }
    counts.passed =
        counts.total.saturating_sub(counts.failed).saturating_sub(counts.errors).saturating_sub(counts.skipped);
    Some(counts)
}

/// Counts in a pytest-style summary line: `1 failed, 12 passed, 2 skipped in 0.12s`.
pub(super) fn parse_pytest(output: &str) -> Option<TestCounts> {
    let tail: Vec<&str> = output.lines().rev().take(SUMMARY_TAIL_LINES).collect();
    let mut counts = TestCounts::default();
    let mut found = false;
    for line in tail {
        let cleaned: String = line.chars().map(|c| if c == ',' || c == ';' || c == ':' { ' ' } else { c }).collect();
        let tokens: Vec<&str> = cleaned.split_whitespace().collect();
        for pair in tokens.windows(2) {
            let (Some(n), Some(label)) = (pair.first(), pair.get(1)) else { continue };
            let Ok(n) = n.parse::<u32>() else { continue };
            let label = label.trim_end_matches(['.', ',']).to_ascii_lowercase();
            match label.as_str() {
                "passed" => {
                    counts.passed = counts.passed.saturating_add(n);
                    found = true;
                }
                "failed" => {
                    counts.failed = counts.failed.saturating_add(n);
                    found = true;
                }
                "error" | "errors" => {
                    counts.errors = counts.errors.saturating_add(n);
                    found = true;
                }
                "skipped" => {
                    counts.skipped = counts.skipped.saturating_add(n);
                    found = true;
                }
                "total" => {
                    counts.total = counts.total.max(n);
                    found = true;
                }
                _ => {}
            }
        }
        if line.contains("no tests ran") {
            found = true;
        }
    }
    if !found {
        return None;
    }
    counts.total = counts
        .total
        .max(counts.passed.saturating_add(counts.failed).saturating_add(counts.errors).saturating_add(counts.skipped));
    Some(counts)
}

/// `test result: ok. 12 passed; 0 failed; 2 ignored; ...` lines, summed across binaries.
pub(super) fn parse_cargo(output: &str) -> Option<TestCounts> {
    let mut counts = TestCounts::default();
    let mut found = false;
    for line in output.lines() {
        let Some((_, rest)) = line.split_once("test result:") else { continue };
        found = true;
        for part in rest.split(';') {
            let tokens: Vec<&str> = part.split_whitespace().collect();
            for pair in tokens.windows(2) {
                let (Some(n), Some(label)) = (pair.first(), pair.get(1)) else { continue };
                let Ok(n) = n.parse::<u32>() else { continue };
                match *label {
                    "passed" => counts.passed = counts.passed.saturating_add(n),
                    "failed" => counts.failed = counts.failed.saturating_add(n),
                    "ignored" => counts.skipped = counts.skipped.saturating_add(n),
                    _ => {}
                }
            }
        }
    }
    if !found {
        return None;
    }
    counts.total = counts.passed.saturating_add(counts.failed).saturating_add(counts.skipped);
    Some(counts)
}

pub(super) fn parse_node(output: &str) -> Option<TestCounts> {
    let mut tap_tests: Option<u32> = None;
    let mut tap_pass: Option<u32> = None;
    let mut tap_fail: Option<u32> = None;
    let mut tap_skipped: Option<u32> = None;
    let mut jest: Option<TestCounts> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# tests ") {
            tap_tests = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("# pass ") {
            tap_pass = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("# fail ") {
            tap_fail = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("# skipped ") {
            tap_skipped = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("Tests:") {
            let mut counts = TestCounts::default();
            let mut any = false;
            for pair in rest.split_whitespace().collect::<Vec<_>>().windows(2) {
                let (Some(n), Some(label)) = (pair.first(), pair.get(1)) else { continue };
                let Ok(n) = n.parse::<u32>() else { continue };
                match label.trim_end_matches([',', '.']).to_ascii_lowercase().as_str() {
                    "passed" => {
                        counts.passed = counts.passed.saturating_add(n);
                        any = true;
                    }
                    "failed" => {
                        counts.failed = counts.failed.saturating_add(n);
                        any = true;
                    }
                    "skipped" | "todo" => {
                        counts.skipped = counts.skipped.saturating_add(n);
                        any = true;
                    }
                    "total" => {
                        counts.total = counts.total.max(n);
                        any = true;
                    }
                    _ => {}
                }
            }
            if any {
                counts.total =
                    counts.total.max(counts.passed.saturating_add(counts.failed).saturating_add(counts.skipped));
                jest = Some(counts);
            }
        }
    }
    if let Some(tests) = tap_tests {
        let passed = tap_pass.unwrap_or_default();
        let failed = tap_fail.unwrap_or_default();
        let skipped = tap_skipped.unwrap_or_default();
        return Some(TestCounts {
            passed,
            failed,
            errors: 0,
            skipped,
            total: tests.max(passed.saturating_add(failed).saturating_add(skipped)),
        });
    }
    if tap_pass.is_some() || tap_fail.is_some() {
        let passed = tap_pass.unwrap_or_default();
        let failed = tap_fail.unwrap_or_default();
        let skipped = tap_skipped.unwrap_or_default();
        return Some(TestCounts {
            passed,
            failed,
            errors: 0,
            skipped,
            total: passed.saturating_add(failed).saturating_add(skipped),
        });
    }
    jest
}

/// Go's verbose output: one `--- PASS:`/`--- FAIL:`/`--- SKIP:` line per test.
pub(super) fn parse_go(output: &str) -> Option<TestCounts> {
    let mut counts = TestCounts::default();
    for line in output.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("--- PASS:") {
            counts.passed = counts.passed.saturating_add(1);
        } else if trimmed.starts_with("--- FAIL:") {
            counts.failed = counts.failed.saturating_add(1);
        } else if trimmed.starts_with("--- SKIP:") {
            counts.skipped = counts.skipped.saturating_add(1);
        }
    }
    counts.total = counts.passed.saturating_add(counts.failed).saturating_add(counts.skipped);
    (counts.total > 0).then_some(counts)
}

pub(super) fn counts_text(counts: &TestCounts) -> String {
    format!(
        "{} passed, {} failed, {} errors, {} skipped ({} total)",
        counts.passed, counts.failed, counts.errors, counts.skipped, counts.total
    )
}
