//! For how long a failure is remembered, and what it excuses.

use super::*;
use crate::run::gate::chance::excused;
use crate::run::gate::chance::failed::{comparable, lines_that_failed, other_cases, said_of, whole_tests};
use crate::run::gate::chance::main_too::{TELL_MS, everybodys, hears_now, ours};
use crate::run::gate::chance::notes::listed;
use crate::run::gate::guess::OWN;
use andaime_core::ToolOutput;

#[test]
fn a_test_in_repair_is_excused_for_chance_and_for_nothing_else() {
    let name = "FAIL: tests/test_login.py (exit #)";
    let late = |secs: u32| {
        format!(
            "FAIL: tests/test_login.py (exit 1)\n  ERROR: setUpClass (tests.test_login.TestLogin)\n  Traceback (most \
             recent call last):\n  RuntimeError: the server on port 4{secs} did not become ready within {secs}s"
        )
    };
    let broken = "FAIL: tests/test_login.py (exit 1)\n  FAIL: test_code (tests.test_login.TestLogin)\n  Traceback \
                  (most recent call last):\n  AssertionError: 500 != 200 : a wrong code is not refused";
    let mut known = Known::default();
    known.was_chance(late(90), 0);
    known.starts_repair("T-9", 0);
    let excused = |known: &Known, said: &str, now| {
        let excuse = known.excuse(name, said, &["T-1"], now)?;
        assert!(!excuse.main);
        excuse.repairs.into_iter().next()
    };
    assert_eq!(excused(&known, &late(120), 1).as_deref(), Some("T-9"));
    assert_eq!(excused(&known, broken, 1), None, "it says something else");
    assert_eq!(excused(&known, "FAIL: tests/test_login.py (exit 1)", 1), None, "it does not say why");
    assert_eq!(excused(&known, &late(90), EXCUSED_MS), None, "not for ever");
    assert_eq!(known.excuse(name, &late(90), &["T-1", "T-9"], 1), None, "its repair has to pass it");
    assert_eq!(excused(&Known { failed: 2, ..known.clone() }, &late(90), 1), None, "it is rather broken than unlucky");

    // The last ways count, and each once.
    for said in [broken, &late(1), &late(2), broken, &late(2)] {
        known.was_chance(said.to_owned(), 0);
    }
    assert_eq!(known.ways, [late(1), broken.to_owned(), late(2)]);
    // A compiler that ran out of time, and one that found an error.
    let types = "FAIL: panel components (typecheck)";
    let found = "FAIL: panel components (typecheck)\n  menu.tsx(12,5): error TS2322: Type 'string' is not assignable";
    assert!(!alike(types, "FAIL: panel components (typecheck)\n  Killed: out of memory", found));
    assert!(alike(types, found, found));
}

#[test]
fn what_main_fails_too_holds_nobody_up_for_a_day() {
    let name = "FAIL: tests/test_speed.py (exit #)".to_owned();
    let slow = |secs: u32| {
        ToolOutput::ok(format!(
            "FAIL: tests/test_speed.py (exit 1)\n  FAIL: test_both_lanes (tests.test_speed.TestSpeed)\n  \
             AssertionError: the two lanes took {secs} seconds together, which is no faster than one after the other"
        ))
    };
    let mut book = Book::new();
    let excuse = |book: &Book, out: &ToolOutput, now| {
        excused(&whole_tests(out), &["T-1"], book, |name| said_of(&out.content, name), now)
    };
    assert_eq!(excuse(&book, &slow(70), 0), None, "nothing is known of main");
    book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&slow(90).content, &name), 0);
    let why = excuse(&book, &slow(70), 1).unwrap();
    assert_eq!((why.main, why.what().as_str()), (true, "main fails too"));
    assert!(book[&name].wants_repair(0), "it is repaired, though it was never seen to pass");
    assert_eq!(excuse(&book, &slow(70), EXCUSED_MS), None, "not for ever");
    let broken = ToolOutput::ok(
        "FAIL: tests/test_speed.py (exit 1)\n  ERROR: setUpClass (tests.test_speed.TestSpeed)\n  \
         ModuleNotFoundError: No module named 'lanes'",
    );
    assert_eq!(excuse(&book, &broken, 1), None, "it says something else");
    // A check shows a piece of a long report, and seldom the same one.
    let other_piece = ToolOutput::ok(
        "FAIL: tests/test_speed.py (exit 1)\n  FAILED (failures=2)\n  ERROR: test_one_lane (tests.test_speed)\n  \
         ConnectionRefusedError: [Errno 111] Connection refused\n    \
         File \"/work/tests/test_speed.py\", line 20, in test_both_lanes\nPASS: tests/test_menu.py",
    );
    assert!(excuse(&book, &other_piece, 1).unwrap().main, "the same case fails on main");
    let more = ToolOutput::ok(format!("{}\nFAIL: tests/test_menu.py (exit 1)\n  500 != 200", slow(70).content));
    assert_eq!(excuse(&book, &more, 1), None, "one of its own is enough");
    let own = ours(&whole_tests(&more), &book).unwrap();
    assert_eq!(own.split_once(OWN).unwrap().1, listed(&BTreeSet::from(["FAIL: tests/test_menu.py (exit #)".into()])));
    assert_eq!(ours(&whole_tests(&slow(70)), &book), None, "main fails all of it");
    assert_eq!(ours(&whole_tests(&more), &Book::new()), None, "main may have stopped before these");
    let cut = ToolOutput { truncated: true, ..slow(70) };
    assert_eq!(excuse(&book, &cut, 1), None, "what is missing may be what matters");
    let cut = ToolOutput { truncated: true, ..more.clone() };
    let (seen, all) = lines_that_failed(&cut);
    let seen = seen.into_iter().filter_map(comparable).collect();
    assert!(!all && ours(&seen, &book) == Some(own), "what is there to be seen failed all the same");

    // By itself, as main runs it, another case of it fails than beside all the others.
    book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&broken.content, &name), 1);
    assert!(excuse(&book, &slow(70), 2).unwrap().main, "main failed it like this before");
    assert!(excuse(&book, &broken, 2).unwrap().main, "and like that now");
    for _ in 0..3 {
        book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&slow(80).content, &name), 1);
        book.entry(name.clone()).or_default().fails_on_main("ci", said_of(&slow(90).content, &name), 1);
    }
    assert_eq!(book[&name].red.as_ref().unwrap().ways.len(), 1, "each way is remembered once");

    // While it is being repaired the repair is named, and has to pass it.
    book.get_mut(&name).unwrap().starts_repair("T-9", 1);
    assert_eq!(
        excuse(&book, &slow(70), 2).unwrap().what(),
        "main fails too, or that fail by chance, and are being repaired (T-9)"
    );
    assert_eq!(book[&name].excuse(&name, &book[&name].red.clone().unwrap().said, &["T-9"], 2), None);
    // When that landed, nothing is known of it any more.
    book.get_mut(&name).unwrap().ends_repair(true, 3);
    assert_eq!(excuse(&book, &slow(70), 4), None);
}

#[test]
fn a_file_that_fails_on_another_case_by_itself_is_not_excused_for_that() {
    let name = "FAIL: tests/test_reuse.py (exit #)";
    let said = |case: &str, why: &str| {
        format!("FAIL: tests/test_reuse.py (exit 1)\n  F..\n  FAIL: {case} (tests.test_reuse.ReuseTest)\n  {why}")
    };
    let whole = said("test_cold_lane_builds", "AssertionError: 0 not greater than 1 : the cold lane must build");
    let alone = said("test_shared_build", "stderr: ERROR: unknown CHECK_ONLY names. Valid unit names are ci/look.sh");
    assert!(other_cases(name, &whole, &alone));
    assert!(!other_cases(name, &whole, &whole));
    let refused = |case: &str| said(case, "ConnectionRefusedError: connection refused by the server on that port");
    assert!(!other_cases(name, &refused("test_a_page"), &refused("test_a_login")), "one cause, in turns");
    assert!(!other_cases(name, &whole, "FAIL: tests/test_reuse.py (exit 1)"), "nobody knows what failed in it");
}

#[test]
fn a_test_that_always_fails_twice_is_not_run_again() {
    let known = |passed, failed| Known { passed, failed, ..Known::default() };
    assert!(known(0, 3).fails_for_good() && known(1, 4).fails_for_good());
    assert!(!known(0, 2).fails_for_good() && !known(1, 3).fails_for_good() && !known(5, 6).fails_for_good());
}

#[test]
fn only_a_test_that_fails_with_everybodys_work_is_nobodys() {
    let set = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<BTreeSet<String>>();
    let others = BTreeMap::from([("FAIL: a".into(), set(&["T-1", "T-2", "T-3"])), ("FAIL: b".into(), set(&["T-1"]))]);
    let mut book = Book::new();
    assert!(everybodys(&set(&["FAIL: a"]), &others, &book));
    for own in [set(&["FAIL: b"]), set(&["FAIL: a", "FAIL: b"]), set(&["FAIL: a", "FAIL: new"]), set(&[])] {
        assert!(!everybodys(&own, &others, &book), "{own:?}");
    }
    assert!(
        hears_now(&mut book, &set(&["FAIL: a"]), TELL_MS) && !hears_now(&mut book, &set(&["FAIL: a"]), TELL_MS + 1)
    );
    book.insert("FAIL: a".into(), Known { failed: FAILS_FOR_GOOD, ..Known::default() });
    assert!(!everybodys(&set(&["FAIL: a"]), &others, &book), "a rule that many changes break is each one's own");
}
