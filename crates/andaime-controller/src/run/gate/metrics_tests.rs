use super::*;
use andaime_store::{AttemptState, AttemptTimings, GateAttemptRow};

fn attempt(slot: u32) -> GateAttemptRow {
    GateAttemptRow {
        id: 1,
        gate_id: 1,
        run_id: 1,
        task_id: "T-001".into(),
        attempt_no: 0,
        slot,
        worker_id: Some("w-01".into()),
        checkout_dir: "gate-attempts/demo/x".into(),
        gate_branch: "gate/T-001.1.0.x".into(),
        base_sha: None,
        task_head_sha: None,
        merged_sha: None,
        tree_sha: None,
        plan_fp: "fp".into(),
        env_tag: String::new(),
        state: AttemptState::Running,
        checks: Vec::new(),
        task_tests: None,
        sample: None,
        main_test: None,
        audits: 0,
        no_verdicts: 0,
        failures: 0,
        moves: 0,
        external_moves: 0,
        cause: String::new(),
        reason: String::new(),
        timings: AttemptTimings::default(),
        dir_clean: false,
        created_at: 0,
        started_at: None,
        ready_at: None,
        ended_at: None,
    }
}

#[test]
fn slot_table_reports_actual_active_count_and_clamped_free_slots() {
    let empty = SlotTable::from_active(&[], 2);
    assert_eq!(empty.active_count(), 0);
    assert_eq!(empty.free_slots(), [0, 1]);

    let one = SlotTable::from_active(&[attempt(0)], 2);
    assert_eq!((one.active_count(), one.used_count()), (1, 1));
    assert_eq!(one.free_slots(), [1]);

    // A slot outside the configured cap still counts as an active attempt, but occupies no
    // free slot inside 0..cap and does not make free_slots exceed the remaining room.
    let outside = SlotTable::from_active(&[attempt(5)], 2);
    assert_eq!(outside.active_count(), 1, "active_attempts is the real active row count");
    assert_eq!(outside.used_count(), 0, "no slot inside 0..cap is marked used");
    assert_eq!(outside.out_of_cap_count(), 1);
    assert_eq!(outside.free_slots(), [0], "room is cap - active, not the raw unused slots");

    // More active rows than cap: zero free slots and no panic, even with slots >= 8.
    let over = SlotTable::from_active(&[attempt(0), attempt(1), attempt(9)], 2);
    assert_eq!((over.active_count(), over.out_of_cap_count()), (3, 1));
    assert!(over.free_slots().is_empty());

    let zero = SlotTable::from_active(&[attempt(0)], 0);
    assert_eq!(zero.active_count(), 1);
    assert!(zero.free_slots().is_empty());
}

/// A quiet run settles again and again; that alone must not fill the log with metrics.
#[test]
fn a_settle_attempt_is_counted_but_is_no_news() {
    let metrics = GateMetrics::new();
    let before = metrics.version();
    metrics.record_settle_attempt();
    assert_eq!(metrics.version(), before);
    assert_eq!(metrics.snapshot(&SlotTable::default()).settle_attempts, 1);
}

#[test]
fn typed_failure_and_baseline_metrics_are_exposed() {
    let metrics = GateMetrics::new();
    metrics.record_check(true);
    metrics.record_check(false);
    metrics.record_baseline(true, false);
    metrics.record_baseline(false, true);
    metrics.record_failure_class("environment");
    metrics.record_failure_class("environment");
    metrics.record_failure_class("baseline_red_main");
    metrics.record_send_back(SendBackCause::Environment);
    metrics.record_send_back(SendBackCause::PacketInvalid);
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!((snapshot.checks_cached, snapshot.checks_run), (1, 1));
    assert_eq!((snapshot.baseline_checks, snapshot.baseline_cache_hits, snapshot.baseline_failures), (2, 1, 1));
    assert_eq!(snapshot.failures_by_class.get("environment").copied(), Some(2));
    assert_eq!(snapshot.failures_by_class.get("baseline_red_main").copied(), Some(1));
    assert_eq!((snapshot.send_backs.environment, snapshot.send_backs.packet_invalid), (1, 1));
}

#[test]
fn skip_counts_separate_hard_and_merge_risk_and_snapshot_each_pass() {
    let metrics = GateMetrics::new();
    let version = metrics.version();
    let first = [
        (1, SkipReason::LeaseOverlapInFlight),
        (2, SkipReason::LeaseOverlapInFlightMergeRisk),
        (3, SkipReason::LeaseOverlapInFlightMergeRisk),
        (4, SkipReason::HeadOfLine),
    ];
    metrics.record_selection(&first);
    assert_eq!(metrics.version(), version, "recording a selection does not bump the log version");
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!(snapshot.blocked_entries, 4);
    assert_eq!(
        (
            snapshot.blocked_now.lease_overlap,
            snapshot.blocked_now.lease_overlap_merge_risk,
            snapshot.blocked_now.head_of_line
        ),
        (1, 2, 1)
    );
    assert_eq!(snapshot.skips, snapshot.blocked_now, "cumulative and last-pass agree on the first pass");

    // A later pass replaces blocked_now but accumulates skips.
    metrics.record_selection(&[(5, SkipReason::NoWorker)]);
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!(snapshot.blocked_entries, 1);
    assert_eq!((snapshot.blocked_now.lease_overlap, snapshot.blocked_now.no_worker), (0, 1));
    assert_eq!(
        (snapshot.skips.lease_overlap, snapshot.skips.lease_overlap_merge_risk, snapshot.skips.no_worker),
        (1, 2, 1)
    );

    // Limits and batch state are exposed separately from configured values.
    metrics.set_limits(4, 3, 4, 3);
    metrics.set_batch_state(true, "waiting");
    let snapshot = metrics.snapshot(&SlotTable::from_active(&[], 3));
    assert_eq!((snapshot.configured_parallelism, snapshot.eligible_workers, snapshot.cap), (4, 3, 3));
    assert_eq!((snapshot.configured_batch_size, snapshot.effective_batch_size), (4, 3));
    assert!(snapshot.batch_waiting);
    assert_eq!(snapshot.last_batch_decision, "waiting");
}
