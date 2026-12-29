//! Two runs of a test are told to be the same, or not.

use super::*;
use crate::run::gate::chance::testkit::names;

#[test]
fn the_same_test_has_the_same_name_in_two_runs() {
    let a = "PASS: tests/test_a.py\nFAIL: tests/test_panel.py (exit 1)\n  FAIL: test_render (tests.test_panel.Panel)\n  \
             Traceback (most recent call last):\n  AssertionError: 1 != 0 : the build took 31.2 s\n  FAILED (failures=1)";
    let b = "FAIL: tests/test_panel.py (exit 5)\n  FAIL: test_render (tests.test_panel.Panel)\n  FAILED (failures=2)";
    assert_eq!(names(a), names(b));
    assert_eq!(names(a), ["FAIL: test_render (tests.test_panel.Panel)", "FAIL: tests/test_panel.py (exit #)"]);
    // As pytest, cargo and TAP write it.
    assert_eq!(
        names("FAILED tests/test_x.py::test_y - assert 5 == 6"),
        names("FAILED tests/test_x.py::test_y - assert 7 == 6")
    );
    assert_eq!(
        names("test shop::adds_up ... FAILED\ntest result: FAILED. 3 passed; 1 failed; 0 ignored"),
        ["test shop::adds_up ... FAILED"]
    );
    assert_eq!(names("ok 2 - opens\nnot ok 3 - closes the menu"), ["not ok # - closes the menu"]);
}

#[test]
fn what_says_no_test_is_no_name() {
    assert!(names("FAILED (failures=1)\nTraceback (most recent call last):").is_empty());
    assert!(names("everything is fine").is_empty());
    // Without a test's name, what the compiler said stands in for it.
    assert_eq!(names("error[E0308]: mismatched types\n[exit code: 101]"), ["error[E#]: mismatched types"]);
}

#[test]
fn a_file_and_what_failed_in_it_is_one_test() {
    let whole = |output: &str| whole_tests(&ToolOutput::ok(output)).into_iter().collect::<Vec<_>>();
    assert_eq!(
        whole(
            "PASS: tests/test_apple.py\nFAIL: tests/test_bill.py (exit 1)\n  FAIL: test_x (tests.test_bill.Bill)\n  FAILED \
             (failures=1)\nFAIL: tests/test_card.py (timeout after 90s)\nok\n    FAIL: tests/test_door.py (exit 1)"
        ),
        [
            "FAIL: tests/test_bill.py (exit #)",
            "FAIL: tests/test_card.py (timeout after #s)",
            "FAIL: tests/test_door.py (exit #)"
        ]
    );
    assert_eq!(whole("FAIL: test_total (tests.test_bill.Bill)\nFAILED (failures=1)").len(), 1, "a count is no test");
    assert!(whole("FAIL: tests/test_bill.py\nFAIL: tests/test_7.py").is_empty(), "which one is that?");
    // Seen live: a check of 21 minutes prints 266 KB, and what failed was never found in the 64 kept of it.
    let long = |failing: usize| {
        let lines = (0..9_000).map(|i| match i {
            i if i >= 3_000 && i < 3_000 + failing => {
                format!("FAIL: tests/test_bill{}.py\n", "a".repeat(i - 2_999))
            }
            _ => format!("PASS: tests/test_{i}.py\n"),
        });
        let kept = andaime_tools::shortened(&lines.collect::<String>(), 0, 64 * 1024, "").unwrap();
        whole_tests(&ToolOutput { truncated: true, ..ToolOutput::ok(kept) }).len()
    };
    assert_eq!((long(0), long(3), long(400)), (0, 3, 0), "of too many, some are missing");
    assert!(whole("error[E0308]: mismatched types\n[exit code: 101]").is_empty(), "a build that fails is no test");
}
