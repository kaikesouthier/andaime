//! A card about the run's state goes when it is no longer true.

use super::*;
use crate::overview::MINUTE_MS;
use crate::overview::inputs::{GateStats, WorkStats};
use crate::run::desk::rules;
use crate::run::desk::rules::Item;
use andaime_store::{EventRow, Level, Matter};

#[test]
fn desk_status_cards_expire_and_disappear_when_contradicted() {
    let item = |id: i64| Item {
        event: EventRow {
            run_id: None,
            id,
            at: 1_000,
            level: Level::Warn,
            kind: "owner".into(),
            subject: "scope".into(),
            title: "The scope changed".into(),
            detail: String::new(),
            link: String::new(),
        },
        class: rules::Class::Owner(Matter::Scope),
        count: 1,
        ids: vec![id],
        own: true,
    };
    let triage = Triage { owner: vec![item(1)], machine: Vec::new() };
    let status = |id: i64, title: &str, created_at: i64| CardRow {
        id,
        run_id: 1,
        kind: CardKind::Status,
        matter: Matter::Scope,
        source: "desk".into(),
        title: title.into(),
        line: String::new(),
        options: serde_json::json!([]),
        details: String::new(),
        waiting: String::new(),
        covers: vec![1],
        asks: Vec::new(),
        state: andaime_store::CardState::Open,
        created_at,
        updated_at: created_at,
        answer: None,
        answered_at: None,
        closed_why: String::new(),
    };
    let now = 10_000_000;
    let healthy = RunHealth::default();
    let (_, shown) = desk(triage.clone(), &[status(1, "The scope is settled", now - 1_000)], &healthy, now);
    assert_eq!(shown.statuses.len(), 1);
    let (_, expired) =
        desk(triage.clone(), &[status(1, "The scope is settled", now - STATUS_CARD_TTL_MS)], &healthy, now);
    assert!(expired.statuses.is_empty(), "a status card older than the TTL is hidden");

    let stalled = RunHealth {
        gate: GateStats { queued: 1, cap: 1, oldest_wait_ms: 6 * MINUTE_MS, ..GateStats::default() },
        work: WorkStats { open_tasks: 1, gate: 1, ..WorkStats::default() },
        ..RunHealth::default()
    };
    let (attention, contradicted) =
        desk(triage.clone(), &[status(1, "Gate backlog cleared", now - 1_000)], &stalled, now);
    assert!(contradicted.statuses.is_empty(), "a contradicted status card is hidden");
    assert_eq!(attention.len(), 1, "the owner item it covered is listed again");
    let (_, truth) = desk(triage, &[status(1, "The gate has 1 queued task", now - 1_000)], &stalled, now);
    assert_eq!(truth.statuses.len(), 1);
}
