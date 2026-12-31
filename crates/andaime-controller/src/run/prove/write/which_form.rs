//! Tests that look for one of several like forms and then let the robot press the first of them.
//!
//! Seen live: a test found the "Remove" of the mod it had installed and called `press(page, "remove")`, which pressed the
//! one above it. The product did what it was asked, and its builder could not say more than that the test must be wrong.
//! The same slip had stood in the test of another project.

use crate::run::prove::draft::TEST;
use std::collections::BTreeMap;

/// How a test looks through the forms of a page by itself.
const LOOKS: &str = "html.forms";
/// How it says which one is meant: to the robot, or by leaving only that one on the page.
const SAYS: [&str; 3] = ["of=", ".html.forms =", ".html.forms[:]"];

/// What the writer of `files` is told where a test chooses among forms and never says which.
pub(super) fn told(files: &BTreeMap<String, String>) -> String {
    let chooses = |text: &str| text.contains(LOOKS) && !SAYS.iter().any(|says| text.contains(says));
    let tests = files.iter().filter(|(name, text)| name.starts_with(TEST) && name.ends_with(".py") && chooses(text));
    let found: Vec<String> = tests.map(|(name, _)| format!("`{name}`")).collect();
    if found.is_empty() {
        return String::new();
    }
    format!(
        "\n\nNote: {} looks through `page.html.forms`. `send` and `press` do not know which one it found: they take the first \
         that fits. Where a page may have the same button more than once, such as in each row of a list, say which is \
         meant: `of=form`, or `of=` an id that stands in it.",
        found.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_that_chooses_a_form_is_told_to_say_which() {
        let told = |name: &str, text: &str| told(&BTreeMap::from([(name.to_owned(), text.to_owned())]));
        let looks = "form = find(page.html.forms, 'remove')\nana.press(page, 'remove'";
        assert!(told("test/mods.py", &format!("{looks})")).starts_with("\n\nNote: `test/mods.py` looks through"));
        assert_eq!(told("test/mods.py", &format!("{looks}, of=form)")), "");
        assert_eq!(told("test/mods.py", "page.html.forms[:] = [form]\nana.press(page, 'remove')"), "");
        assert_eq!(told("test/mods.py", "ana.press(page, 'remove')"), "");
        assert_eq!(told("pretend/shop.py", &format!("{looks})")), "", "that is no test");
    }
}
