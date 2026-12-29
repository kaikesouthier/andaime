use super::main_check::prepare_check;
use super::*;

#[test]
fn counts_read_as_a_sentence() {
    assert_eq!(tests_passed(1), "1 test passed");
    assert_eq!(tests_passed(17), "17 tests passed");
}

#[test]
fn the_check_of_main_reads_what_an_older_build_stored() {
    let check: MainCheck = serde_json::from_str(r#"{"commit": "abc", "round": 2}"#).unwrap();
    assert_eq!(
        (check.commit.as_str(), check.round, check.worker, check.branch, check.dir),
        ("abc", 2, None, None, None)
    );
}

#[test]
fn a_legacy_check_without_a_dir_bumps_its_round_and_uses_a_fresh_checkout() {
    let legacy = MainCheck {
        commit: "abc".into(),
        round: 2,
        worker: Some("w-01".into()),
        branch: Some("gate/main.1.2.old".into()),
        dir: None,
    };
    let (check, cleanup) = prepare_check(Some(legacy), "abc");
    assert_eq!(check.round, 3, "a new round, never reusing the legacy exec ids");
    assert_eq!((check.worker, check.branch, check.dir), (None, None, None));
    assert!(cleanup.is_none());
    let with_dir = MainCheck {
        commit: "abc".into(),
        round: 3,
        worker: Some("w-01".into()),
        branch: Some("gate/main.1.3.x".into()),
        dir: Some("gate-main/demo/1.3.x".into()),
    };
    let (kept, cleanup) = prepare_check(Some(with_dir.clone()), "abc");
    assert_eq!(kept, with_dir, "a current check is kept as it was");
    assert!(cleanup.is_none());
    let (fresh, cleanup) = prepare_check(Some(with_dir), "def");
    assert_eq!((fresh.commit.as_str(), fresh.round, fresh.dir.is_none()), ("def", 0, true));
    assert_eq!(cleanup, Some(("w-01".to_owned(), "gate-main/demo/1.3.x".to_owned())));
}
