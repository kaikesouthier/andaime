//! The samples against their files.

use crate::agents::{agent_detail, agents_page, transcript, worker_window};
use crate::fleet::fleet;
use crate::overview::{all_work, overview, progress};
use crate::pages::{FINDINGS, improve, network, playbook_text, providers, settings, skill_detail, skills_page};
use crate::tasks::{task_detail, tasks_page};
use andaime_controller::panel::{page_error_frame, watch_error_frame};
use andaime_controller::run::results::{Ask, sample};
use serde_json::{Value, json};
use std::path::PathBuf;

pub(super) const NOW: i64 = 1_797_600_000_000;

fn live_frames() -> Value {
    // As the socket sends them, so the panel's test reads the controller's own names.
    let sent = |frame: String| serde_json::from_str::<Value>(&frame).unwrap();
    let unreadable = "internal error; see the controller's log";
    json!({
        "watch_error": sent(watch_error_frame("demo", "no such project", 404)),
        "page_error": sent(page_error_frame("demo", "tasks", None, unreadable, 500)),
        "detail_error": sent(page_error_frame("demo", "tasks", Some("T-404"), "no such task", 404)),
        "subscription_error": {
            "type": "subscription_error", "id": "agent:nobody",
            "error": "no such agent", "status": 404
        },
        "response_ok": {"type": "response", "id": "r1", "ok": true, "data": {"status": {}}},
        "response_error": {"type": "response", "id": "r2", "ok": false, "error": "no such agent", "status": 404},
    })
}

fn golden(name: &str, value: &Value) {
    let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("contracts").join(name);
    let text = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
    if std::env::var_os("UPDATE_CONTRACTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(
        committed.trim_end(),
        text.trim_end(),
        "{} drifted from the Rust serialization; regenerate with UPDATE_CONTRACTS=1 cargo test -p andaime-controller --test contract",
        path.display()
    );
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

#[test]
fn the_contract_fixtures_match_the_rust_serialization() {
    golden("overview.json", &to_value(&overview()));
    golden("progress.json", &to_value(&progress()));
    golden("findings.json", &to_value(&sample("docs/findings/a.jsonl", FINDINGS, &Ask::default())));
    golden("agents_page.json", &to_value(&agents_page()));
    golden("agent_detail.json", &to_value(&agent_detail()));
    golden("tasks_page.json", &to_value(&tasks_page()));
    golden("task_detail.json", &to_value(&task_detail()));
    golden("fleet.json", &to_value(&fleet()));
    golden("providers.json", &to_value(&providers()));
    golden("network.json", &to_value(&network()));
    golden("improve.json", &to_value(&improve()));
    golden("playbook_text.json", &to_value(&playbook_text()));
    golden("settings.json", &to_value(&settings()));
    golden("skills_page.json", &to_value(&skills_page()));
    golden("skill_detail.json", &to_value(&skill_detail()));
    golden("transcript.json", &to_value(&transcript()));
    golden("worker_window.json", &to_value(&worker_window()));
    golden("live.json", &live_frames());
    golden("all.json", &all_work());
}
