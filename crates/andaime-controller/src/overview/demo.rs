//! The mockup's sample run, for comparing the real panel with the design.

mod clusters;
mod outcomes;

use super::attention::{attention, link};
use super::shape::{
    Agents, At, Band, Card, CardOption, Chart, ControllerInfo, Desk, Gate, Limit, Overview, Project, Review, Slots,
    Tests, Throughput, Workers,
};
use super::{MINUTE_MS, phases};
use crate::run::results::Stamp;
use crate::run::seats::Seats;
use andaime_store::{CardKind, Level, Matter, now_ms};
use clusters::demo_clusters;
use outcomes::demo_outcomes;

/// The mockup's sample run ("hostforge · run 3"), exactly as the design shows it.
#[must_use]
pub fn demo() -> Overview {
    let start = now_ms() - (14 * 60 + 22) * MINUTE_MS;
    Overview {
        demo: true,
        project: Project {
            name: "hostforge".into(),
            subtitle: "hostforge · a full web hosting company site · run 3".into(),
            chip: "hostforge · run 3".into(),
            run: 3,
            paused: false,
            started_at: start,
            done_at: None,
            done_commit: None,
            done_summary: None,
        },
        phases: phases(&["discover", "build", "harden", "run"].map(String::from), 1),
        elapsed_ms: (14 * 60 + 22) * MINUTE_MS,
        slots: Slots {
            in_use: 58,
            total: 64,
            bulk_in_use: 55,
            bulk_total: 60,
            control_in_use: 3,
            control_total: 4,
            providers: 2,
        },
        agents: Agents { total: 160, thinking: 58, tools: 64, queued: 33, paused: 5 },
        seats: Some(Seats {
            total: 160,
            working: 141,
            free: 14,
            why: "2 goals are being built, 9 changes are being checked, nothing else is left to do".into(),
            fault: false,
        }),
        tests: Tests { passing: 412, defined: 538, last_hour: 38 },
        gate: Gate { waiting: 9, merged: 124, sent_back: 6 },
        throughput: Throughput { turns_per_min: 341, tokens_per_min: 2_100_000, cache_hit_pct: Some(81) },
        workers: Workers { online: 8, enrolled: 9, draining: 1, slots_free: 31 },
        limit: Some(Limit {
            title: "Limit right now: request rate.".into(),
            detail: "The bulk provider was cut from 12 to 6 requests a second after a burst of 429s; 30 agents wait \
                     for a request token, not for a slot."
                .into(),
            link: "/providers".into(),
        }),
        clusters: demo_clusters(),
        selected: Some("store".into()),
        attention: vec![attention(
            Level::Bad,
            "Profile eu-residential failed its health check",
            "4 agents paused, failing closed. 2 of 5 proxies time out.",
            vec![link("Open profile", "/network")],
        )],
        desk: Some(demo_desk()),
        chart: Chart {
            defined: 538,
            hours: 14.0,
            points: (0u32..)
                .zip([0, 0, 0, 6, 22, 48, 85, 130, 176, 222, 268, 315, 350, 385, 412])
                .map(|(h, v)| (f64::from(h), v))
                .collect(),
            bands: vec![Band { label: "Discover", from: 0.0, to: 3.0 }],
        },
        reviews: [
            ("14:15", "Rebalanced Billing; contract v3 published to every builder."),
            ("14:00", "No change. Storefront ahead of plan, 22 tests green this hour."),
            ("13:45", "Escalation: builder-09 and audit-03 disagreed on auth; audit wins, rule added."),
            ("13:30", "Opened Harden prep: 12 security tasks queued behind Build."),
        ]
        .into_iter()
        .map(|(at, text)| Review { at: At::Label(at), text: text.into() })
        .collect(),
        controller: ControllerInfo {
            healthy: true,
            cores: 4,
            mem_gb: Some(8),
            db: "SQLite",
            version: env!("CARGO_PKG_VERSION"),
            signed_in: "owner · token",
        },
        mesh: None,
        spend: Vec::new(),
        outcomes: Some(demo_outcomes()),
        brief: None,
        planning: None,
        shots: Vec::new(),
        results: Some(Stamp { progress: Some("demo".into()), findings: Some("demo".into()) }),
        recent: Vec::new(),
        services: Vec::new(),
        own: None,
    }
}

/// The sample run's desk: one question, one status, two items the machine handles.
fn demo_desk() -> Desk {
    let option = |key: &str, label: &str, consequence: &str, recommended, does: &str| CardOption {
        key: key.into(),
        label: label.into(),
        consequence: consequence.into(),
        recommended,
        does: does.into(),
        words: false,
    };
    let decision = Card {
        id: 7,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        title: "M0 is done. Go on into M1?".into(),
        line: String::new(),
        options: vec![
            option(
                "a",
                "Go on into M1",
                "Planning starts on M1's 40 tasks; spend stays under the cap.",
                true,
                "Tells the overseer: Go on into M1.",
            ),
            option(
                "b",
                "Stop at M0",
                "The run winds down once M0's last checks pass.",
                false,
                "Tells the overseer: Stop at M0.",
            ),
            option("c", "Pause the run", "Nothing new starts until you resume.", false, "Pauses the run"),
        ],
        details: "M0's done-test passed on main at 14:02. M1 adds the billing portal and the DNS editor.".into(),
        waiting: "Planning M1 waits; M0's hardening goes on.".into(),
        from: "desk",
        at: At::Label("14:05"),
        covered: Vec::new(),
        shots: Vec::new(),
    };
    let status = Card {
        id: 6,
        kind: CardKind::Status,
        matter: Matter::Spend,
        title: "Spend is past today's target".into(),
        line: "$2.40 of the $5.00 cap; on pace to stay under it.".into(),
        options: Vec::new(),
        details: String::new(),
        waiting: String::new(),
        from: "desk",
        at: At::Label("13:52"),
        covered: vec![attention(
            Level::Warn,
            "deepseek spend is past its daily target",
            "$2.40 of $2.00 target, cap $5.00.",
            vec![link("Open", "/providers")],
        )],
        shots: Vec::new(),
    };
    let mut paused = attention(
        Level::Warn,
        "builder-17 paused by the watchdogs",
        "Same failing test for 25 minutes; 14 edits that undo each other.",
        vec![link("Open agent", "/agents")],
    );
    paused.count = Some(2);
    Desk {
        decisions: vec![decision],
        statuses: vec![status],
        machine: 3,
        machine_items: vec![
            paused,
            attention(
                Level::Note,
                "The merge gate sent back T-212",
                "Contract test billing/invoice.spec failed on the merged tree.",
                vec![link("Open task", "/tasks")],
            ),
        ],
    }
}

#[cfg(test)]
#[path = "demo_tests.rs"]
mod tests;
