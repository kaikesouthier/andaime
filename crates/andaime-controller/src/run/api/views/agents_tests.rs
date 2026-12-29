use super::*;
use andaime_store::BadTurnCount;
use serde_json::json;

#[test]
fn status_blocks_are_read_leniently() {
    let v = json!({"goal": "ship", "done": "a", "confidence": "HIGH", "tests": {"passed": 11, "failed": 1}});
    let s = status_block(Some(&v)).unwrap();
    assert_eq!(
        (s.summary.as_str(), s.confidence.as_deref(), s.tests.as_str()),
        ("ship", Some("high"), "11 passed, 1 failed")
    );
    let odd = status_block(Some(&json!({"confidence": "sure", "tests": "3 passed"}))).unwrap();
    assert_eq!((odd.confidence, odd.tests.as_str()), (None, "3 passed"));
    assert_eq!(status_block(Some(&json!("text"))), None);
    assert_eq!(status_block(None), None);
}

#[test]
fn there_are_always_five_layers() {
    let pb = Playbook { name: "build-web".into(), text: "be careful".into() };
    let data = json!({"layers": {"charter": 100, "role": 20, "playbook": 3, "packet": 40, "live": 900}});
    let l = layers(Some(Role::Builder), Some(&pb), Some("T-188"), &data);
    let names: Vec<&str> = l.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(
        names,
        ["Machine charter", "Role card: Builder", "Playbook build-web", "Task packet T-188", "Live turns"]
    );
    assert_eq!(l[4].tokens, 900);
    assert!(l[2].note.starts_with("version ") && l[2].note.ends_with(" · cached"));
    let fixed = layers(Some(Role::Overseer), None, None, &json!({}));
    assert_eq!(fixed.len(), 5);
    assert!(fixed[0].tokens > 0, "without sizes, the fixed layers are measured");
    assert_eq!((fixed[2].name.as_str(), fixed[3].name.as_str()), ("Playbook", "Task packet"));
}

#[test]
fn the_last_call_keeps_the_end_of_its_output() {
    let output: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let v = json!({"tool": "shell", "command": "pytest", "output": output.join("\n"), "exit_code": 1});
    let c = last_call(Some(&v)).unwrap();
    assert_eq!(c.output.lines().count(), OUTPUT_LINES);
    assert!(c.output.starts_with("line 9") && c.output.ends_with("line 20"));
    assert_eq!((c.exit_code, c.running), (Some(1), false));
}

#[test]
fn bad_turns_are_labelled_and_split_into_fixed_and_parked() {
    let count = |kind: &str, resolution: &str, n| BadTurnCount { kind: kind.into(), resolution: resolution.into(), n };
    let b = bad_turns(&[
        count("lazy", "retry", 3),
        count("filtered", "rescue", 1),
        count("lazy", "parked", 1),
        count("weird_kind", "retry", 1),
    ]);
    assert_eq!((b.today, b.fixed, b.parked), (6, 5, 1));
    assert_eq!(b.kinds[0], BadKindCount { label: "asked instead of acting".into(), n: 4 });
    assert!(b.kinds.iter().any(|k| k.label == "blocked by the content filter"));
    assert!(b.kinds.iter().any(|k| k.label == "weird kind"));
}

#[test]
fn a_profiles_detail_says_what_it_allows_without_repeating_the_profile_name() {
    let mut config = crate::config::Config::default();
    config.network.profiles.insert(
        "builders".into(),
        crate::config::ProfileSection {
            kind: crate::config::ProfileKind::Allowlist,
            hosts: vec!["pypi.org".into(), "*.crates.io:443".into()],
            web_search: false,
        },
    );
    config.network.profiles.insert(
        "empty".into(),
        crate::config::ProfileSection {
            kind: crate::config::ProfileKind::Allowlist,
            hosts: Vec::new(),
            web_search: false,
        },
    );
    assert_eq!(network_detail(&config, &[], "direct"), "");
    assert_eq!(network_detail(&config, &[], "unknown"), "");
    assert_eq!(network_detail(&config, &[], "builders"), "allows only pypi.org, *.crates.io:443");
    assert_eq!(network_detail(&config, &[], "empty"), "allows no host yet");
    assert_eq!(network_detail(&config, &[], "offline"), "no network at all");
    let sites = ["tomcat.apache.org".to_owned()];
    assert_eq!(network_detail(&config, &sites, "own-sites"), "allows only tomcat.apache.org");
}
