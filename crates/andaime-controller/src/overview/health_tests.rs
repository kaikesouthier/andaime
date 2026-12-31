//! The numbers come from the store as they are now.

use super::gate::{GATE_RATES_LOOK_BACK_MS, GateRates, gate_rates};
use super::*;
use crate::overview::MINUTE_MS;
use crate::overview::inputs::{AgentStats, GateStats, WorkStats};
use crate::overview::issue::{HealthOverall, IssueSeverity};
use crate::overview::tests::{issue_ids, mixed, serial};
use crate::overview::thresholds::TASK_ORPHANED_MS;
use crate::run::plan::testkit::Kit;
use andaime_store::{AttemptState, EndedAttempt, TaskState, now_ms};

#[test]
fn status_text_contradicting_live_facts_is_caught() {
    let health = RunHealth {
        overall: HealthOverall::Warn,
        gate: GateStats {
            queued: 2,
            active_attempts: 0,
            cap: 1,
            oldest_wait_ms: 6 * MINUTE_MS,
            ..GateStats::default()
        },
        work: WorkStats { open_tasks: 2, gate: 2, ..WorkStats::default() },
        agents: AgentStats { total: 3, stale_working: 1, ..AgentStats::default() },
        ..RunHealth::default()
    };
    for text in ["Graph drained", "Gate backlog cleared", "The merge gate queue is empty"] {
        let why = status_contradicts_health(text, &health);
        assert!(why.is_some(), "{text}");
        assert!(why.unwrap().contains("2 tasks are still open"), "{text}");
    }
    assert!(status_contradicts_health("Spend is past today's target", &health).is_none());

    let clear_gate = RunHealth {
        gate: GateStats { cap: 1, ..GateStats::default() },
        work: WorkStats { open_tasks: 1, running: 1, ..WorkStats::default() },
        ..RunHealth::default()
    };
    assert!(status_contradicts_health("Gate backlog cleared", &clear_gate).is_none(), "the gate itself is clear");
    assert!(status_contradicts_health("Graph drained", &clear_gate).is_some(), "one task is still running");
    assert!(status_contradicts_health("Graph drained", &RunHealth::default()).is_none());
}

#[tokio::test]
async fn the_loader_reads_the_gate_queue_and_workers_and_clears_after_the_gate() {
    let kit = Kit::new().await;
    let task = kit.add_task("Wait at the gate").await;
    let gate_id = kit.ctx.store.gate_enter(kit.ctx.run_id, &task).await.unwrap();
    let now = now_ms();
    let workers = WorkerCapacity { eligible: 1, slots_free: 4, ..WorkerCapacity::default() };
    let pressure = ProviderPressure::default();
    let warn =
        load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now + 6 * MINUTE_MS)
            .await
            .unwrap();
    assert_eq!(issue_ids(&warn), [("gate_starved", IssueSeverity::Warn)]);
    assert_eq!((warn.gate.queued, warn.gate.cap, warn.gate.active_attempts), (1, 1, 0));
    assert!(warn.gate.stalled);
    let bad =
        load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now + 21 * MINUTE_MS)
            .await
            .unwrap();
    assert_eq!(issue_ids(&bad), [("gate_starved", IssueSeverity::Bad)]);

    kit.ctx.store.gate_update(gate_id, andaime_store::GateState::SentBack, &[], "nope", None).await.unwrap();
    let cleared =
        load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now + 22 * MINUTE_MS)
            .await
            .unwrap();
    assert!(!cleared.gate.stalled);
    assert!(cleared.issues.iter().all(|i| i.id != "gate_starved"), "{:?}", cleared.issues);
    // In 22 minutes it may be tomorrow.
    let today =
        load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now_ms()).await.unwrap();
    assert_eq!(today.gate.sent_back_today, 1);
}

#[test]
fn the_gates_rates_count_what_ended_in_their_windows() {
    let now = 100 * MINUTE_MS;
    let ended = |minutes_ago: i64, state, task: &str| EndedAttempt {
        task_id: task.into(),
        state,
        ended_at: now - minutes_ago * MINUTE_MS,
    };
    let all = [
        ended(1, AttemptState::Merged, "T-001"),
        ended(15, AttemptState::Merged, "T-002"),
        ended(29, AttemptState::Merged, "T-003"),
        ended(31, AttemptState::Merged, "T-004"),
        ended(2, AttemptState::SentBack, "T-005"),
        ended(3, AttemptState::Superseded, "T-005"),
        ended(4, AttemptState::Held, "T-006"),
        ended(16, AttemptState::SentBack, "T-006"),
        ended(90, AttemptState::SentBack, "T-006"),
    ];
    let rates = GateRates {
        merges_15m: 2,
        send_backs_15m: 1,
        holds_15m: 1,
        supersedes_15m: 1,
        merges_30m: 3,
        task_loop: Some(("T-005".into(), 2)),
    };
    assert_eq!(gate_rates(&all, now), rates);
    let recent: Vec<_> = all.into_iter().filter(|a| a.ended_at >= now - GATE_RATES_LOOK_BACK_MS).collect();
    assert_eq!(gate_rates(&recent, now), rates, "what ended before the look-back changes nothing");
}

/// The health read from the open tasks and the last attempts is what every task and attempt of
/// the run says, now and as the windows pass over them.
#[tokio::test]
async fn the_health_from_the_open_rows_is_the_whole_runs() {
    let kit = mixed().await;
    let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
    let tasks = store.tasks(run).await.unwrap();
    let agents = store.agents(run).await.unwrap();
    let attempts: Vec<EndedAttempt> = store
        .gate_attempts_for_run(run)
        .await
        .unwrap()
        .into_iter()
        .map(|a| EndedAttempt {
            ended_at: a.ended_at.or(a.ready_at).unwrap_or(a.created_at),
            task_id: a.task_id,
            state: a.state,
        })
        .collect();
    assert_eq!((tasks.len(), attempts.len()), (12, 5));
    let workers = WorkerCapacity { eligible: 1, slots_free: 4, ..WorkerCapacity::default() };
    let start = now_ms();
    for minutes in [0, 6, 14, 16, 29, 31, 300] {
        let now = start + minutes * MINUTE_MS;
        let health =
            load_run_health(store, run, serial(), workers.clone(), &ProviderPressure::default(), now).await.unwrap();
        let count = |state| u32::try_from(tasks.iter().filter(|t| t.state == state).count()).unwrap();
        let work = WorkStats {
            open_tasks: 12 - count(TaskState::Merged) - count(TaskState::Replaced),
            ready: count(TaskState::Ready),
            running: count(TaskState::Running),
            gate: count(TaskState::Gate),
            sent_back: count(TaskState::SentBack),
            paused: count(TaskState::Paused),
            waiting: count(TaskState::Waiting),
        };
        assert_eq!(health.work, work, "after {minutes} minutes");
        assert_eq!((work.open_tasks, work.running, work.gate), (10, 2, 3));
        let rates = gate_rates(&attempts, now);
        let gate = &health.gate;
        assert_eq!(
            (gate.merges_15m, gate.send_backs_15m, gate.holds_15m, gate.supersedes_15m, gate.merges_30m),
            (rates.merges_15m, rates.send_backs_15m, rates.holds_15m, rates.supersedes_15m, rates.merges_30m),
            "after {minutes} minutes"
        );
        let lost = tasks.iter().filter(|t| {
            let holds = |a: &AgentRow| Some(&a.id) == t.owner.as_ref() && a.task_id.as_ref() == Some(&t.id);
            t.state == TaskState::Running && now - t.updated_at >= TASK_ORPHANED_MS && !agents.iter().any(holds)
        });
        assert_eq!(health.agents.orphaned_running, u32::try_from(lost.count()).unwrap(), "after {minutes} minutes");
    }
}

#[test]
fn what_waits_because_the_gate_is_full_is_not_passed_over() {
    let task = |id: &str, kind: &str, mends: u32| TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: "A task".into(),
        kind: kind.into(),
        priority: "normal".into(),
        state: TaskState::Ready,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: andaime_store::TaskData { mends, ..andaime_store::TaskData::default() },
    };
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id: 1,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: None,
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: serde_json::json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    };
    let of = |tasks: &[TaskRow], full| PassedOver::of(tasks, &[&agent], full, 9).tasks;
    let page = [task("T-1", "build", 0)];
    assert_eq!((of(&page, false), of(&page, true)), (1, 0));
    let others = [task("T-2", "research", 0), task("T-3", "build", 4)];
    assert_eq!(of(&others, true), 2, "research lands by itself, and what is urgent is begun all the same");
}

#[tokio::test]
async fn whoever_works_and_says_nothing_is_a_warning_unless_the_run_is_paused() {
    let kit = Kit::new().await;
    let task = kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    let later = now_ms() + 60 * MINUTE_MS;
    let (pressure, workers) = (ProviderPressure::default(), WorkerCapacity::default());
    let stale = async || {
        let health = load_run_health(store, kit.ctx.run_id, serial(), workers.clone(), &pressure, later).await.unwrap();
        health.agents.stale_working
    };
    assert_eq!(stale().await, 1);
    let in_line = ProviderPressure { in_line: [("builder-01".to_owned(), 2_040_000)].into(), ..pressure.clone() };
    let health = load_run_health(store, kit.ctx.run_id, serial(), workers.clone(), &in_line, later).await.unwrap();
    assert_eq!(health.agents.stale_working, 0, "it waits for its answer, as others have the bigger share");
    store.set_run_paused(kit.ctx.run_id, true).await.unwrap();
    assert_eq!(stale().await, 0, "it rests until the owner lets the run go on");
}

/// Workers that cannot host the gate (no `repo` tool, or no ready gate sandboxes) are not
/// eligible: the effective cap and the "no eligible worker" issue count only gate-capable ones.
#[tokio::test]
async fn gate_health_counts_only_workers_that_can_host_the_gate() {
    let mut kit = Kit::new().await;
    let task = kit.add_task("Wait at the gate").await;
    kit.ctx.store.gate_enter(kit.ctx.run_id, &task).await.unwrap();
    let mut settings = (*kit.ctx.settings).clone();
    settings.gate_parallelism = 4;
    settings.gate_per_worker = 2;
    settings.sandbox = Some(crate::sandbox::SandboxPlan {
        image: crate::sandbox::DEFAULT_IMAGE.into(),
        cpus: 1.0,
        memory_mb: 1024,
        pids: 1024,
        profiles: crate::sandbox::NetProfile::built_in(),
        gate: crate::sandbox::GateSandbox::default(),
    });
    kit.ctx.settings = std::sync::Arc::new(settings);
    let caps = |repo: bool, ready: bool, gate: bool| andaime_proto::Capabilities {
        tools: if repo { vec!["repo".to_owned()] } else { vec!["shell".to_owned()] },
        sandbox: andaime_proto::SandboxCaps { ready, gate, ..Default::default() },
        slots: 4,
        ..Default::default()
    };
    let _no_repo = kit.ctx.hub.attach("w-01", caps(false, true, true));
    let _no_gate_sandbox = kit.ctx.hub.attach("w-02", caps(true, true, false));
    let later = now_ms() + 6 * MINUTE_MS;
    let health = health_with_rows(&kit.ctx, None, &[], &[], later).await.unwrap();
    assert_eq!(health.gate.cap_effective, 1, "no gate worker: one place at most, as the scheduler clamps it");
    let issue = health.issue("gate_no_worker").expect("no gate-capable worker is reported");
    assert_eq!(issue.severity, IssueSeverity::Warn);
    assert!(issue.evidence.contains(&"eligible_workers=0".to_owned()), "{:?}", issue.evidence);

    let _one = kit.ctx.hub.attach("w-03", caps(true, true, true));
    let health = health_with_rows(&kit.ctx, None, &[], &[], later).await.unwrap();
    assert_eq!(health.gate.cap_effective, 2, "one worker gives its per-worker places");
    assert!(health.issue("gate_no_worker").is_none(), "one gate-capable worker is enough");
    let starved = health.issue("gate_starved").expect("the gate waits with a worker able to run it");
    assert!(starved.detail.contains("0 of 2 attempts active"), "{}", starved.detail);

    let _two = kit.ctx.hub.attach("w-04", caps(true, true, true));
    let health = health_with_rows(&kit.ctx, None, &[], &[], later).await.unwrap();
    assert_eq!(health.gate.cap_effective, 4);
}
