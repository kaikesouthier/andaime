use super::*;
use andaime_store::{AgentOrigin, GateRow, GateState, TaskData};
use serde_json::json;

fn task(id: &str, state: TaskState, kind: &str, cluster: &str) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: cluster.into(),
        title: id.into(),
        kind: kind.into(),
        priority: "normal".into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData { files: vec![format!("{id}.rs")], done_test: "true".into(), ..TaskData::default() },
    }
}

fn agent(id: &str, cluster: &str, state: AgentState, worker: Option<&str>) -> AgentRow {
    AgentRow {
        id: id.into(),
        run_id: 1,
        cluster: cluster.into(),
        role: if cluster.contains("research") { "researcher".into() } else { "builder".into() },
        state,
        updated_at: 0,
        worker_id: worker.map(str::to_owned),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: json!({}),
        origin: AgentOrigin::Configured,
    }
}

fn config(id: &str, role: &str, agents: u32) -> FlowClusterConfig {
    FlowClusterConfig { id: id.into(), role: role.into(), agents }
}

/// Seen live: thirty goals could be built, and the gate's limit of twelve let twelve begin. Later
/// again, in projects whose first wave had been begun by hand: only those with `wave_tasks` were free.
#[tokio::test]
async fn all_builders_may_be_at_work_beside_the_gate() {
    let kit = crate::run::plan::testkit::Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.clusters.iter_mut().for_each(|c| c.agents = 30);
    let limit = |settings: &RunSettings| FlowLimits::for_settings(settings).wip_limit();
    settings.pool.autoscale = false;
    let gate = FlowLimits { builders: 0, ..FlowLimits::for_settings(&settings) }.wip_limit();
    for wave_tasks in [0, 20] {
        settings.flow.wave_tasks = wave_tasks;
        settings.pool.max_extra = 8;
        settings.pool.autoscale = false;
        assert_eq!(limit(&settings), gate + 30, "those that look things up fill no gate");
        settings.pool.autoscale = true;
        assert_eq!(limit(&settings), gate + 38);
    }
    settings.flow.gate_wip_limit = 7;
    assert_eq!(limit(&settings), 7, "what the owner says holds");
}

fn snap(tasks: &[TaskRow], agents: &[AgentRow]) -> FlowSnapshot {
    let limits = FlowLimits { gate_wip_limit: 10, ..FlowLimits::default() };
    FlowSnapshot::snapshot(
        tasks,
        agents,
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
        &[],
        &[config("build", "builder", 2), config("research", "researcher", 1)],
        1_000_000,
    )
}

#[test]
fn gate_bound_excludes_research() {
    assert!(gate_bound(&task("T-1", TaskState::Ready, "build", "build")));
    assert!(!gate_bound(&task("T-2", TaskState::Ready, "research", "research")));
    assert!(is_research_role("researcher") && is_research_role("Research") && !is_research_role("builder"));
}

#[test]
fn merged_tasks_are_set_from_their_count_and_only_for_known_clusters() {
    let limits = FlowLimits::default();
    let core = FlowClusterConfig { id: "core".into(), role: "builder".into(), agents: 2 };
    let none = HashSet::new();
    let mut snap = FlowSnapshot::snapshot(&[], &[], &none, &none, LeasePolicy::Legacy, &limits, &[], &[core], 1_000);
    snap.set_merged(&[("core".into(), 7), ("gone".into(), 3)]);
    assert_eq!(snap.clusters.values().map(|c| (c.cluster.as_str(), c.merged)).collect::<Vec<_>>(), [("core", 7)]);
}

#[test]
fn snapshot_counts_every_state_including_gate_sent_back_paused_and_waiting() {
    let mut running = task("T-2", TaskState::Running, "build", "build");
    running.owner = Some("builder-01".into());
    running.data.files = vec!["run-2.rs".into()];
    let gate = task("T-3", TaskState::Gate, "build", "build");
    let sent_back = task("T-4", TaskState::SentBack, "build", "build");
    let paused = task("T-5", TaskState::Paused, "build", "build");
    let mut waiting = task("T-6", TaskState::Waiting, "build", "build");
    waiting.deps = vec!["T-2".into(), "T-3".into()];
    let mut waiting_ready_dep = task("T-7", TaskState::Waiting, "build", "build");
    waiting_ready_dep.deps = vec!["T-8".into()];
    let ready = task("T-8", TaskState::Ready, "build", "build");
    let research = task("T-9", TaskState::Ready, "research", "research");
    let merged = task("T-10", TaskState::Merged, "build", "build");
    let replaced = task("T-11", TaskState::Replaced, "build", "build");
    let sent_owner = agent("builder-02", "build", AgentState::Idle, Some("w-1"));
    let agents = vec![
        agent("builder-01", "build", AgentState::Tool, Some("w-1")),
        sent_owner,
        agent("research-01", "research", AgentState::Idle, Some("w-1")),
    ];
    let mut rows = vec![
        task("T-1", TaskState::Ready, "build", "build"),
        running,
        gate,
        sent_back,
        paused,
        waiting,
        waiting_ready_dep,
        ready,
        research,
        merged,
        replaced,
    ];
    rows[3].owner = Some("builder-02".into());
    let s = snap(&rows, &agents);
    let b = &s.clusters["build"];
    assert_eq!(b.ready, 2, "T-1 and T-8");
    assert_eq!(b.runnable, 2);
    assert_eq!(b.running, 1);
    assert_eq!(b.gate, 1);
    assert_eq!(b.sent_back, 1);
    assert_eq!(b.paused, 1);
    assert_eq!(b.waiting, 2);
    assert_eq!(b.waiting_soon, 1, "T-6 waits on T-2 running and T-3 in the gate");
    assert_eq!(b.merged, 1);
    assert_eq!(b.wip, 5, "T-1, T-8 ready + T-2 running + T-3 gate + T-4 sent back");
    assert_eq!(b.open_tasks, 8);
    assert_eq!(b.open_gate_bound, 8);
    assert_eq!(b.idle, 1, "builder-01 runs T-2; builder-02 is pinned idle; research-01 is in research");
    assert_eq!(b.idle_pinned, 1);
    assert_eq!(s.clusters["research"].open_research, 1);
    assert_eq!(s.clusters["research"].runnable, 1);
    assert_eq!(s.gate_wip, 3, "T-2 running + T-3 gate + T-4 sent back");
    assert_eq!(s.gate_wip_limit, 10);
}

fn with_files(mut t: TaskRow, files: &[&str]) -> TaskRow {
    t.data.files = files.iter().map(|f| (*f).to_owned()).collect();
    t
}

#[test]
fn ready_tasks_separate_lease_gate_paused_working_and_gate_wip_deferral() {
    let holder_gate = with_files(task("G", TaskState::Gate, "build", "build"), &["shared.rs"]);
    let mut holder_running = with_files(task("R", TaskState::Running, "build", "build"), &["run.rs"]);
    holder_running.owner = Some("builder-01".into());
    let holder_paused = with_files(task("P", TaskState::Paused, "build", "build"), &["paused.rs"]);
    let ready_gate = with_files(task("A", TaskState::Ready, "build", "build"), &["shared.rs"]);
    let ready_lease = with_files(task("B", TaskState::Ready, "build", "build"), &["run.rs"]);
    let ready_paused = with_files(task("C", TaskState::Ready, "build", "build"), &["paused.rs"]);
    let working = with_files(task("D", TaskState::Ready, "build", "build"), &["work.rs"]);
    let deferred = task("E", TaskState::Ready, "build", "build");
    let agents = vec![agent("builder-01", "build", AgentState::Idle, Some("w-1"))];
    // holder_paused only holds if a live session still works on it.
    let working_set: HashSet<String> = ["D".to_owned(), "P".to_owned()].into_iter().collect();
    let limits = FlowLimits { gate_wip_limit: 2, ..FlowLimits::default() };
    let s = FlowSnapshot::snapshot(
        &[holder_gate, holder_running, holder_paused, ready_gate, ready_lease, ready_paused, working, deferred],
        &agents,
        &working_set,
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
        &[],
        &[config("build", "builder", 1)],
        1_000_000,
    );
    let b = &s.clusters["build"];
    assert_eq!((b.blocked_gate, b.blocked_lease, b.blocked_paused, b.blocked_working), (1, 1, 1, 1));
    assert_eq!(b.blocked, 4);
    assert_eq!(b.runnable, 0, "gate WIP is already 2/2 (running + gate)");
    assert_eq!(b.deferred_gate, 1);
    assert_eq!(b.actionable_holders.len(), 1);
    assert_eq!(b.actionable_holders[0].task, "R");
    assert_eq!(b.actionable_holders[0].state, TaskState::Running);
    assert_eq!(b.actionable_holders[0].lease_rev, 0);
    // Research is never gate-deferred.
    let research = task("T-R", TaskState::Ready, "research", "research");
    let s = FlowSnapshot::snapshot(
        &[with_files(task("G", TaskState::Gate, "build", "build"), &["shared.rs"]), research],
        &agents,
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
        &[],
        &[config("build", "builder", 1), config("research", "researcher", 1)],
        1_000_000,
    );
    assert_eq!(s.clusters["research"].runnable, 1);
}

#[test]
fn work_that_may_pass_a_full_gate_asks_for_an_agent() {
    let mut tasks: Vec<TaskRow> = (1..=4).map(|i| task(&format!("G-{i}"), TaskState::Gate, "build", "build")).collect();
    let ready = |id: &str, priority: &str, mends: u32| {
        let mut t = task(id, TaskState::Ready, "build", "build");
        t.priority = priority.into();
        t.data.mends = mends;
        t
    };
    tasks.extend([ready("A", "improve", 0), ready("B", "path", 0), ready("C", "path", 0), ready("D", "normal", 1)]);
    let s = FlowSnapshot::snapshot(
        &tasks,
        &[],
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &FlowLimits { gate_wip_limit: 4, ..FlowLimits::default() },
        &[],
        &[config("build", "builder", 1)],
        1_000_000,
    );
    let b = &s.clusters["build"];
    assert_eq!(b.runnable, 3, "both on the path, of which one may begin now, and the repair");
    assert_eq!(b.deferred_gate, 2, "the small work, and the second on the path");
    assert_eq!((s.gate_wip_limit, s.gate_wip_headroom), (4, 0));
}

#[test]
fn live_idle_excludes_busy_task_holding_retired_unplaced_and_paused_agents() {
    let busy: HashSet<String> = ["busy".to_owned()].into();
    assert!(live_idle_agent(&agent("ok", "build", AgentState::Idle, Some("w-1")), &busy));
    assert!(!live_idle_agent(&agent("busy", "build", AgentState::Idle, Some("w-1")), &busy));
    assert!(!live_idle_agent(&agent("unplaced", "build", AgentState::Idle, None), &busy));
    assert!(!live_idle_agent(&agent("paused", "build", AgentState::Paused, Some("w-1")), &busy));
    let mut holding = agent("holding", "build", AgentState::Idle, Some("w-1"));
    holding.task_id = Some("T-1".into());
    assert!(!live_idle_agent(&holding, &busy));
    let mut retired = agent("retired", "build", AgentState::Stopped, Some("w-1"));
    retired.origin = AgentOrigin::Extra;
    retired.paused_reason = andaime_store::POOL_RETIRED_REASON.into();
    assert!(!live_idle_agent(&retired, &busy));
}

fn gate_row(id: i64, state: GateState, entered_at: i64, started_at: Option<i64>, done_at: Option<i64>) -> GateRow {
    GateRow {
        id,
        run_id: 1,
        task_id: format!("T-{id}"),
        entered_at,
        started_at,
        done_at,
        state,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    }
}

#[test]
fn gate_pressure_reports_queue_eta_ewma_and_saturation() {
    let now = 10_000_000;
    let rows = vec![
        gate_row(1, GateState::Merged, now - 600_000, Some(now - 590_000), Some(now - 60_000)),
        gate_row(2, GateState::Checking, now - 300_000, None, None),
        gate_row(3, GateState::Queued, now - 100_000, None, None),
    ];
    let limits = FlowLimits::default();
    let s = FlowSnapshot::snapshot(
        &[],
        &[],
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
        &rows,
        &[],
        now,
    );
    let g = &s.gate;
    assert_eq!((g.queued, g.checking, g.queue), (1, 1, 2));
    assert_eq!((g.queue_limit, g.queue_headroom), (2, 0));
    assert_eq!(g.oldest_wait_ms, 300_000);
    assert_eq!(g.ewma_round_ms, 530_000, "the one merged round took 530s");
    assert_eq!(g.eta_ms, 1_060_000, "2 entries / 1 parallelism * 530s");
    assert!(g.saturated, "queue at its limit");
    assert_eq!((g.merged_15m, g.merged_60m), (1, 1));
    assert!(!g.stalled);

    // No terminal history: ETA is zero and the queue limit still decides saturation.
    let only_waiting = &rows[1..];
    let s = FlowSnapshot::snapshot(
        &[],
        &[],
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
        only_waiting,
        &[],
        now,
    );
    assert_eq!(s.gate.ewma_round_ms, 0);
    assert_eq!(s.gate.eta_ms, 0);
    assert!(s.gate.saturated, "queue 2/2");
    let quiet =
        FlowSnapshot::snapshot(&[], &[], &HashSet::new(), &HashSet::new(), LeasePolicy::Legacy, &limits, &[], &[], now);
    assert!(!quiet.gate.saturated);
    assert_eq!(quiet.gate.queue_limit, 2);
    assert_eq!(quiet.gate.wip_limit, 3);
}

#[test]
fn repair_headroom_recovery_limits_and_repair_pending_flow() {
    let limits = FlowLimits::default();
    assert_eq!(limits.repair_headroom(), 2, "default repair headroom is max(2, parallelism)");
    assert_eq!(limits.recovery_limits().max_reissues_per_lineage, 2);
    assert_eq!(limits.recovery_limits().paused_retry_after_ms, 30_000);
    let parallel = FlowLimits { gate_parallelism: 4, ..FlowLimits::default() };
    assert_eq!(parallel.repair_headroom(), 4);
    let explicit = FlowLimits { repair_headroom: 7, max_reissues_per_lineage: 5, ..FlowLimits::default() };
    assert_eq!(explicit.repair_headroom(), 7);
    assert_eq!(explicit.recovery_limits().max_reissues_per_lineage, 5);
    let mut pending = task("T-1", TaskState::Ready, "build", "build");
    pending.data.repair_pending = true;
    let ready = task("T-2", TaskState::Ready, "build", "build");
    let s = snap(&[pending, ready], &[agent("builder-01", "build", AgentState::Idle, Some("w-1"))]);
    let b = &s.clusters["build"];
    assert_eq!((b.ready, b.runnable, b.blocked, b.repair_pending), (2, 1, 1, 1));
    assert!(b.blocked_working == 0);
}

#[test]
fn cluster_wip_cap_and_limits_derive_from_parallelism() {
    let limits = FlowLimits::default();
    assert_eq!((limits.queue_limit(), limits.wip_limit()), (2, 3));
    assert_eq!(limits.cluster_wip_limit(2), 4);
    assert_eq!(limits.cluster_wip_limit(0), u32::MAX, "no configured agents: cap disabled");
    let parallel = FlowLimits { gate_parallelism: 4, ..FlowLimits::default() };
    assert_eq!((parallel.queue_limit(), parallel.wip_limit()), (8, 12));
    let explicit = FlowLimits { gate_parallelism: 2, gate_queue_limit: 5, gate_wip_limit: 9, ..FlowLimits::default() };
    assert_eq!((explicit.queue_limit(), explicit.wip_limit()), (5, 9));
    // Batched gate: the queue limit grows with the batch factor; an explicit WIP limit still wins.
    let batched = FlowLimits { gate_parallelism: 8, gate_batch_size: 6, ..FlowLimits::default() };
    assert_eq!((batched.queue_limit(), batched.wip_limit()), (96, 104));
    let explicit_wip = FlowLimits { gate_wip_limit: 9, ..batched };
    assert_eq!((explicit_wip.queue_limit(), explicit_wip.wip_limit()), (96, 9));
    let explicit_queue = FlowLimits { gate_queue_limit: 5, ..batched };
    assert_eq!((explicit_queue.queue_limit(), explicit_queue.wip_limit()), (5, 13));
    let off = FlowLimits { cluster_wip_per_agent: 0, ..FlowLimits::default() };
    assert_eq!(off.cluster_wip_limit(5), u32::MAX);
    assert_eq!(limits.planner_turns(200), 40);
    assert_eq!(limits.planner_turns(12), 12);
}

#[tokio::test]
async fn flow_limits_from_settings_carry_the_gate_batch_and_per_worker() {
    let kit = crate::run::plan::testkit::Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.gate_parallelism = 8;
    settings.gate_batch_size = 6;
    settings.gate_per_worker = 2;
    settings.pool.autoscale = false;
    settings.flow.gate_queue_limit = 0;
    settings.flow.gate_wip_limit = 0;
    let limits = FlowLimits::for_settings(&settings);
    assert_eq!((limits.gate_parallelism, limits.batch_size(), limits.gate_per_worker), (8, 6, 2));
    assert_eq!(limits.effective_cap(), 8, "no worker count known: configured parallelism");
    assert_eq!(limits.queue_limit(), 96);
}

/// Capacity, flow and saturation count live workers by the gate scheduler's predicate: a worker
/// without `repo`, without ready gate sandboxes, or excluded is not eligible.
#[tokio::test]
async fn flow_limits_for_a_run_count_only_workers_that_can_host_the_gate() {
    let mut kit = crate::run::plan::testkit::Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.gate_parallelism = 4;
    settings.gate_batch_size = 1;
    settings.gate_per_worker = 1;
    settings.flow.target_gate_wait_ms = 1_000;
    settings.exclude_workers = vec!["w-05".into()];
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
        ..Default::default()
    };
    let _a = kit.ctx.hub.attach("w-01", caps(true, true, true));
    let _b = kit.ctx.hub.attach("w-02", caps(true, true, true));
    let _no_repo = kit.ctx.hub.attach("w-03", caps(false, true, true));
    let _no_gate_sandbox = kit.ctx.hub.attach("w-04", caps(true, true, false));
    let _excluded = kit.ctx.hub.attach("w-05", caps(true, true, true));

    let limits = FlowLimits::for_run(&kit.ctx);
    assert_eq!((limits.effective_cap(), limits.gate_parallelism), (2, 4));
    let wrong = FlowLimits::for_settings(&kit.ctx.settings);
    assert_eq!(wrong.effective_cap(), 4, "configured only: every live worker counted");

    // Three entries and a 700 ms round: with two gate workers they take two rounds (1.4 s, past
    // the 1 s target), with the four configured places they would fit one round (0.7 s).
    let now = 10_000_000;
    let rows = vec![
        gate_row(1, GateState::Merged, now - 2_000, Some(now - 1_700), Some(now - 1_000)),
        gate_row(2, GateState::Queued, now - 500, None, None),
        gate_row(3, GateState::Queued, now - 400, None, None),
        gate_row(4, GateState::Queued, now - 300, None, None),
    ];
    let snapshot = |limits: &FlowLimits| {
        FlowSnapshot::snapshot(&[], &[], &HashSet::new(), &HashSet::new(), LeasePolicy::Legacy, limits, &rows, &[], now)
    };
    let slow = snapshot(&limits);
    assert_eq!((slow.gate.effective_cap, slow.gate.eta_ms), (2, 1_400));
    assert!(slow.gate.saturated, "two places need two rounds past the target wait");
    let with_wrong_count = snapshot(&wrong);
    assert_eq!((with_wrong_count.gate.effective_cap, with_wrong_count.gate.eta_ms), (4, 700));
    assert!(!with_wrong_count.gate.saturated, "the uncapped count hid the saturation");
}

/// A healthy batched gate keeps its batch members `checking` until the batch lands: the automatic
/// queue limit and ETA must count the batch factor.
#[test]
fn batched_gate_within_in_flight_capacity_is_not_saturated_and_eta_uses_the_batch_factor() {
    let now = 10_000_000;
    let limits = FlowLimits { gate_parallelism: 8, gate_batch_size: 6, ..FlowLimits::default() };
    assert_eq!((limits.batch_size(), limits.effective_cap()), (6, 8));
    assert_eq!((limits.queue_limit(), limits.wip_limit()), (96, 104));
    let mut rows = vec![gate_row(1, GateState::Merged, now - 600_000, Some(now - 590_000), Some(now - 60_000))];
    for id in 2..=41 {
        rows.push(gate_row(id, GateState::Checking, now - 300_000, Some(now - 290_000), None));
    }
    for id in 42..=44 {
        rows.push(gate_row(id, GateState::Queued, now - 100_000, None, None));
    }
    let tasks: Vec<TaskRow> = (1..=43).map(|n| task(&format!("T-{n}"), TaskState::Gate, "build", "build")).collect();
    let snapshot = |limits: &FlowLimits| {
        FlowSnapshot::snapshot(
            &tasks,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
            limits,
            &rows,
            &[],
            now,
        )
    };
    let s = snapshot(&limits);
    let g = &s.gate;
    assert_eq!((g.queued, g.checking, g.queue), (3, 40, 43));
    assert_eq!((g.queue_limit, g.queue_headroom), (96, 53));
    assert_eq!((g.parallelism, g.effective_cap, g.batch_size), (8, 8, 6));
    assert_eq!((g.wip, g.wip_limit, g.wip_headroom), (43, 104, 61));
    assert_eq!(g.ewma_round_ms, 530_000);
    assert_eq!(g.eta_ms, 530_000, "43 entries fit one round of 8 places x batch 6");
    assert!(!g.saturated, "checking batch members are in flight, not queue saturation");

    // With batching off the same 43 entries still trip the old 16-entry limit and a six-round ETA.
    let unbatched = FlowLimits { gate_parallelism: 8, ..FlowLimits::default() };
    let old = snapshot(&unbatched);
    assert_eq!(old.gate.queue_limit, 16);
    assert_eq!(old.gate.eta_ms, 6 * 530_000);
    assert!(old.gate.saturated);

    // Effective cap from eligible workers caps ETA throughput: 2 workers x 1 per worker = 2 places,
    // 2 x 6 = 12 entries per round, so 43 entries take 4 rounds and pass the 30-minute target wait.
    let capped = limits.with_eligible_workers(2);
    assert_eq!((capped.effective_cap(), capped.queue_limit(), capped.wip_limit()), (2, 96, 104));
    let slow = snapshot(&capped);
    assert_eq!(slow.gate.effective_cap, 2);
    assert_eq!(slow.gate.eta_ms, 4 * 530_000);
    assert!(slow.gate.saturated, "ETA past target wait with two places");

    // Two attempts per worker gives 4 places: two rounds, under the target wait again.
    let four = FlowLimits { gate_per_worker: 2, ..limits }.with_eligible_workers(2);
    let quick = snapshot(&four);
    assert_eq!(quick.gate.effective_cap, 4);
    assert_eq!(quick.gate.eta_ms, 2 * 530_000);
    assert!(!quick.gate.saturated);
}
