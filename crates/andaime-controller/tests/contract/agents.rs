//! Samples of the Agents page, of a transcript and of a worker's window.

use crate::golden::NOW;
use andaime_controller::run::api::{
    AgentCounts, AgentDetail, AgentRow, AgentsPage, BadKindCount, BadTurns, LastCall, Layer, StatusBlock, Streams,
};
use andaime_controller::run::live::LiveTurn;
use andaime_controller::run::window::{
    CallEntry, Entry, EntryRole, PictureEntry, Transcript, WorkerAgent, WorkerWindow,
};
use andaime_core::StreamEvent;
use andaime_store::AgentState;

fn agent_row() -> AgentRow {
    AgentRow {
        id: "builder-01".into(),
        role: "Builder".into(),
        cluster: "Storefront".into(),
        cluster_id: "store".into(),
        state: AgentState::Tool,
        doing: "cargo test -p demo (0m 12s)".into(),
        worker: Some("w-01".into()),
        network: "direct".into(),
        turns: 14,
        task: Some("T-001".into()),
    }
}

pub(super) fn agents_page() -> AgentsPage {
    AgentsPage {
        counts: AgentCounts { all: 1, thinking: 0, tool: 1, queued: 0, paused: 0, idle: 0 },
        streams: Streams { in_use: 1, total: 4 },
        workers: 1,
        agents: vec![agent_row()],
    }
}

pub(super) fn agent_detail() -> AgentDetail {
    AgentDetail {
        row: agent_row(),
        model: "qwen-3.8-max".into(),
        paused_reason: String::new(),
        status: Some(StatusBlock {
            summary: "the checkout page".into(),
            done: "cart and pricing".into(),
            next: "receipts".into(),
            blockers: String::new(),
            confidence: Some("medium".into()),
            tests: "12 passed, 1 failed".into(),
        }),
        layers: vec![
            Layer { name: "charter".into(), note: "always".into(), tokens: 900 },
            Layer { name: "role".into(), note: "always".into(), tokens: 700 },
            Layer { name: "playbook".into(), note: "project".into(), tokens: 300 },
            Layer { name: "packet".into(), note: "task".into(), tokens: 400 },
            Layer { name: "live".into(), note: "session".into(), tokens: 2_100 },
        ],
        context_window: 128_000,
        last_call: Some(LastCall {
            tool: "shell".into(),
            command: "cargo test -p demo".into(),
            output: "test result: FAILED. 12 passed; 1 failed".into(),
            exit_code: Some(101),
            is_error: true,
            running: false,
            worker: "w-01".into(),
            at: NOW - 5_000,
        }),
        network_detail: "direct: the worker's own connection".into(),
        bad_turns: BadTurns {
            today: 2,
            kinds: vec![BadKindCount { label: "empty reply".into(), n: 2 }],
            fixed: 1,
            parked: 0,
        },
    }
}

pub(super) fn transcript() -> Transcript {
    let mut live = LiveTurn::new(2, NOW - 2_000);
    live.apply(&StreamEvent::ReasoningDelta { text: "Checking the failing test.".into() });
    live.apply(&StreamEvent::TextDelta { text: "Running the suite.".into() });
    live.apply(&StreamEvent::ToolCallStart { index: 0, id: "c2".into(), name: "shell".into() });
    live.apply(&StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"command":"cargo test"}"#.into() });
    let entry = |seq: i64, at: Option<i64>, role: EntryRole, title: &str, folded: bool, text: &str| Entry {
        seq,
        at,
        role,
        title: title.into(),
        folded,
        text: text.into(),
        reasoning: None,
        calls: Vec::new(),
        call_id: None,
        tool: None,
        pictures: Vec::new(),
    };
    Transcript {
        agent: "builder-01".into(),
        role: "Builder".into(),
        session: 2,
        kind: "task".into(),
        task: Some("T-001".into()),
        state: AgentState::Thinking,
        doing: "Running the suite (0m 05s)".into(),
        mid_turn: true,
        ended: String::new(),
        started_at: Some(NOW - 300_000),
        skipped: 0,
        entries: vec![
            entry(-1, None, EntryRole::System, "System prompt", true, "You are a builder."),
            entry(0, Some(NOW - 300_000), EntryRole::User, "Task packet", true, "Build the checkout page."),
            Entry {
                reasoning: Some("Read the test first.".into()),
                calls: vec![CallEntry {
                    id: "c1".into(),
                    name: "shell".into(),
                    arguments: r#"{"command":"pwd"}"#.into(),
                }],
                ..entry(1, Some(NOW - 295_000), EntryRole::Assistant, "", false, "Let me check.")
            },
            Entry {
                call_id: Some("c1".into()),
                tool: Some("shell".into()),
                pictures: vec![PictureEntry {
                    file: format!("{}.jpg", "0a".repeat(32)),
                    label: "/checkout at 375 px, light".into(),
                }],
                ..entry(2, Some(NOW - 294_000), EntryRole::Tool, "", false, "/workspace/task")
            },
        ],
        live: Some(live),
    }
}

pub(super) fn worker_window() -> WorkerWindow {
    WorkerWindow {
        id: "w-01".into(),
        name: "worker-01".into(),
        state: "online",
        facts: vec![
            "linux x86_64".into(),
            "8 CPUs".into(),
            "16 GB".into(),
            "4 slots".into(),
            "container".into(),
            "sandboxes".into(),
            "heavy".into(),
        ],
        running: 2,
        slots: 4,
        agents: vec![WorkerAgent {
            id: "builder-01".into(),
            role: "Builder".into(),
            state: AgentState::Tool,
            doing: "cargo test -p demo (0m 12s)".into(),
            task: Some("T-001".into()),
            task_title: "Checkout page".into(),
            since: Some(NOW - 300_000),
        }],
    }
}
