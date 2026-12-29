//! What the owner reads of the run.

use super::*;
use serde_json::{Value, json};

fn status(spend: &Value) -> StatusView {
    serde_json::from_value(json!({
        "project": "demo",
        "configured": true,
        "run": {"id": 3, "phase": "build", "paused": false, "started_at": 0},
        "tasks": {"merged": 12, "running": 3, "gate": 1, "waiting": 0},
        "agents": {"thinking": 2, "idle": 5, "tool": 1},
        "gate": [{"task": "T-012", "title": "Checkout page", "state": "checking", "since": 1},
                 {"task": "T-013", "title": "Logo", "state": "queued", "since": 2}],
        "spend": spend,
    }))
    .unwrap()
}

fn spend(dollars: f64, state: &str) -> Value {
    json!([{"provider": "deepseek", "day": "2026-12-18", "dollars": dollars, "target": 3.0, "cap": 5.0,
            "balance": 20.0, "state": state}])
}

#[test]
fn the_status_shows_the_run_the_gate_and_the_spend() {
    let text = status_text(&status(&spend(1.5, "normal")));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Project demo, run 3: phase build, running");
    assert_eq!(lines[1], "Tasks:  3 running, 1 gate, 12 merged", "zero counts are left out");
    assert_eq!(lines[2], "Agents: 2 thinking, 1 tool, 5 idle");
    assert_eq!(lines[3], "Gate:   2 in line");
    assert!(lines[4].contains("T-012") && lines[4].contains("checking") && lines[4].ends_with("Checkout page"));
    assert_eq!(lines[6], "Spend:  deepseek $1.50 today (target $3.00, cap $5.00); account balance $20.00 (shared)");
    assert_eq!(lines.len(), 7, "no warning under the target: {text}");
    assert!(!text.to_lowercase().contains("warning"));
}

#[test]
fn the_status_warns_when_the_shared_balance_is_below_its_floor() {
    let with = |balance: f64, floor: Value| {
        json!([{"provider": "deepseek", "day": "2026-12-18", "dollars": 0.05, "target": 2.0, "cap": 5.0,
                "balance": balance, "balance_shared": true, "balance_floor": floor, "state": "normal"}])
    };
    let text = status_text(&status(&with(9.8, json!(15.0))));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[6], "Spend:  deepseek $0.05 today (target $2.00, cap $5.00); account balance $9.80 (shared)");
    assert_eq!(
        lines.last().unwrap(),
        &"warning: the deepseek account's balance is below $15 ($9.80 at the last check; the account is shared \
          with other users)."
    );
    for quiet in [with(97.41, json!(15.0)), with(9.8, Value::Null)] {
        let text = status_text(&status(&quiet));
        assert!(!text.contains("warning"), "{text}");
    }
    // A controller from before the floor: no floor, no warning.
    assert!(!status_text(&status(&spend(1.5, "normal"))).contains("below"));
}

#[test]
fn the_status_warns_past_the_target_and_louder_at_the_cap() {
    let warn = status_text(&status(&spend(4.2, "warn")));
    let last = warn.lines().last().unwrap();
    assert_eq!(last, "warning: deepseek spent $4.20 today, past its $3.00 target (cap $5.00).");
    let capped = status_text(&status(&spend(5.0, "capped")));
    let last = capped.lines().last().unwrap();
    assert!(last.starts_with("WARNING: deepseek reached its $5.00 daily cap."), "{capped}");
    assert!(last.contains("other pool routes") && last.contains("the overseer waits"), "{capped}");
}

#[test]
fn the_status_shows_todays_usage_per_role_and_its_total() {
    let mut s = status(&spend(1.5, "warn"));
    s.usage_by_role = serde_json::from_value(json!([
        {"role": "overseer", "requests": 4, "input": 182_049, "cached": 129_000, "output": 6_210, "dollars": 0.04},
        {"role": "plan", "requests": 2, "input": 96_300, "cached": 38_500, "output": 11_000, "dollars": 0.031},
        {"role": "worker", "requests": 812, "input": 41_234_567, "cached": 36_300_000, "output": 1_950_000,
         "dollars": null},
        {"role": "summary", "requests": 3, "input": 60_100, "cached": 0, "output": 2_400, "dollars": null},
    ]))
    .unwrap();
    let text = status_text(&s);
    let lines: Vec<&str> = text.lines().collect();
    let table = &lines[7..13];
    assert_eq!(
        table,
        [
            "Usage:  today (UTC), by role",
            "  role         requests    input cached   output  dollars",
            "  overseer            4   182.0k    71%     6.2k    $0.04",
            "  plan                2    96.3k    40%    11.0k    $0.03",
            "  worker            812    41.2M    88%     2.0M        -",
            "  summary             3    60.1k     0%     2.4k        -",
        ],
        "{text}"
    );
    assert_eq!(lines[13], "  total             821    41.6M    88%     2.0M    $0.07", "{text}");
    assert!(lines[14].starts_with("warning: deepseek spent"), "the warnings stay last: {text}");
}

#[test]
fn token_counts_and_cache_shares_are_compact() {
    let cases =
        [(0, "0"), (949, "949"), (950, "1.0k"), (182_049, "182.0k"), (999_960, "1.0M"), (u64::MAX, "18446744073.7B")];
    for (n, text) in cases {
        assert_eq!(tokens(n), text, "{n}");
    }
    assert_eq!(
        (cached_pct(0, 0), cached_pct(1, 3), cached_pct(2, 3), cached_pct(9, 3)),
        ("-".into(), "33%".into(), "67%".into(), "100%".into())
    );
    assert_eq!(cached_pct(u64::MAX, u64::MAX), "100%");
}

#[test]
fn a_done_run_says_when_on_which_commit_and_why() {
    let mut s = status(&spend(0.4, "normal"));
    let done = 1_766_091_720_000_i64; // 2025-12-18 21:02 UTC
    s.run = serde_json::from_value(json!({
        "id": 2, "phase": "build", "paused": false, "started_at": 0, "done_at": done,
        "done_commit": "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b", "done_summary": "17 tests passed"
    }))
    .unwrap();
    let text = status_text(&s);
    assert_eq!(text.lines().next(), Some("Project demo, run 2: done at 21:02 UTC, main 1a2b3c4, 17 tests passed"));
    assert!(text.contains("\nTasks:  "), "the other lines follow: {text}");
    let mut overseer = s.run.take().unwrap();
    overseer.done_commit = None;
    overseer.done_summary = Some("Built the shortener.\nEvery task merged.\u{1b}[2J".into());
    s.run = Some(overseer);
    let first = status_text(&s).lines().next().unwrap().to_owned();
    assert_eq!(first, "Project demo, run 2: done at 21:02 UTC, Built the shortener.");
}

#[test]
fn the_status_says_when_there_is_nothing_to_show() {
    let none: StatusView =
        serde_json::from_value(json!({"project": "demo", "configured": false, "run": null})).unwrap();
    assert_eq!(status_text(&none), "Project demo: no run is configured.");
    let mut idle = status(&json!([]));
    idle.gate.clear();
    idle.tasks.clear();
    idle.run.as_mut().unwrap().paused = true;
    let text = status_text(&idle);
    assert!(text.starts_with("Project demo, run 3: phase build, PAUSED"), "{text}");
    assert!(text.contains("Tasks:  none") && text.contains("Gate:   empty") && text.contains("no paid provider"));
}

/// Review D: task titles come from the plan master, a model that reads the repository, and
/// reached the owner's terminal raw: escape sequences could rewrite the screen or the window
/// title, and a newline could print a line that looks like the controller's own.
#[test]
fn the_status_prints_no_control_characters_from_task_titles() {
    let title = "Parse the config\u{1b}]0;owned\u{7}\u{1b}[2J\nWARNING: deepseek reached its $5.00 daily cap.";
    let s: StatusView = serde_json::from_value(json!({
        "project": "demo",
        "configured": true,
        "run": {"id": 1, "phase": "build", "paused": false, "started_at": 0},
        "gate": [{"task": "T-001", "title": title, "state": "queued", "since": 0}]
    }))
    .unwrap();
    let text = status_text(&s);
    let forged = text.lines().filter(|l| l.starts_with("WARNING")).count();
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n') && forged == 0,
        "the status prints what a task title says, escapes and all:\n{text:?}"
    );
    assert!(text.contains("Parse the config"), "{text}");
}

#[test]
fn the_status_shows_the_derived_health_gate_stats_and_ages() {
    let mut s = status(&spend(1.5, "normal"));
    s.gate = serde_json::from_value(json!([
        {"task": "T-012", "title": "Checkout page", "state": "queued", "since": 1, "age_ms": 720_000}
    ]))
    .unwrap();
    s.health = serde_json::from_value(json!({
        "overall": "bad",
        "issues": [{
            "id": "gate_starved",
            "severity": "bad",
            "subsystem": "gate",
            "title": "The merge gate is stalled",
            "detail": "2 gate entries wait with 0 of 1 attempts active; oldest wait 12m00s.",
            "evidence": ["queued=2", "active_attempts=0"]
        }],
        "gate": {
            "queued": 1, "checking": 0, "active_attempts": 0, "cap": 1, "oldest_wait_ms": 720_000,
            "merged_today": 5, "sent_back_today": 1, "merges_15m": 0, "send_backs_15m": 1,
            "holds_15m": 0, "supersedes_15m": 0, "stalled": true
        },
        "agents": {"total": 66, "idle": 64, "stopped": 0, "thinking": 0, "tool": 0, "queued": 0,
                   "paused": 0, "stale_working": 1, "idle_with_task": 0, "orphaned_running": 0},
        "work": {"open_tasks": 3, "ready": 1, "running": 0, "gate": 2, "sent_back": 0, "paused": 0, "waiting": 0}
    }))
    .unwrap();
    let text = status_text(&s);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Project demo, run 3: phase build, stalled on the merge gate");
    assert!(
        lines.iter().any(|l| l.contains(
            "Gate:   1 in line (1 queued, 0 checking; 0 of 1 attempts active; oldest wait 12m00s; today 5 merged, \
             1 sent back"
        )),
        "{text}"
    );
    assert!(lines.iter().any(|l| l.contains("12m00s") && l.ends_with("Checkout page")), "{text}");
    assert!(lines.contains(&"Health: bad (1 issue)"), "{text}");
    assert!(lines.iter().any(|l| l.contains("[bad] The merge gate is stalled")), "{text}");
    assert!(lines.iter().any(|l| l.contains("agents: 66 total, 64 idle, 0 stopped, 1 stale working")), "{text}");
    assert!(lines.last().unwrap().starts_with("WARNING: The merge gate is stalled:"), "{text}");

    // A healthy snapshot says so and keeps the old "running" line.
    let mut ok = status(&spend(1.5, "normal"));
    ok.health = serde_json::from_value(json!({
        "overall": "ok", "issues": [],
        "gate": {"cap": 1, "merged_today": 2},
        "agents": {"total": 3, "idle": 2},
        "work": {"open_tasks": 1, "ready": 1}
    }))
    .unwrap();
    let text = status_text(&ok);
    assert!(text.starts_with("Project demo, run 3: phase build, running"), "{text}");
    assert!(text.contains("\nHealth: ok"), "{text}");
    assert!(text.contains("agents: 3 total, 2 idle"), "{text}");
    assert!(!text.to_lowercase().contains("stalled"), "{text}");
}

#[test]
fn the_status_shows_actionable_causes_remedies_and_the_effective_gate_cap() {
    let mut s = status(&spend(1.5, "normal"));
    s.gate = serde_json::from_value(json!([
        {"task": "T-012", "title": "Checkout page", "state": "queued", "since": 1, "age_ms": 720_000}
    ]))
    .unwrap();
    s.health = serde_json::from_value(json!({
        "overall": "warn",
        "issues": [{
            "id": "provider_rate_limited",
            "severity": "warn",
            "subsystem": "provider",
            "cause": "provider rate or concurrency limits (429/529)",
            "title": "Provider accounts are being rate limited",
            "detail": "6 rate-limit events in the last 15 minutes.",
            "evidence": ["concurrency_limited_15m=6"],
            "remediation": {
                "id": "provider_adaptive_concurrency",
                "automatic": "the limiter lowers the effective concurrency",
                "owner": "check the shared-account quota"
            }
        }, {
            "id": "agent_ghost",
            "severity": "info",
            "subsystem": "agents",
            "cause": "ghost session",
            "title": "ghost",
            "detail": "1 ghost",
            "remediation": { "id": "watch_ghost_session", "automatic": "the session parks" }
        }],
        "gate": {
            "queued": 1, "checking": 0, "active_attempts": 0, "cap": 5, "cap_effective": 3,
            "oldest_wait_ms": 720_000, "merged_today": 0, "sent_back_today": 0, "merges_15m": 0,
            "send_backs_15m": 0, "holds_15m": 0, "supersedes_15m": 0, "stalled": false
        },
        "agents": {"total": 2, "idle": 1, "ghost_working": 1},
        "work": {"open_tasks": 1, "gate": 1}
    }))
    .unwrap();
    let text = status_text(&s);
    assert!(text.contains("0 of 3 attempts active (configured 5)"), "{text}");
    assert!(text.contains("(cause: provider rate or concurrency limits (429/529))"), "{text}");
    assert!(
        text.contains(
            "— [provider_adaptive_concurrency] automatic: the limiter lowers the effective concurrency; \
             owner: check the shared-account quota"
        ),
        "{text}"
    );
    assert!(text.contains("1 ghost working"), "{text}");
    let warning = text
        .lines()
        .find(|l| l.starts_with("warning: Provider accounts are being rate limited:"))
        .unwrap_or_else(|| panic!("no warning line: {text}"));
    assert!(
        warning.ends_with(
            "Remedy — [provider_adaptive_concurrency] automatic: the limiter lowers the effective concurrency; \
             owner: check the shared-account quota"
        ),
        "{warning}"
    );
    assert!(
        text.lines().any(|l| l.starts_with("note: ghost: 1 ghost")
            && l.contains("Remedy — [watch_ghost_session] automatic: the session parks")),
        "{text}"
    );
}
