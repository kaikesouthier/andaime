//! What a lease that names everything stands in the way of.

use super::*;
use crate::run::gate::select::tests::{NOW, gate, no_set, task, worker};
use crate::run::gate::select::{SelectionInput, rank_waiting, select_entries};
use andaime_store::TaskState;
use andaime_store::lease::LeasePolicy;
use std::collections::HashSet;

#[test]
fn any_lease_classification_narrows_read_only_and_empty_prefix_wildcards() {
    let research = Lease::of_task(
        &{
            let mut t = task("T-009", TaskState::Gate, &[], "normal");
            t.kind = "research".into();
            t
        },
        LeasePolicy::Optimistic,
    );
    assert!(research.read_only && !is_any_lease(&research), "read-only research has no writes and never conflicts");
    let empty = Lease::of_task(&task("T-001", TaskState::Gate, &[], "normal"), LeasePolicy::Optimistic);
    assert!(is_any_lease(&empty), "empty files is any-file");
    let wildcard = Lease::of_task(&task("T-002", TaskState::Gate, &["*.py"], "normal"), LeasePolicy::Optimistic);
    assert!(!is_any_lease(&wildcard), "an empty-prefix wildcard is not literally any file");
    let other = Lease::of_task(&task("T-003", TaskState::Gate, &["site/x"], "normal"), LeasePolicy::Optimistic);
    assert!(leases_conflict(&wildcard, &other), "Scope::overlaps stays conservative for the wildcard");
    let read_only_other =
        Lease::of_task(&task("T-010", TaskState::Gate, &["site/x"], "normal"), LeasePolicy::Optimistic);
    assert!(!leases_conflict(&research, &read_only_other), "read-only research never conflicts");
}

#[test]
fn read_only_research_entries_can_be_selected_together_and_never_conflict() {
    let mut r1 = task("T-001", TaskState::Gate, &[], "normal");
    r1.kind = "research".into();
    let mut r2 = task("T-002", TaskState::Gate, &[], "normal");
    r2.kind = "research".into();
    let tasks = vec![r1, r2];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Optimistic,
        workers: &workers,
        free_slots: &[0, 1],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let out = select_entries(&input, |_| 1);
    assert_eq!(out.picks.len(), 2, "read-only work holds no lease and never conflicts: {:?}", out.skips);
}
