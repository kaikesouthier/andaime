//! What a task's row keeps, also from before a field existed.

use super::*;

#[test]
fn gate_check_reads_rows_without_the_new_fields_and_round_trips_them() {
    let old: GateCheck = serde_json::from_str(r#"{"name":"unit","state":"pass"}"#).unwrap();
    assert_eq!((old.name.as_str(), old.state.as_str(), old.detail.as_str()), ("unit", "pass", ""));
    assert!(old.shards.is_empty() && !old.cached && old.duration_ms.is_none());
    let text = serde_json::to_string(&old).unwrap();
    assert_eq!(text, r#"{"name":"unit","state":"pass","detail":""}"#, "default new fields are skipped");
    let check = GateCheck {
        name: "unit".into(),
        state: "pass".into(),
        detail: "5 passed".into(),
        cached: true,
        shards: vec![GateCheck {
            name: "unit-1".into(),
            state: "pass".into(),
            duration_ms: Some(12),
            ..GateCheck::default()
        }],
        duration_ms: Some(30),
        ran: "0123456789abcdef".into(),
    };
    let json = serde_json::to_string(&check).unwrap();
    assert_eq!(serde_json::from_str::<GateCheck>(&json).unwrap(), check);
    assert!(json.contains(r#""cached":true"#) && json.contains(r#""duration_ms":30"#));
}

#[test]
fn preflight_is_optional_on_old_task_data_and_round_trips() {
    let old: TaskData = serde_json::from_str(r#"{"done_test":"pytest"}"#).unwrap();
    assert!(old.preflight.is_none());
    let pf = Preflight {
        head: "a".repeat(40),
        base: "b".repeat(40),
        tree: "c".repeat(40),
        state: PreflightState::Failed,
        checks: vec![GateCheck {
            name: "unit".into(),
            state: "fail".into(),
            detail: "bad".into(),
            ..GateCheck::default()
        }],
        detail: "check `unit` failed".into(),
        on_base: vec!["lint".into()],
        at: 42,
    };
    let data = TaskData { preflight: Some(pf.clone()), ..TaskData::default() };
    let text = serde_json::to_string(&data).unwrap();
    let back: TaskData = serde_json::from_str(&text).unwrap();
    assert_eq!(back.preflight, Some(pf));
}

#[test]
fn legacy_task_data_json_defaults_new_fields_and_round_trips() {
    let old: TaskData = serde_json::from_str(r#"{"files":["src/**"],"done_test":"t"}"#).unwrap();
    assert_eq!(old.files, ["src/**"]);
    assert_eq!(old.reads, Vec::<String>::new());
    assert_eq!(old.exclusive, Vec::<String>::new());
    assert_eq!(old.lease_mode, LeaseMode::Serial);
    assert_eq!(old.actual_files, Vec::<String>::new());
    assert_eq!(old.base_sha, "");
    assert_eq!(old.lease_rev, 0);
    assert_eq!(old.conflict_send_backs, 0);
    assert_eq!(old.send_backs, 0);
    let text = serde_json::to_string(&old).unwrap();
    let back: TaskData = serde_json::from_str(&text).unwrap();
    assert_eq!(back.files, old.files);
    assert_eq!(back.conflict_send_backs, 0);
    let counted = TaskData { send_backs: 3, conflict_send_backs: 2, ..TaskData::default() };
    let back: TaskData = serde_json::from_str(&serde_json::to_string(&counted).unwrap()).unwrap();
    assert_eq!((back.send_backs, back.conflict_send_backs), (3, 2));
}
