//! An agent hears what may not be its own fault.

use super::*;
use crate::run::gate::chance::failed::tests_named;

#[test]
fn an_agent_hears_what_may_not_be_its_own() {
    let name = "FAIL: tests/test_panel.py (exit #)".to_owned();
    let elsewhere = BTreeMap::from([(name.clone(), BTreeSet::from(["T-7".to_owned(), "T-9".to_owned()]))]);
    let note = shared_note(&BTreeSet::from([&name]), &elsewhere);
    assert!(note.contains("may not be yours") && note.contains("(T-7, T-9)"), "{note}");
    assert!(shared_note(&BTreeSet::new(), &elsewhere).is_empty());
    // Its own failure, wherever it stands, with what it said and nothing of the others'.
    let output = "FAIL: tests/test_panel.py (exit 1)\n  AssertionError: the build took 200 s\nPASS: tests/test_a.py\n\
                  FAIL: tests/research (exit 1)\n  F..\n  FAIL: test_words (test_spec.Words)\n  \
                  AssertionError: 'by request' not found in SPEC.md\nFAIL: tests/test_panel.py (exit 1)\n  \
                  again\nFAIL: tests/research (exit 1)";
    let own: BTreeSet<String> = tests_named(output).into_iter().filter(|n| *n != name).collect();
    let note = own_note(output, &own.iter().collect());
    assert!(note.contains("\n  AssertionError: 'by request' not found in SPEC.md"), "{note}");
    assert!(!note.contains("test_panel") && !note.contains("again"), "{note}");
    assert_eq!(note.matches("FAIL: tests/research").count(), 1, "{note}");
    let first = BTreeSet::from([name.clone()]);
    assert!(twice_note(&first, &first, 2).contains("failed both times: this is no accident"));
    assert!(twice_note(&first, &first, 3).contains("three times on the same files and failed each time"));
    let more = BTreeSet::from([name, "FAIL: other".to_owned()]);
    assert!(twice_note(&first, &more, 2).contains("- FAIL: other"));
    // What passed the second time is not among what the change has to answer for.
    let note = twice_note(&more, &first, 2);
    let (_, both) = note.split_once(TWICE).unwrap();
    assert!(first.iter().all(|name| both.contains(name)) && !both.contains("FAIL: other"), "{note}");
}
