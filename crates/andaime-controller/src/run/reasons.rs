//! Several reasons why work is not finished yet, told in one answer.
//!
//! An agent that hears only the first of them sees to it, calls `finish` again and hears the next. Measured over a
//! day in four projects, that happened 68 times, and each such round took more than an hour: a model's answers are
//! what there is least of.

use std::fmt::Write as _;

/// How the answer for a single reason begins. In a list of them it is said once.
const BEGINS: [&str; 3] = ["Error: the task is not finished: ", "Error: the task is not finished. ", "Error: "];

/// The answer for all of `reasons`, each written as the answer for that one alone.
pub(super) fn together(reasons: &[String]) -> String {
    if let [only] = reasons {
        return only.clone();
    }
    let mut told = format!(
        "Error: the task is not finished, for {} reasons. See to all of them before you call `finish` again.",
        reasons.len()
    );
    for (n, reason) in (1..).zip(reasons) {
        let _ = write!(told, "\n\n{n}. {}", without_its_beginning(reason));
    }
    told
}

fn without_its_beginning(reason: &str) -> String {
    let rest = BEGINS.iter().find_map(|begins| reason.strip_prefix(begins)).unwrap_or(reason);
    let mut letters = rest.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

#[cfg(test)]
#[path = "reasons_tests.rs"]
mod tests;
