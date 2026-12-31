//! Which numbers are a fault, how bad it is, and what is said about it.

use super::*;
use crate::overview::IssueSeverity;
use crate::overview::MINUTE_MS;
use crate::overview::attention::{health_attention, health_limit};
use crate::overview::inputs::{AgentStats, GateStats, PassedOver, Standstill, WorkStats, WorkerCapacity};
use crate::overview::pressure::ProviderPressure;
use crate::overview::tests::{healthy_inputs, issue_ids};
use crate::overview::thresholds::IDLE_NO_WORK;
use crate::run::seats::Seats;

#[test]
fn a_busy_gate_with_active_attempts_is_not_stalled() {
    let inputs = HealthInputs {
        gate: GateStats {
            queued: 3,
            checking: 1,
            active_attempts: 2,
            cap: 2,
            oldest_wait_ms: 6 * MINUTE_MS,
            merges_15m: 2,
            merged_today: 5,
            ..GateStats::default()
        },
        agents: AgentStats { total: 4, thinking: 2, ..AgentStats::default() },
        work: WorkStats { open_tasks: 5, running: 2, gate: 4, ..WorkStats::default() },
        last_task_change_ms: 1000,
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    assert!(health.issues.is_empty(), "{:?}", health.issues);
    assert_eq!(health.overall, HealthOverall::Ok);
    assert!(!health.gate.stalled);
    assert!(health.healthy());
    assert_eq!(health.gate.merges_15m, 2);
}

#[test]
fn a_silent_gate_stall_is_a_warning_then_bad_and_suppressed_when_paused() {
    let mut inputs = HealthInputs {
        gate: GateStats {
            queued: 2,
            active_attempts: 0,
            cap: 2,
            oldest_wait_ms: 6 * MINUTE_MS,
            ..GateStats::default()
        },
        workers: WorkerCapacity { eligible: 2, slots_free: 8, ..WorkerCapacity::default() },
        gate_oldest_at: Some(1_000_000),
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    assert_eq!(issue_ids(&health), [("gate_starved", IssueSeverity::Warn)]);
    assert_eq!(health.overall, HealthOverall::Warn);
    assert!(health.gate.stalled);
    let issue = health.issue("gate_starved").unwrap();
    assert!(issue.detail.contains("0 of 2 attempts active"), "{}", issue.detail);
    assert!(issue.evidence.contains(&"queued=2".to_owned()), "{:?}", issue.evidence);
    assert_eq!(issue.since_ms, Some(1_000_000));

    inputs.gate.oldest_wait_ms = 21 * MINUTE_MS;
    let bad = assess(&inputs);
    assert_eq!(issue_ids(&bad), [("gate_starved", IssueSeverity::Bad)]);
    assert_eq!(bad.overall, HealthOverall::Bad);
    assert!(!bad.healthy());

    inputs.gate.queued = 5;
    inputs.gate.oldest_wait_ms = 6 * MINUTE_MS;
    assert_eq!(issue_ids(&assess(&inputs))[0].1, IssueSeverity::Bad, "a queue past the cap is bad even early");

    inputs.paused = true;
    let paused = assess(&inputs);
    assert!(paused.issues.is_empty(), "a paused run is not stalled");
    assert!(!paused.gate.stalled);
    assert_eq!(paused.overall, HealthOverall::Ok);

    inputs.paused = false;
    inputs.gate.oldest_wait_ms = 3 * MINUTE_MS;
    inputs.gate.queued = 1;
    assert!(assess(&inputs).issues.is_empty(), "under the 5 minute threshold it is not flagged");
}

/// Seen live: 18 groups failed in three hours, 12 of them on a test that failed by chance. Nothing landed, and
/// all that was said is that the gate has a backlog.
#[test]
fn a_gate_that_lands_nothing_says_what_all_fail_on() {
    let now = 600 * MINUTE_MS;
    let report = |test: &str| {
        format!(
            "The check `ci` failed on main merged with T-1, T-2 (exit code 1):\nThe lines that name the failure:\n\
             FAIL: tests/{test} (exit 1)\n  FAIL: test_case (tests.x)\n"
        )
    };
    let mut failed: Vec<(i64, String)> = Vec::new();
    for n in 1..=5 {
        let test = if n == 2 { "test_other.py" } else { "test_a5_rules.py" };
        failed.push((now - n * 10 * MINUTE_MS, report(test)));
    }
    let of = |failed: &[(i64, String)], ago: i64| Standstill::of(Some(now - ago * MINUTE_MS), failed, now);
    assert_eq!(of(&failed, 90), None, "five may be five faults");
    failed.push((now - 60 * MINUTE_MS, "It failed.\n- FAIL: tests/test_a#_rules.py (exit #)".into()));
    assert_eq!(of(&failed, 50), None, "something landed not long ago");
    assert_eq!(Standstill::of(None, &[], now), None);

    let still = of(&failed, 90).unwrap();
    let test = ("FAIL: tests/test_a5_rules.py (exit 1)".to_owned(), 5);
    assert_eq!(still, Standstill { ms: 90 * MINUTE_MS, groups: 6, tests: vec![test] });
    let mut inputs = HealthInputs { now, standstill: Some(still), ..healthy_inputs() };
    let health = assess(&inputs);
    assert_eq!(issue_ids(&health), [("gate_standstill", IssueSeverity::Warn)]);
    let said = "Nothing has landed for 1h30m: 6 groups of changes were checked since, and all failed, \
                5 of them on \"FAIL: tests/test_a5_rules.py (exit 1)\".";
    assert_eq!(health.issues[0].detail, said);
    inputs.standstill = of(&failed, 130);
    assert_eq!(assess(&inputs).issues[0].severity, IssueSeverity::Bad, "two hours are worth another word");
    inputs.paused = true;
    assert!(assess(&inputs).issues.is_empty());
}

#[test]
fn a_gate_with_no_eligible_worker_is_a_worker_issue() {
    let mut inputs = HealthInputs {
        gate: GateStats {
            queued: 2,
            active_attempts: 0,
            cap: 1,
            oldest_wait_ms: 3 * MINUTE_MS,
            ..GateStats::default()
        },
        workers: WorkerCapacity { eligible: 0, slots_free: 0, ..WorkerCapacity::default() },
        ..healthy_inputs()
    };
    let warn = assess(&inputs);
    assert_eq!(issue_ids(&warn), [("gate_no_worker", IssueSeverity::Warn)]);
    assert_eq!(warn.issues[0].subsystem, "workers");
    assert!(warn.gate.stalled);

    inputs.gate.oldest_wait_ms = 11 * MINUTE_MS;
    let bad = assess(&inputs);
    assert_eq!(issue_ids(&bad), [("gate_no_worker", IssueSeverity::Bad)]);
}

#[test]
fn gate_backlog_and_storms_are_reported_with_rates() {
    let inputs = HealthInputs {
        gate: GateStats {
            queued: 9,
            active_attempts: 1,
            cap: 1,
            oldest_wait_ms: 2 * MINUTE_MS,
            merges_15m: 0,
            send_backs_15m: 6,
            supersedes_15m: 5,
            ..GateStats::default()
        },
        task_loop: Some(("T-001".into(), 3)),
        agents: AgentStats { total: 2, tool: 1, ..AgentStats::default() },
        work: WorkStats { open_tasks: 9, running: 1, gate: 9, ..WorkStats::default() },
        last_task_change_ms: 1000,
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    let ids: Vec<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
    assert!(ids.contains(&"gate_backlog"), "{ids:?}");
    assert!(ids.contains(&"gate_task_loop"), "{ids:?}");
    assert!(ids.contains(&"gate_sendback_storm"), "{ids:?}");
    assert!(ids.contains(&"gate_supersede_storm"), "{ids:?}");
    assert!(!ids.contains(&"gate_starved"), "an active attempt is not a stalled gate");
    assert!(health.issues.iter().any(|i| i.detail.contains("merges 15m 0")), "{:?}", health.issues);
    assert_eq!(health.overall, HealthOverall::Warn);
}

/// Agents that look for files that are not there are no worker's fault, and a few attempts that
/// end without a verdict cost less than what landed meanwhile: neither is an alarm.
#[test]
fn what_a_healthy_run_does_all_day_is_no_alarm() {
    let calls = |failed, all| assess(&HealthInputs { exec_failures_15m: failed, execs_15m: all, ..healthy_inputs() });
    assert!(calls(28, 1500).issue("worker_error_storm").is_none(), "2 calls in 100");
    assert!(calls(11, 11).issue("worker_error_storm").is_none(), "too few to say");
    let storm = calls(30, 300);
    let issue = storm.issue("worker_error_storm").expect("one call in ten");
    assert!(issue.detail.starts_with("30 of 300 tool calls failed"), "{}", issue.detail);

    let workers = WorkerCapacity { short_of_disk: vec!["worker-2: 5 GB free".into()], ..healthy_inputs().workers };
    let full = assess(&HealthInputs { workers, ..healthy_inputs() });
    assert_eq!(issue_ids(&full), [("worker_disk_low", IssueSeverity::Warn)]);
    assert!(full.issues[0].detail.starts_with("worker-2: 5 GB free."), "{}", full.issues[0].detail);
    // It says what the disk runs out of: space free is no help on one that takes no more files.
    let space = andaime_proto::Load { disk_free_mb: 5 * 1024, disk_total_mb: 148 * 1024, ..Default::default() };
    assert_eq!(super::super::inputs::room_left(&space), "5 GB free");
    let files = andaime_proto::Load { disk_free_files: 353_759, disk_total_files: 9_822_208, ..space };
    assert_eq!(super::super::inputs::room_left(&files), "room for only 353 thousand more files, with 5 GB free");

    let gate = |supersedes_15m, merges_15m, batch| {
        let gate = GateStats { supersedes_15m, merges_15m, batch, cap: 3, ..GateStats::default() };
        assess(&HealthInputs { gate, ..healthy_inputs() })
    };
    assert!(gate(9, 9, 3).issue("gate_supersede_storm").is_none(), "as many landed");
    let lost = gate(10, 2, 3);
    let line = lost.issue("gate_supersede_storm").expect("far more lost than landed").remediation_line().unwrap();
    assert!(line.contains("starts again by itself") && line.contains("a worker that goes away"), "{line}");
    let line = gate(10, 2, 1).issue("gate_supersede_storm").unwrap().remediation_line().unwrap();
    assert!(line.contains("gate_batch_size above 1"), "{line}");

    // Two tasks in a gate for six, both being checked, though for long and with nothing landed.
    let slow = |queued, mins, gate_full| {
        let gate = GateStats { queued, checking: 2, active_attempts: 2, cap: 6, ..GateStats::default() };
        let gate = GateStats { oldest_wait_ms: mins * MINUTE_MS, ..gate };
        let work = WorkStats { open_tasks: 13, running: 11, gate: 2 + queued, ..WorkStats::default() };
        let health = assess(&HealthInputs { gate, work, gate_full, feeder_asks_15m: 2, ..healthy_inputs() });
        let title = health.issue("gate_backlog").map(|i| i.title.clone());
        (title, health.issue("planner_inflation").is_some())
    };
    assert_eq!(slow(0, 31, false), (None, false));
    assert_eq!(slow(0, 91, false), (Some("The merge gate is slow".into()), false));
    assert_eq!(slow(1, 31, false), (Some("The merge gate has a backlog".into()), true));
    assert_eq!(slow(0, 1, true), (None, true), "its limit of open work is reached");
}

#[test]
fn idle_agents_are_a_fault_where_outcomes_ask_for_the_work_and_there_is_some() {
    let agents = AgentStats { total: 20, idle: 18, ..AgentStats::default() };
    let work = WorkStats { open_tasks: 2, running: 2, ..WorkStats::default() };
    let inputs = HealthInputs { agents, work, ..healthy_inputs() };
    assert_eq!(issue_ids(&assess(&inputs)), [(IDLE_NO_WORK, IssueSeverity::Constrained)]);
    let steered = HealthInputs { steered: true, ..inputs };
    assert!(assess(&steered).issues.is_empty(), "nothing is left for them to do");

    let why = "2 goals are being built, 9 parts wait for the critic".to_owned();
    let seats = Seats { total: 18, working: 2, free: 16, why, fault: true };
    let idle = Some((seats, steered.now - 45 * MINUTE_MS));
    let health = assess(&HealthInputs { idle, ..steered });
    assert_eq!(issue_ids(&health), [(IDLE_NO_WORK, IssueSeverity::Warn)]);
    let says = "16 of 18 agents have been free for 45m00s: 2 goals are being built, 9 parts wait for the critic.";
    assert_eq!(health.issues[0].detail, says);
}

#[test]
fn provider_queue_pressure_is_constrained_not_a_fault() {
    let inputs = HealthInputs {
        provider: ProviderPressure {
            waiting: 4,
            streams: 2,
            in_use: 2,
            longest_wait_ms: 30_000,
            turns_per_min: Some(120),
            ..ProviderPressure::default()
        },
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    assert_eq!(issue_ids(&health), [("provider_congested", IssueSeverity::Constrained)]);
    assert_eq!(health.overall, HealthOverall::Constrained);
    assert!(health.healthy(), "provider pressure is a constraint, not a fault");

    let stalled = HealthInputs {
        provider: ProviderPressure {
            waiting: 4,
            streams: 2,
            in_use: 0,
            longest_wait_ms: 6 * 60_000,
            turns_per_min: Some(0),
            ..ProviderPressure::default()
        },
        ..healthy_inputs()
    };
    let health = assess(&stalled);
    assert_eq!(issue_ids(&health), [("provider_stalled", IssueSeverity::Warn)]);
    assert!(!health.healthy());
}

#[test]
fn idle_agents_are_flagged_when_work_waits_or_the_gate_is_backed_up() {
    let runnable = HealthInputs {
        agents: AgentStats { total: 4, idle: 2, ..AgentStats::default() },
        work: WorkStats { open_tasks: 2, ready: 2, ..WorkStats::default() },
        passed_over: PassedOver { tasks: 1, agents: 1, oldest_ms: 6 * MINUTE_MS },
        last_task_change_ms: 1000,
        ..healthy_inputs()
    };
    let health = assess(&runnable);
    assert_eq!(issue_ids(&health), [("idle_runnable", IssueSeverity::Warn)]);

    let behind_gate = HealthInputs {
        gate: GateStats {
            queued: 2,
            active_attempts: 1,
            cap: 2,
            oldest_wait_ms: 11 * MINUTE_MS,
            ..GateStats::default()
        },
        agents: AgentStats { total: 60, idle: 30, thinking: 1, ..AgentStats::default() },
        work: WorkStats { open_tasks: 2, gate: 2, ..WorkStats::default() },
        last_task_change_ms: 1000,
        gate_full: true,
        ..healthy_inputs()
    };
    let health = assess(&behind_gate);
    assert_eq!(issue_ids(&health), [("idle_behind_gate", IssueSeverity::Warn)]);
    assert!(health.issues[0].detail.contains("30 of 60 agents are idle"), "{}", health.issues[0].detail);

    // As many tasks as that wait to land: they are what the agents did last.
    let waiting = WorkStats { open_tasks: 15, gate: 15, ..WorkStats::default() };
    let landing = HealthInputs { gate_full: false, work: waiting, ..behind_gate.clone() };
    assert_eq!(issue_ids(&assess(&landing)), [("idle_behind_gate", IssueSeverity::Warn)]);

    // Two entries in a gate with room hold up nobody: there is nothing to do for the others.
    let health = assess(&HealthInputs { gate_full: false, ..behind_gate });
    assert_eq!(issue_ids(&health), [(IDLE_NO_WORK, IssueSeverity::Constrained)]);
    assert!(health.healthy() && health_limit(&health).is_none(), "said, but no fault and no banner");
}

#[test]
fn stale_idle_and_orphaned_agents_are_reported() {
    let inputs = HealthInputs {
        agents: AgentStats {
            total: 6,
            idle_with_task: 1,
            stale_working: 2,
            orphaned_running: 1,
            ..AgentStats::default()
        },
        work: WorkStats { open_tasks: 3, running: 1, ..WorkStats::default() },
        stale_sample: vec!["builder-01".into(), "builder-02".into()],
        stale_oldest_at: Some(2_000_000),
        idle_with_task_sample: vec!["builder-03 (T-003)".into()],
        orphaned_sample: vec!["T-004".into()],
        last_task_change_ms: 1000,
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    let ids: Vec<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert!(ids.contains(&"agent_stale") && ids.contains(&"agent_idle_with_task") && ids.contains(&"task_orphaned"));
    let stale = health.issue("agent_stale").unwrap();
    assert_eq!(stale.since_ms, Some(2_000_000));
    assert!(stale.detail.contains("builder-01"), "{}", stale.detail);
}

#[test]
fn no_progress_and_planner_inflation_are_flagged() {
    let stuck = HealthInputs {
        gate: GateStats { cap: 1, merges_30m: 0, ..GateStats::default() },
        work: WorkStats { open_tasks: 2, ready: 2, ..WorkStats::default() },
        last_task_change_ms: 31 * MINUTE_MS,
        ..healthy_inputs()
    };
    let health = assess(&stuck);
    assert_eq!(issue_ids(&health), [("no_progress", IssueSeverity::Warn)]);

    let inflating = HealthInputs {
        gate: GateStats {
            queued: 1,
            active_attempts: 1,
            cap: 1,
            oldest_wait_ms: 60_000,
            merges_15m: 0,
            ..GateStats::default()
        },
        agents: AgentStats { total: 1, tool: 1, ..AgentStats::default() },
        work: WorkStats { open_tasks: 1, gate: 1, ..WorkStats::default() },
        feeder_asks_15m: 2,
        last_task_change_ms: 1000,
        ..healthy_inputs()
    };
    let health = assess(&inflating);
    assert_eq!(issue_ids(&health), [("planner_inflation", IssueSeverity::Warn)]);
}

#[test]
fn health_issues_carry_cause_evidence_and_distinct_remediations() {
    let inputs = HealthInputs {
        gate: GateStats {
            queued: 2,
            active_attempts: 0,
            cap: 5,
            cap_effective: 3,
            oldest_wait_ms: 6 * MINUTE_MS,
            ..GateStats::default()
        },
        workers: WorkerCapacity { eligible: 3, slots_free: 8, ..WorkerCapacity::default() },
        gate_oldest_at: Some(1_000_000),
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    let issue = health.issue("gate_starved").unwrap();
    assert!(!issue.cause.is_empty(), "every issue names its cause");
    assert!(issue.evidence.contains(&"cap_configured=5".to_owned()), "{:?}", issue.evidence);
    assert!(issue.evidence.contains(&"cap_effective=3".to_owned()), "{:?}", issue.evidence);
    let r = issue.remediation.as_ref().unwrap();
    assert!(r.automatic.is_some() && r.owner.is_some(), "both a safe automatic action and an owner action");
    let line = issue.remediation_line().unwrap();
    assert!(line.contains("automatic:") && line.contains("owner:"), "{line}");

    // The effective cap (3, clamped to the eligible workers) is named in backlog messages.
    let backlog = HealthInputs {
        gate: GateStats {
            queued: 13,
            active_attempts: 1,
            cap: 5,
            cap_effective: 3,
            oldest_wait_ms: 2 * MINUTE_MS,
            ..GateStats::default()
        },
        agents: AgentStats { total: 2, tool: 1, ..AgentStats::default() },
        work: WorkStats { open_tasks: 13, running: 1, gate: 13, ..WorkStats::default() },
        ..healthy_inputs()
    };
    let b = assess(&backlog);
    let issue = b.issue("gate_backlog").unwrap();
    assert!(issue.detail.contains("of 3 attempts active"), "{}", issue.detail);
    assert!(issue.remediation.as_ref().unwrap().owner.as_deref().unwrap().contains("configured 5, effective 3"));
    let att = health_attention(issue);
    assert!(att.detail.contains("automatic:") && att.detail.contains("owner:"), "{}", att.detail);
    let limit = health_limit(&b).unwrap();
    assert!(limit.detail.contains("increase_gate_capacity"), "{}", limit.detail);
}

#[test]
fn provider_rate_limits_and_bad_turns_are_reported_with_clear_causes() {
    let inputs = HealthInputs {
        provider: ProviderPressure {
            rate_limited_window: 12,
            concurrency_limited_window: 6,
            quota_limited_window: 1,
            reduced_concurrency: vec!["vela (1/4)".into()],
            limited_accounts: vec!["vela".into()],
            paused_ms: 500,
            last_limit_ms_ago: Some(2_000),
            ..ProviderPressure::default()
        },
        lazy_turns_15m: 14,
        truncated_turns_15m: 9,
        bad_turns_15m: 30,
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    let issue = health.issue("provider_rate_limited").unwrap();
    assert_eq!(issue.severity, IssueSeverity::Bad, "quota plus a collapsed effective concurrency is bad");
    assert!(issue.cause.contains("rate or concurrency"));
    assert!(issue.detail.contains("vela (1/4)"), "{}", issue.detail);
    assert!(issue.evidence.iter().any(|e| e == "concurrency_limited_15m=6"));
    let r = issue.remediation.as_ref().unwrap();
    assert!(r.automatic.as_ref().unwrap().contains("effective concurrency"));
    assert!(r.owner.as_ref().unwrap().contains("shared-account quota"));
    let bad = health.issue("bad_turn_storm").unwrap();
    assert_eq!(bad.severity, IssueSeverity::Warn);
    assert!(bad.detail.contains("14 lazy") && bad.detail.contains("9 cut-off"), "{}", bad.detail);
    assert!(bad.remediation.as_ref().unwrap().automatic.is_some());

    // Telemetry applied to a pressure snapshot feeds the same issue.
    let mut p = ProviderPressure::default();
    p.apply_telemetry(&[andaime_provider::LimitTelemetry {
        account: "vela".into(),
        max_concurrency: 4,
        effective_concurrency: 1,
        rate_limited_15m: 6,
        concurrency_limited_15m: 6,
        quota_limited_15m: 0,
        overloaded_15m: 0,
        last_limit_ago_ms: Some(1_000),
    }]);
    assert_eq!(p.reduced_concurrency, ["vela (1/4)"]);
    let telemetry_health = assess(&HealthInputs { provider: p.clone(), ..healthy_inputs() });
    let full = telemetry_health.issue("provider_rate_limited").unwrap();
    assert_eq!(full.severity, IssueSeverity::Constrained, "all its places are used: no fault");
    p.overloaded_window = 3;
    let ill = assess(&HealthInputs { provider: p, ..healthy_inputs() });
    assert_eq!(ill.issue("provider_rate_limited").unwrap().severity, IssueSeverity::Warn);

    // Everything clears when the window has no limits and no collapse.
    let clean = assess(&HealthInputs { ..healthy_inputs() });
    assert!(clean.issue("provider_rate_limited").is_none() && clean.issue("bad_turn_storm").is_none());
}

#[test]
fn ghost_working_agents_are_reported() {
    let inputs = HealthInputs {
        agents: AgentStats { total: 3, thinking: 1, ghost_working: 1, ..AgentStats::default() },
        ghost_sample: vec!["builder-03".into()],
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    let issue = health.issue("agent_ghost").unwrap();
    assert_eq!(issue.severity, IssueSeverity::Warn);
    assert!(issue.detail.contains("builder-03"), "{}", issue.detail);
    assert!(issue.cause.contains("ghost"));
    assert!(issue.remediation.as_ref().unwrap().automatic.as_deref().unwrap().contains("parks"));
}
