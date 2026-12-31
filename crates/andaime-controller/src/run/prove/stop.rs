//! Where a run of a proof stopped, in words that stay the same from run to run.
//!
//! Steps are large: a form that is refused, then takes the password and then asks for a code is one
//! step that does not work, three times. Work that moves the stop got further, and is not taken for
//! work that changed nothing.

use super::script::too_slow;
use andaime_store::{NewProofRun, ProofResult, ProofRunRow};
use std::collections::HashSet;

/// Where `run` stopped: the steps before it and what it found.
fn stop(run: &NewProofRun) -> String {
    format!("{}{}", run.green, words(run))
}

/// What `run` found, without what is new in every run.
pub(super) fn words(run: &NewProofRun) -> String {
    said(&run.detail)
}

/// So many words in a row are a sentence that two tests did not come upon by chance.
const SENTENCE: usize = 8;
/// Of what a test found so many words are looked at.
const MOST_WORDS: usize = 200;

/// Whether what the two found has a sentence in common: what the product said to both of them, mostly.
pub(super) fn share_a_sentence(one: &NewProofRun, other: &NewProofRun) -> bool {
    let words = |run: &NewProofRun| -> Vec<String> {
        let all = run.detail.split(|c: char| !c.is_alphabetic()).filter(|word| !word.is_empty());
        all.take(MOST_WORDS).map(str::to_lowercase).collect()
    };
    let (one, other) = (words(one), words(other));
    let theirs: HashSet<&[String]> = other.windows(SENTENCE).collect();
    one.windows(SENTENCE).any(|sentence| theirs.contains(sentence))
}

/// Whether one of `runs`, on main, stopped where a try did that found `green` steps working and then
/// `detail`.
pub(super) fn known(runs: &[ProofRunRow], green: u32, detail: &str) -> bool {
    let words = said(detail);
    runs.iter().any(|r| {
        counts(r) && r.run.green == green && r.run.result != ProofResult::Green && said(&r.run.detail) == words
    })
}

fn said(detail: &str) -> String {
    let mut place = String::new();
    let found = detail.split(". ").next().unwrap_or_default();
    for word in untyped(found).split(|c: char| !c.is_alphanumeric()) {
        // Of numbers only the answers' own count: 401 and 500 are two places, server 7 and 8 one.
        let answer = word.len() == 3 && word.bytes().all(|b| b.is_ascii_digit());
        if answer || (!word.is_empty() && word.chars().all(char::is_alphabetic)) {
            place.push(' ');
            place.push_str(&word.to_lowercase());
        }
    }
    place
}

/// `text` without what was typed into fields: `with 'Email': 'ana@example.com'` keeps the field.
fn untyped(text: &str) -> String {
    let mut parts = text.split("': '");
    let mut kept = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        kept.push(' ');
        kept.push_str(part.split_once('\'').map_or("", |(_, rest)| rest));
    }
    kept
}

/// Whether both runs stopped at one place.
pub(super) fn same_place(a: &NewProofRun, b: &NewProofRun) -> bool {
    stop(a) == stop(b)
}

/// Whether `run` says something about the product: not a test that failed by itself, and not a build that did
/// not end in its time.
pub(super) fn counts(run: &ProofRunRow) -> bool {
    run.run.result != ProofResult::Broken && !too_slow(&run.run)
}

/// How many of `runs` there are since one last stopped where none before it had, that one with them.
pub(super) fn at_one_place(runs: &[ProofRunRow]) -> usize {
    let mut seen = HashSet::new();
    runs.iter().filter(|r| counts(r)).fold(0, |here, r| if seen.insert(stop(&r.run)) { 1 } else { here + 1 })
}

/// How often `runs`, on main, stopped at a place of their own after the first one, with at least
/// `green` steps working: so often something got further.
pub(super) fn moves(runs: &[ProofRunRow], green: u32) -> usize {
    let runs = runs.iter().filter(|r| counts(r) && r.run.green >= green);
    runs.map(|r| stop(&r.run)).collect::<HashSet<_>>().len().saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(green: u32, result: ProofResult, detail: &str) -> ProofRunRow {
        ProofRunRow {
            id: 1,
            at: 1,
            run: NewProofRun {
                project: "p".into(),
                outcome: "A".into(),
                proof: 1,
                recipe: 1,
                commit: "c".into(),
                worker: "w".into(),
                task: None,
                result,
                green,
                detail: detail.into(),
                log: String::new(),
                began: 0,
                ms: 1,
            },
        }
    }

    fn wrong(detail: &str) -> ProofRunRow {
        ran(0, ProofResult::Wrong, detail)
    }

    #[test]
    fn what_is_new_in_every_run_makes_no_new_place() {
        let one = "Sending the form 'Sign in' on /login with 'Email': 'ana@example.com', 'Password': 'horse': /api/login \
                   answered 401; it says 'Invalid'.";
        let other = one.replace("ana@example.com", "bob@example.org").replace("horse", "x81f");
        assert_eq!(at_one_place(&[wrong(one), wrong(&other)]), 2);
        assert_eq!(at_one_place(&[wrong(one), wrong(&one.replace("401", "500"))]), 1);
        assert_eq!(at_one_place(&[wrong("Opening /servers/17: refused"), wrong("Opening /servers/9: refused")]), 2);
        let page = "Server page missing 'Network'. Controls: buttons ";
        assert_eq!(at_one_place(&[wrong(&format!("{page}'Stop'")), wrong(&format!("{page}'Stop', 'Start'"))]), 2);
    }

    #[test]
    fn a_place_seen_before_is_no_step_forward() {
        let (a, b) = (wrong("no button"), wrong("no code"));
        let broken = ran(0, ProofResult::Broken, "the test fell over");
        let runs = [a.clone(), b.clone(), broken, a.clone(), b];
        assert_eq!((at_one_place(&runs), moves(&runs, 0)), (3, 1), "back and forth");
        assert_eq!((at_one_place(&[]), moves(&[], 0)), (0, 0));
        assert_eq!(moves(&[a.clone(), ran(1, ProofResult::Wrong, "no code"), a], 1), 0, "fewer steps than before");
    }

    #[test]
    fn a_build_that_did_not_end_in_time_says_nothing_and_costs_no_run() {
        let said = "The product could not be built: the build was not done after 600 s.";
        let timed_out = ran(0, ProofResult::TimedOut, said);
        let legacy = ran(0, ProofResult::NotStarted, said);
        let wrong = wrong("no button");
        for run in [&timed_out, &legacy] {
            assert!(!counts(run), "a build timeout says nothing of the product");
            assert!(!known(std::slice::from_ref(run), 0, said));
        }
        assert_eq!(at_one_place(&[wrong.clone(), timed_out.clone(), legacy.clone()]), 1);
        let runs = [wrong.clone(), timed_out.clone(), legacy];
        assert_eq!((super::super::tool::left(&runs), super::super::tool::left(&[wrong])), (5, 5), "no run is used");
    }
}
