//! Tests that prove nothing are refused.

use super::*;

#[test]
fn done_test_validation_normalizes_python_and_rejects_placeholders_and_empty_work() {
    let ok = check_done_test("build", "python -m unittest tests.test_a");
    assert_eq!(ok.command, "python3 -m unittest tests.test_a");
    assert_eq!(ok.normalized_from.as_deref(), Some("python -m unittest tests.test_a"));
    assert!(ok.problems.is_empty(), "{:?}", ok.problems);
    for good in [
        "python3 -m unittest discover -s tests",
        "cargo test --lib",
        "sh scripts/test.sh",
        "grep -q ok result.txt",
        "pytest tests/test_a.py",
        "python3 -m pytest tests/test_a.py",
    ] {
        let c = check_done_test("build", good);
        assert!(c.problems.is_empty(), "{good}: {:?}", c.problems);
    }
    for bad in [
        "",
        "true",
        ":",
        "exit 0",
        "echo ok",
        "printf 'ok'",
        "sleep 1",
        "test 1 -eq 1",
        "python -c \"import sys; sys.exit(0)\"",
        "python3 -c \"import unittest; assert True\"",
        "python3 -c \"import sys; sys.exit(0 if 'T-2698 reissue placeholder' else 1)\"",
        "python3 -c \"print('ok')\"",
        "python3",
        "sh -c true",
        "# nothing",
    ] {
        let c = check_done_test("build", bad);
        assert!(!c.problems.is_empty(), "{bad:?} was accepted: {c:?}");
    }
    assert!(check_done_test("research", "").problems.is_empty());
}

#[test]
fn a_done_test_python_cannot_read_is_refused_and_one_it_can_is_not() {
    for (bad, word) in [
        ("import time; time.sleep(2); try: r = get('x'); assert r finally: stop()", "try"),
        ("import a; for x in a.all(): assert x", "for"),
        ("for x in (1, 2): if x: check(x)", "if"),
        ("a = 'it; try: x'; with open(a) as f: f.read()", "with"),
    ] {
        assert_eq!(python_misplaced_block(bad).as_deref(), Some(word), "{bad}");
        let c = check_done_test("build", &format!("python3 -c \"{bad}\""));
        assert!(c.problems.iter().any(|p| p.contains("can never run")), "{bad}: {:?}", c.problems);
    }
    for good in [
        "import a; assert a.f() == 1",
        "import a\nfor x in a.all():\n    assert x\ntry:\n    a.g()\nfinally:\n    a.stop()",
        "for x in (1, 2): assert x; check(x)",
        "import a; assert [x for x in a.all() if x]; y = a.b if a.c else a.d",
        "import a; s = 'b; try: c'; assert a.f(s)  # d; for e",
        "import a; d = {'k': 1}; f = lambda x: x + 1; assert f(d['k']) == 2",
        "import a; formats = 1; assert a.f(formats); trying = 2; assert trying",
        "import a; s = '''b'; if c'''; assert a.f(s[1:])",
    ] {
        assert_eq!(python_misplaced_block(good), None, "{good}");
    }
}

/// `2>&1` belongs to the command it stands behind, and is no program of its own.
#[test]
fn where_the_output_goes_is_no_command() {
    for good in [
        "sh ./build.sh >/dev/null 2>&1 && python3 -m unittest tests.test_start",
        "python3 -m unittest tests.test_start &>/tmp/out",
        "python3 -m unittest tests.test_start >&2",
    ] {
        let said = check_done_test("build", good).problems;
        assert!(said.is_empty(), "{good}: {said:?}");
    }
    let said = check_done_test("build", "sleep 1 & lonely").problems;
    assert!(said.iter().any(|s| s.contains("`lonely` has no arguments")), "{said:?}");
}
