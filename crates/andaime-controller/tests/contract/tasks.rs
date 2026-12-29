//! Samples of the Tasks page.

use crate::golden::NOW;
use andaime_agent::{Priority, SchedulerSnapshot, Waiting};
use andaime_controller::run::api::{
    CheckState, GateRow, GateView, HistoryLine, Rate, StatusBlock, TaskCounts, TaskDetail, TaskKind, TaskRow, TasksPage,
};
use andaime_store::{GateState, LeaseMode, TaskState, TestCounts};

fn task_row() -> TaskRow {
    TaskRow {
        id: "T-002".into(),
        title: "Receipts".into(),
        cluster: "Storefront".into(),
        cluster_short: "store".into(),
        kind: TaskKind::Build,
        state: TaskState::Gate,
        priority: Priority::Normal,
        owner: Some("builder-01".into()),
        deps: vec!["T-001".into()],
        unblocks: 2,
    }
}

pub(super) fn tasks_page() -> TasksPage {
    TasksPage {
        counts: TaskCounts { total: 3, merged: 1, running: 0, ready: 1, gate: 1, waiting: 0, held: 0 },
        tasks: vec![task_row()],
        queue: vec![SchedulerSnapshot {
            pool: "deepseek".into(),
            in_use: 2,
            total: 4,
            waiting: vec![Waiting {
                agent: "builder-02".into(),
                what: "T-003".into(),
                priority: Priority::Path,
                unblocks: 2,
                waited_ms: 1_500,
            }],
        }],
        rate: Some(Rate { provider: "deepseek".into(), rps: 4.0, max_rps: 8.0 }),
        gate: GateView {
            columns: vec!["Unit".into(), "Audit lens".into()],
            rows: vec![GateRow {
                task: "T-002".into(),
                title: "Receipts".into(),
                checks: vec![CheckState::Pass, CheckState::Fail],
                result: GateState::SentBack,
                at: Some(NOW - 120_000),
                position: None,
                reason: "contract test billing/invoice.spec failed".into(),
            }],
            merged_today: 5,
            sent_back_today: 1,
        },
    }
}

pub(super) fn task_detail() -> TaskDetail {
    TaskDetail {
        row: task_row(),
        description: "Receipts, well".into(),
        contract: "A receipt lists items and tax.".into(),
        done_test: "cargo test -p demo receipts".into(),
        files: vec!["src/receipts/**".into()],
        lease_mode: LeaseMode::Serial,
        reads: vec!["docs/billing.md".into()],
        exclusive: vec!["resource:db".into()],
        actual_files: vec!["src/receipts/a.py".into()],
        lease_rev: 1,
        base_sha: "1a2b3c4d5e6f".into(),
        worktree: "task/T-002 on w-01".into(),
        history: vec![HistoryLine { at: NOW - 360_000, text: "Claimed by builder-01.".into() }],
        result: Some(StatusBlock {
            summary: "receipts".into(),
            done: "the page".into(),
            next: "none".into(),
            blockers: "one failing test".into(),
            confidence: Some("high".into()),
            tests: "12 passed, 1 failed".into(),
        }),
        tests: Some(TestCounts { passed: 12, failed: 1 }),
        preflight: None,
        parent: String::new(),
        helpers: Vec::new(),
    }
}
