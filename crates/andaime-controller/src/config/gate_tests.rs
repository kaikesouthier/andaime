//! What the gate runs, and when it runs it.

use super::*;
use crate::config::Config;
use crate::config::testkit::err;
use crate::config::written::project_config_toml;
use std::path::Path;

#[test]
fn a_preflight_has_the_tasks_own_test_unless_told_not_to_and_gate_settings_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let of = |text: &str| Config::parse(text).unwrap().run_settings(dir.path()).unwrap();
    let off = of("[project]\ngoal = \"g\"\n");
    assert_eq!(off.gate, GateSettings::default(), "without the preflight there is no done-test in it");
    let own = |more: &str| of(&format!("[project]\ngoal = \"g\"\n[project.gate]\npre_gate = true\n{more}")).gate;
    assert!(own("").pre_gate_done_test);
    let check = "pre_gate_done_test = false\n[[project.checks]]\nname = \"u\"\ncommand = \"x\"\npre_gate = true\n";
    assert!(!own(check).pre_gate_done_test);
    assert_eq!(off.gate.pre_gate_timeout_secs, 300);
    assert_eq!(off.gate.cache, CacheMode::Off);
    assert_eq!(off.gate.toolchain_probe, None);

    let on = Config::parse(
        r#"
            [project]
            name = "demo"
            goal = "g"
            [project.gate]
            pre_gate = true
            pre_gate_done_test = true
            pre_gate_timeout_secs = 120
            cache = "run"
            toolchain_probe = "  cargo --version  "
            [[project.checks]]
            name = "lint"
            command = "lint"
            pre_gate = true
            cache = "off"
            [[project.checks]]
            name = "quick"
            command = "quick"
            pre_gate = true
            gate = false
            ignore = ["docs/**"]
            [[project.checks]]
            name = "unit"
            command = "unit"
            timeout_secs = 900
            cache = "run"
            "#,
    )
    .unwrap();
    let r = on.run_settings(dir.path()).unwrap();
    assert_eq!(
        r.gate,
        GateSettings {
            pre_gate: true,
            pre_gate_done_test: true,
            pre_gate_timeout_secs: 120,
            at_finish: vec![Check {
                name: "quick".into(),
                command: "quick".into(),
                timeout_secs: default_check_timeout(),
                pre_gate: true,
                ignore: vec!["docs/**".into()],
                cache: None,
            }],
            cache: CacheMode::Run,
            toolchain_probe: Some("cargo --version".into()),
            owned: Vec::new(),
            as_written: false,
            fills_in: Vec::new(),
            reviewer: true,
        }
    );
    assert_eq!(r.checks.len(), 2, "the gate runs the other two");
    assert!(r.checks[0].pre_gate);
    assert_eq!(r.checks[0].cache, Some(CacheMode::Off));
    assert!(!r.checks[1].pre_gate && r.checks[1].cache == Some(CacheMode::Run));
}

#[test]
fn gate_settings_mistakes_name_their_key() {
    let cases = [
        ("[project.gate]\npre_gate_timeout_secs = 0", "project.gate.pre_gate_timeout_secs"),
        ("[project.gate]\npre_gate_timeout_secs = 3601", "project.gate.pre_gate_timeout_secs"),
        ("[project.gate]\ntoolchain_probe = \"  \"", "project.gate.toolchain_probe"),
        ("[project.gate]\ncache = \"run\"", "project.gate.cache"),
        ("[project.gate]\npre_gate = true\npre_gate_done_test = false", "project.gate.pre_gate"),
        ("[project]\n[[project.checks]]\nname = \"unit\"\ncommand = \"x\"\ncache = \"run\"", "project.checks[0].cache"),
        (
            "[project]\n[[project.checks]]\nname = \"unit\"\ncommand = \"x\"\npre_gate = true",
            "project.checks[0].pre_gate",
        ),
        ("[project]\n[[project.checks]]\nname = \"unit\"\ncommand = \"x\"\ngate = false", "project.checks[0].gate"),
        (
            "[project]\n[[project.checks]]\nname = \"unit\"\ncommand = \"x\"\nignore = [\"docs/**\"]",
            "project.checks[0].ignore",
        ),
        (
            "[project.gate]\npre_gate = true\n[[project.checks]]\nname = \"unit\"\ncommand = \"x\"\n\
             pre_gate = true\nignore = [\"docs/{a\"]",
            "project.checks[0].ignore",
        ),
        ("[project]\n[[project.checks]]\nname = \"done-test\"\ncommand = \"x\"", "project.checks[0].name"),
        ("[project]\n[[project.checks]]\nname = \"a/b\"\ncommand = \"x\"", "project.checks[0].name"),
    ];
    for (text, key) in cases {
        let e = err(text);
        assert!(e.starts_with(key), "{text:?} gave {e:?}, expected it to name {key}");
    }
    let unknown = err("[project.gate]\nbogus = 1");
    assert!(unknown.contains("bogus"), "unknown gate keys are refused: {unknown}");
}

#[test]
fn gate_settings_round_trip_through_the_project_file() {
    let c = Config::parse("[project]\ngoal = \"g\"\n").unwrap();
    let mut p = c.legacy_project_config();
    p.project.goal = "g".into();
    p.project.gate = GateSection {
        pre_gate: true,
        pre_gate_done_test: true,
        pre_gate_timeout_secs: 120,
        cache: CacheMode::Run,
        toolchain_probe: Some("cargo --version".into()),
        network_profile: Some("offline".into()),
        owned: vec!["ci.sh".into(), "check/".into()],
    };
    p.project.checks = vec![
        CheckSection {
            name: "lint".into(),
            command: "lint".into(),
            timeout_secs: 600,
            pre_gate: true,
            gate: false,
            ignore: vec!["docs/**".into()],
            cache: Some(CacheMode::Off),
        },
        CheckSection {
            name: "unit".into(),
            command: "unit".into(),
            timeout_secs: 900,
            pre_gate: false,
            gate: true,
            ignore: Vec::new(),
            cache: Some(CacheMode::Run),
        },
    ];
    let text = project_config_toml(&p).unwrap();
    let back = c.parse_project_config_text(Path::new("project.toml"), &text).unwrap();
    assert_eq!(back.project.gate, p.project.gate);
    assert_eq!(back.project.checks, p.project.checks);
    assert!(text.contains("[project.gate]"), "{text}");
}
