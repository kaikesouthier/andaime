//! Whether the test that ends a task can fail at all.

mod python;
mod segments;

pub use python::python_misplaced_block;

use super::shell::{normalize_python_tokens, shell_tokens};
use segments::analyze_shell;

/// The result of checking a task's done-test command: the safely normalized command (if any),
/// what changed, and the problems a model/owner can fix.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoneTestCheck {
    /// The command after safe normalization (for example bare `python` -> `python3`).
    pub command: String,
    /// The command before normalization, when it changed.
    pub normalized_from: Option<String>,
    /// What makes the command unusable; empty when it is actionable.
    pub problems: Vec<String>,
}

/// Checks and safely normalizes a task's `done_test` command.
///
/// General rules (no project-specific names):
/// * a build task's command must be actionable: not empty/comments, not `true`/`:`/`exit 0`/
///   `echo`/`printf`/`sleep`/no-arg program, and not a constant `python -c "sys.exit(0)"`;
/// * bare `python` program words are normalized to `python3` (recorded in
///   [`DoneTestCheck::normalized_from`]);
/// * real test runners (including `pytest`/`py.test`/`python -m pytest`) count as actionable
///   work; workers install both `unittest` and `pytest`;
/// * placeholder markers in the command or inline code are rejected.
#[must_use]
pub fn check_done_test(kind: &str, command: &str) -> DoneTestCheck {
    let raw = command.trim();
    if raw.is_empty() {
        let problems = if kind == "research" {
            Vec::new()
        } else {
            vec!["a build task needs a `done_test`, a command that passes when it is done".to_owned()]
        };
        return DoneTestCheck { command: String::new(), normalized_from: None, problems };
    }
    let toks = match shell_tokens(raw) {
        Ok(t) => t,
        Err(e) => {
            return DoneTestCheck {
                command: raw.to_owned(),
                normalized_from: None,
                problems: vec![format!("`done_test` has {e}")],
            };
        }
    };
    let (command, changed) = normalize_python_tokens(raw, &toks);
    let (_, problems) = analyze_shell(&command, 0);
    DoneTestCheck { normalized_from: if changed { Some(raw.to_owned()) } else { None }, command, problems }
}

#[cfg(test)]
#[path = "done_test_tests.rs"]
mod tests;
