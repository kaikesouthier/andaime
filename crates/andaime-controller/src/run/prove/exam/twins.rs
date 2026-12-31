//! Faults that a test notices in the same words.
//!
//! Seen live: a step wanted 1,000 pages in 10 seconds and under 150 MB. Both of its faults were said to be slow "or" to take
//! too much memory, both were slow, and the test said the same of both. Its look at the memory saw nothing at all, in
//! any product, and counted. Of 575 tests 63 had such faults. Many of these are right, for one look can notice two
//! faults, so it holds nothing up: whoever reads the test is told where to look.

use super::super::Fault;
use std::collections::BTreeMap;

/// What was said, without what differs from run to run: numbers, and what stands in quotes.
fn gist(said: &str) -> String {
    let mut gist = String::new();
    let mut quote = None;
    let mut last = ' ';
    for c in said.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => {}
            // An apostrophe within a word opens nothing.
            None if matches!(c, '\'' | '"' | '`') && !last.is_alphanumeric() => {
                quote = Some(c);
                gist.push('#');
            }
            None if c.is_ascii_digit() => {
                if !gist.ends_with('#') {
                    gist.push('#');
                }
            }
            None if matches!(c, '.' | ',' | ':') && gist.ends_with('#') => {}
            None => gist.push(c),
        }
        last = c;
    }
    gist
}

/// A line for each step that notices several of its faults in the same words. `noticed`: each fault, and what was said.
pub(super) fn told(noticed: &[(&Fault, String)]) -> String {
    let mut alike: BTreeMap<(u32, String), Vec<&str>> = BTreeMap::new();
    for (fault, said) in noticed {
        alike.entry((fault.step, gist(said))).or_default().push(&fault.name);
    }
    let alike = alike.into_iter().filter(|(_, names)| names.len() > 1);
    alike.map(|((step, _), names)| {
        format!(
            "- [look] step {step} notices the faults `{}` in the same words, so they show one look of the test and not {}. \
             If the step says more than that, such as a second limit, nobody has seen yet that the test notices it: that \
             needs a fault which breaks it alone.\n",
            names.join("`, `"),
            names.len()
        )
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fault(name: &str, step: u32) -> Fault {
        Fault { name: name.to_owned(), step, says: format!("it is {name}") }
    }

    #[test]
    fn faults_that_are_noticed_in_the_same_words_are_named_together() {
        let (slow, big, late, dear) = (fault("slow", 3), fault("big", 3), fault("late", 4), fault("dear", 3));
        let pages = |secs: &str, at: &str| {
            format!("1,000 pages took {secs}s; the budget is 10 seconds. It said: 'Checking {at}'")
        };
        let told = told(&[
            (&slow, pages("16.5", "http://127.0.0.1:32971")),
            (&big, pages("17", "http://127.0.0.1:4")),
            (&late, pages("16.5", "http://127.0.0.1:32971")),
            (&dear, "The peak was 240 MB; the budget is 150 MB.".to_owned()),
        ]);
        assert_eq!(told.lines().count(), 1, "{told}");
        assert!(told.starts_with("- [look] step 3 notices the faults `slow`, `big` in the same words"), "{told}");
    }

    #[test]
    fn what_is_said_differently_is_no_twin() {
        assert_ne!(gist("Ana's note isn't there"), gist("Ana's note is there twice"));
        assert_eq!(gist("Found 3 of \"a\", waited 1.5 s"), gist("Found 12 of \"b c\", waited 20 s"));
    }
}
