use super::*;

#[test]
fn the_gist_goes_on_after_a_line_that_only_leads_up_to_it() {
    assert_eq!(
        gist("The audit sent it back:\n- The price is wrong.\n- And more"),
        "The audit sent it back: The price is wrong."
    );
    let check = "The check `ci` failed (exit code 1):\nThe lines that name the failure:\n\nFAIL: tests/a.py\n  1 != 0";
    assert_eq!(gist(check), "The check `ci` failed (exit code 1): The lines that name the failure: FAIL: tests/a.py");
    assert_eq!(gist("Merge conflict in a.rs\nb.rs"), "Merge conflict in a.rs");
    assert_eq!((gist("Only this:"), gist("")), ("Only this:".into(), String::new()));
    assert_eq!(gist(&"é".repeat(400)).chars().count(), 300);
}

#[test]
fn sync_conflicts_reads_valid_answers_and_refuses_malformed_ones() {
    assert!(try_sync_conflicts(r#"{"merged":true,"base":"main","commit":"abc","conflicts":[]}"#).unwrap().is_empty());
    assert_eq!(
        try_sync_conflicts(r#"{"merged":false,"conflicts":["src/a.rs","src/b.rs"]}"#).unwrap(),
        vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]
    );
    for bad in ["not json", "{}", r#"{"conflicts":null}"#, r#"{"conflicts":[1]}"#] {
        assert!(try_sync_conflicts(bad).is_err(), "{bad}");
        let conflicts = sync_conflicts(bad);
        assert_eq!(conflicts.len(), 1, "{bad}");
        assert!(conflicts[0].starts_with("<unreadable sync answer"), "{bad}: {conflicts:?}");
    }
}

#[test]
fn env_suffix_and_check_step_are_empty_for_a_legacy_worker() {
    let fp = fingerprint("cargo build");
    assert_eq!(env_suffix(""), "");
    assert_eq!(check_step(0, "cargo build", ""), format!("check0-{fp}"));
    assert_eq!(project_test_step("cargo test", ""), format!("project-test-{}", fingerprint("cargo test")));
}

#[test]
fn check_step_and_project_test_step_carry_short_env_tags() {
    let tag = "0123456789ab";
    let fp = fingerprint("cargo build");
    assert_eq!(env_suffix(tag), format!(".e{tag}"));
    assert_eq!(check_step(2, "cargo build", tag), format!("check2-{fp}.e{tag}"));
    assert_eq!(project_test_step("cargo test", tag), format!("project-test-{}.e{tag}", fingerprint("cargo test")));
    let id = format!("gate.T-001.12.3.{}", check_step(0, "cargo build", tag));
    assert!(andaime_store::valid_exec_id(&id) && id.len() <= 128, "{id}");
}

#[test]
fn pwd_path_accepts_absolute_posix_and_windows_paths() {
    assert_eq!(pwd_path("/work/gate/demo\n"), Some("/work/gate/demo".to_owned()));
    assert_eq!(pwd_path("noise\nC:\\work\\gate\\demo\r\n"), Some("C:\\work\\gate\\demo".to_owned()));
    assert_eq!(pwd_path("D:/work/gate/demo"), Some("D:/work/gate/demo".to_owned()));
    assert_eq!(pwd_path("gate/demo\n/work/gate/demo\n"), Some("/work/gate/demo".to_owned()));
    assert_eq!(pwd_path("gate/demo\n.\n"), None);
}
