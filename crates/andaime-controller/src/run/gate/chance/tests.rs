//! Tests that take turns in failing are nobody's fault.

use super::*;

#[test]
fn tests_that_fail_in_turns_are_told_from_one_that_fails_each_time() {
    let set = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<BTreeSet<_>>();
    assert!(in_turns(&set(&["FAIL: a"]), &set(&["FAIL: b"])));
    assert!(!in_turns(&set(&["FAIL: a"]), &set(&["FAIL: a", "FAIL: b"])), "one failed each time");
    assert!(!in_turns(&set(&["FAIL: a"]), &set(&[])), "a run that names no test says nothing about them");
}
