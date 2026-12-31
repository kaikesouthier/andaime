//! What waits is named with what it waits for.

use super::hints::BLOCKED_FOR_MS;
use super::*;
use crate::run::flow::FlowLimits;
use crate::run::overseer::digest::gate::GateQueue;
use crate::run::overseer::digest::testkit::{agent_row, task_row};
use crate::run::plan::task_line;
use crate::run::plan::testkit::Kit;
use andaime_agent::{Priority, SchedulerSnapshot, Waiting};
use andaime_store::{AgentState, LeaseMode, TaskState};
use std::collections::HashSet;

#[test]
fn liveness_lines_sort_oldest_first_quote_doing_and_mark_stale() {
    let now = 10_000_000_i64;
    let newer = agent_row("builder-01", AgentState::Thinking, Some("T-001"), "shell: pytest", now - 60_000);
    let stale = agent_row("builder-02", AgentState::Tool, Some("T-002"), "write \"a.py\"\nnext", now - 25 * 60_000);
    let queued = agent_row("builder-00", AgentState::Queued, None, "", now - 5 * 60_000);
    let mut rows = vec![(&newer, newer.updated_at), (&stale, stale.updated_at), (&queued, queued.updated_at)];
    let none = BTreeMap::new();
    let out = liveness_lines(&mut rows, &none, now, 2);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with(r#"- builder-02 [tool] on T-002, doing "write \"a.py\"\nnext""#), "{out}");
    assert!(lines[0].contains("last activity 25m00s ago") && lines[0].contains("stale"), "{out}");
    assert!(lines[1].starts_with("- builder-00 [queued], doing \"\""), "{out}");
    assert!(lines[2].starts_with("- builder-01 [thinking] on T-001, doing \"shell: pytest\""), "{out}");
    assert!(!lines[2].contains("stale"), "{out}");
    assert!(out.contains("- ... and 2 more working agents"), "{out}");

    let handed_in = agent_row("research-07", AgentState::Tool, Some("T-003"), "finish", now - 30 * 60_000);
    let out = liveness_lines(&mut [(&handed_in, handed_in.updated_at)], &none, now + 3_600_000 - 31 * 60_000, 0);
    assert!(out.contains("what it handed in: nothing to do about it") && !out.contains("stale"), "{out}");

    let waits = agent_row("builder-08", AgentState::Queued, Some("T-004"), "", now - 34 * 60_000);
    let in_line = [("builder-08".to_owned(), 34 * 60_000)].into();
    let out = liveness_lines(&mut [(&waits, waits.updated_at)], &in_line, now, 0);
    assert!(out.contains("for 34m00s in line for its next answer") && !out.contains("stale"), "{out}");
}

#[test]
fn unblocker_hints_report_idle_holders_lease_conflicts_queues_and_pauses() {
    let mut free = agent_row("builder-04", AgentState::Idle, None, "", 0);
    free.worker_id = Some("w-1".into());
    let agents = vec![
        agent_row("builder-01", AgentState::Idle, Some("T-001"), "", 0),
        agent_row("builder-02", AgentState::Paused, None, "", 0),
        agent_row("builder-03", AgentState::Stopped, None, "", 0),
        free,
    ];
    let tasks = vec![
        task_row("T-001", TaskState::Running, Some("builder-01"), &["src/**"]),
        task_row("T-002", TaskState::Ready, None, &["src/a.rs"]),
        task_row("T-003", TaskState::Ready, None, &["docs/**"]),
    ];
    let pools = vec![
        SchedulerSnapshot { pool: "zeta".into(), in_use: 0, total: 2, waiting: Vec::new() },
        SchedulerSnapshot {
            pool: "alpha".into(),
            in_use: 2,
            total: 4,
            waiting: vec![
                Waiting {
                    agent: "a".into(),
                    what: "t".into(),
                    priority: Priority::Normal,
                    unblocks: 0,
                    waited_ms: 5_000,
                },
                Waiting {
                    agent: "b".into(),
                    what: "t".into(),
                    priority: Priority::Normal,
                    unblocks: 0,
                    waited_ms: 65_000,
                },
            ],
        },
    ];
    let online: HashSet<String> = ["w-1".to_owned()].into();
    let gate =
        GateQueue { queued: 2, checking: 1, oldest_wait_ms: 125_000, oldest_task: Some("T-009".into()), max_rounds: 3 };
    let hints = Hints {
        agents: &agents,
        tasks: &tasks,
        helpers: andaime_store::HelperTotals::default(),
        working: &HashSet::new(),
        pools,
        online: &online,
        gate: &gate,
        now: 0,
        policy: andaime_store::LeasePolicy::Legacy,
        limits: &FlowLimits::default(),
    };
    let out = hints.lines();
    assert!(out.contains("- Idle agents holding a task: builder-01 on T-001."), "{out}");
    assert!(out.contains("- Ready tasks blocked by a file lease: T-002 waits on T-001's lease."), "{out}");
    assert!(!out.contains("T-003 waits"), "{out}");
    assert!(out.contains(r#"- Lease holders blocking ready work: T-001 [running] blocks 1 on "src/**"."#), "{out}");
    assert!(
        out.contains(
            "- Ready queue: 2 ready, 1 runnable, 1 blocked; reasons: lease 1, no idle agent 0, worker unavailable 0, \
             paused owner 0, working 0; idle agents online 1."
        ),
        "{out}"
    );
    assert!(out.contains("- Gate queue: 2 queued, 1 checking; oldest wait 2m05s (T-009); max rounds 3."), "{out}");
    assert!(out.contains("- Ready tasks blocked over 10m: none."), "{out}");
    let alpha = out.find("`alpha`").unwrap();
    let zeta = out.find("`zeta`").unwrap();
    assert!(alpha < zeta, "provider pools are sorted by name: {out}");
    assert!(out.contains("- Provider pool `alpha`: 2/4 streams in use, 2 waiting, longest wait 1m05s"), "{out}");
    assert!(out.contains("- Provider pool `zeta`: 0/2 streams in use, 0 waiting, longest wait 0s"), "{out}");
    assert!(out.contains("- Paused agents: 1; stopped: 1."), "{out}");
}

#[test]
fn unblocker_hints_report_long_blocked_tasks_and_an_empty_gate() {
    let mut paused = agent_row("builder-01", AgentState::Paused, None, "", 0);
    paused.worker_id = Some("w-1".into());
    let mut task = task_row("T-001", TaskState::Ready, Some("builder-01"), &["src/a.rs"]);
    task.updated_at = 1_000;
    let now = 1_000 + BLOCKED_FOR_MS + 5_000;
    let hints = Hints {
        agents: &[paused],
        tasks: &[task],
        helpers: andaime_store::HelperTotals::default(),
        working: &HashSet::new(),
        pools: Vec::new(),
        online: &HashSet::new(),
        gate: &GateQueue::default(),
        now,
        policy: andaime_store::LeasePolicy::Legacy,
        limits: &FlowLimits::default(),
    };
    let out = hints.lines();
    assert!(out.contains("- Gate queue: empty (max rounds 0)."), "{out}");
    assert!(out.contains("- Ready tasks blocked over 10m: 1 (oldest 10m05s)."), "{out}");
    assert!(
        out.contains("reasons: lease 0, no idle agent 0, worker unavailable 0, paused owner 1, working 0"),
        "{out}"
    );
}

/// The digest measured the ready queue against the default limits, not the run's own, and
/// named neither the gate's limit nor the hold for a plan among the reasons.
#[test]
fn unblocker_hints_use_the_runs_limits_and_name_the_gate_limit_and_the_holds() {
    let mut free = agent_row("builder-01", AgentState::Idle, None, "", 0);
    free.worker_id = Some("w-1".into());
    let mut held = task_row("T-009", TaskState::Ready, None, &["i/**"]);
    held.data.repair_pending = true;
    let tasks = [
        task_row("T-001", TaskState::Running, Some("b-1"), &["a/**"]),
        task_row("T-002", TaskState::Gate, Some("b-2"), &["b/**"]),
        task_row("T-003", TaskState::SentBack, Some("b-3"), &["c/**"]),
        task_row("T-004", TaskState::Ready, None, &["d/**"]),
        held,
    ];
    let lines = |limit: u32| {
        let limits = FlowLimits { gate_wip_limit: limit, gate_queue_limit: 16, ..FlowLimits::default() };
        let online = HashSet::from(["w-1".to_owned()]);
        let gate = GateQueue { queued: 1, ..GateQueue::default() };
        let hints = Hints {
            agents: std::slice::from_ref(&free),
            tasks: &tasks,
            helpers: andaime_store::HelperTotals::default(),
            working: &HashSet::new(),
            pools: Vec::new(),
            online: &online,
            gate: &gate,
            now: 0,
            policy: andaime_store::LeasePolicy::Legacy,
            limits: &limits,
        };
        hints.lines()
    };
    let full = lines(3);
    assert!(full.contains("working 0, gate limit 1, held for a plan 1; idle agents online 1."), "{full}");
    assert!(full.contains("- Held while a planner replaces or repairs them: T-009."), "{full}");
    assert!(full.contains("idle builders are normal now"), "{full}");
    let room = lines(24);
    assert!(room.contains(", held for a plan 1;") && !room.contains("gate limit"), "{room}");
    assert!(!room.contains("The gate is full"), "{room}");
}

#[tokio::test]
async fn files_beyond_an_optimistic_lease_are_called_allowed() {
    let kit = Kit::new().await;
    let id = kit.add_task("Declare the tools").await;
    let mut data = kit.ctx.store.task(&id).await.unwrap().unwrap().data;
    data.files = vec!["ci/**".into()];
    data.actual_files = vec!["ci/panel.sh".into(), "panel/app/page.tsx".into()];
    for (mode, says) in [
        (LeaseMode::Optimistic, "allowed and which the gate settles: \"panel/app/page.tsx\""),
        (LeaseMode::Serial, "; undeclared \"panel/app/page.tsx\""),
    ] {
        data.lease_mode = mode;
        kit.ctx.store.set_task_data(&id, &data).await.unwrap();
        let row = kit.ctx.store.task(&id).await.unwrap().unwrap();
        let line = task_line(&row, andaime_store::LeasePolicy::Optimistic);
        assert!(line.contains(says), "{line}");
        assert_eq!(line.contains("undeclared"), mode == LeaseMode::Serial, "{line}");
    }
}

#[tokio::test]
async fn who_writes_a_test_is_not_called_read_only() {
    let kit = Kit::new().await;
    let id = kit.add_task("Mend the test of A2").await;
    let mut row = kit.ctx.store.task(&id).await.unwrap().unwrap();
    row.kind = "research".into();
    let line = |row: &andaime_store::TaskRow| task_line(row, andaime_store::LeasePolicy::Optimistic);
    assert!(line(&row).contains("; read-only"), "{}", line(&row));
    row.data.outcome = Some("A2".into());
    assert!(line(&row).contains("; writes the test of A2, for which its agent has all it needs"), "{}", line(&row));
    assert!(!line(&row).contains("read-only"), "{}", line(&row));
}

#[tokio::test]
async fn what_builds_on_other_work_says_for_what_it_waits() {
    let kit = Kit::new().await;
    let id = kit.add_task("Give the money back").await;
    let mut row = kit.ctx.store.task(&id).await.unwrap().unwrap();
    let line = |row: &andaime_store::TaskRow| task_line(row, andaime_store::LeasePolicy::Optimistic);
    assert!(!line(&row).contains("builds on"), "{}", line(&row));
    row.data.builds_on = Some("T-7".into());
    assert!(line(&row).contains("; builds on T-7, lands after it"), "{}", line(&row));
}

#[test]
fn health_lines_carry_cause_remediation_and_the_effective_gate_cap() {
    let health = crate::overview::assess(&crate::overview::HealthInputs {
        now: 10_000_000,
        gate: crate::overview::GateStats {
            queued: 13,
            active_attempts: 1,
            cap: 5,
            cap_effective: 3,
            batch: 3,
            oldest_wait_ms: 2 * 60_000,
            ..crate::overview::GateStats::default()
        },
        workers: crate::overview::WorkerCapacity { eligible: 3, slots_free: 4, ..Default::default() },
        ..crate::overview::HealthInputs::default()
    });
    let text = health_lines(&health, 10_000_000);
    assert!(text.contains("of 3 attempts active (configured 5)"), "{text}");
    assert!(text.contains("cause: gate queue exceeds effective capacity"), "{text}");
    assert!(text.contains("remedy: [increase_gate_capacity] automatic:"), "{text}");
    assert!(text.contains("owner: add or undrain a gate-capable worker"), "{text}");
    // What is set already is said, so the owner is not asked to turn it on.
    assert!(text.contains("parallelism 5, and each worker checks at most 1 at a time, so 3 at once"), "{text}");
    assert!(text.contains("batching is on, up to 3 attempts land together"), "{text}");
}
