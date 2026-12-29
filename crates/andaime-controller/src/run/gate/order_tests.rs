//! Who is next in the gate's line.

use super::select::{blocked_ready, choose_next};
use super::*;
use andaime_store::{GateState, TaskState};

#[test]
fn queued_entries_go_by_priority_then_what_they_unblock_then_age() {
    let task = |id: &str, state: TaskState, priority: &str, files: &[&str]| TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: String::new(),
        kind: "build".into(),
        priority: priority.into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: andaime_store::TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..Default::default() },
    };
    let entry = |id: i64, task_id: &str, state: GateState| GateRow {
        id,
        run_id: 1,
        task_id: task_id.into(),
        entered_at: 0,
        started_at: None,
        done_at: None,
        state,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    };
    let tasks = vec![
        task("T-001", TaskState::Gate, "normal", &["docs/a.md"]),
        task("T-002", TaskState::Gate, "normal", &["docs/guides/README.md"]),
        task("T-003", TaskState::Gate, "path", &["src/x.rs"]),
        task("T-004", TaskState::Ready, "normal", &["docs/guides/README.md"]),
        task("T-005", TaskState::Ready, "normal", &["docs/guides/README.md"]),
    ];
    assert_eq!(blocked_ready(&tasks[1], &tasks, andaime_store::LeasePolicy::Legacy), 2, "T-002 blocks two ready tasks");
    assert_eq!(blocked_ready(&tasks[0], &tasks, andaime_store::LeasePolicy::Legacy), 0);
    let rows = vec![
        entry(1, "T-001", GateState::Queued),
        entry(2, "T-002", GateState::Queued),
        entry(3, "T-003", GateState::Queued),
    ];
    assert_eq!(
        choose_next(rows.clone(), &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id),
        Some(3),
        "priority first"
    );
    // With the path entry gone, T-002 goes before T-001: it blocks more ready work though newer.
    let normal = vec![entry(1, "T-001", GateState::Queued), entry(2, "T-002", GateState::Queued)];
    assert_eq!(choose_next(normal.clone(), &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id), Some(2));
    // A checking entry from before a restart goes first, whatever its priority or age.
    let checking = vec![entry(1, "T-001", GateState::Checking), entry(3, "T-003", GateState::Queued)];
    assert_eq!(choose_next(checking, &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id), Some(1));
    // What builds on work that is not on main yet comes after it, whatever its priority.
    let mut stacked = tasks.clone();
    stacked[2].data.builds_on = Some("T-001".into());
    let next = |rows: Vec<GateRow>, tasks: &[TaskRow]| {
        choose_next(rows, tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id)
    };
    assert_eq!(next(vec![rows[0].clone(), rows[2].clone()], &stacked), Some(1));
    assert_eq!(next(vec![rows[2].clone()], &stacked), None, "T-001 is still on its way");
    assert_eq!(next(vec![rows[2].clone()], &stacked[1..]), Some(3), "T-001 is not open any more");
    // Equal blocking and priority falls back to the oldest entry.
    let ties = vec![entry(4, "T-002", GateState::Queued), entry(5, "T-002", GateState::Queued)];
    assert_eq!(choose_next(ties, &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id), Some(4));
}

#[test]
fn blocked_ready_counts_only_hard_blocked_ready_work() {
    let task =
        |id: &str, state: TaskState, files: &[&str], mode: andaime_store::LeaseMode, exclusive: &[&str]| TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: id.into(),
            kind: "build".into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: andaime_store::TaskData {
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                exclusive: exclusive.iter().map(|f| (*f).to_owned()).collect(),
                lease_mode: mode,
                ..Default::default()
            },
        };
    let holder = task("T-001", TaskState::Gate, &["src/**"], andaime_store::LeaseMode::Optimistic, &[]);
    let optimistic = task("T-002", TaskState::Ready, &["src/a.rs"], andaime_store::LeaseMode::Optimistic, &[]);
    let serial = task("T-003", TaskState::Ready, &["src/b.rs"], andaime_store::LeaseMode::Serial, &[]);
    let tasks = vec![holder.clone(), optimistic.clone(), serial];
    assert_eq!(
        blocked_ready(&holder, &tasks, andaime_store::LeasePolicy::Optimistic),
        1,
        "only the serial waiter is hard-blocked"
    );
    assert_eq!(
        blocked_ready(&holder, &[holder.clone(), optimistic.clone()], andaime_store::LeasePolicy::Optimistic),
        0
    );
    assert_eq!(
        blocked_ready(&holder, &tasks, andaime_store::LeasePolicy::Legacy),
        2,
        "legacy treats both as hard-blocked"
    );

    let mut resource_holder =
        task("T-004", TaskState::Gate, &["docs/**"], andaime_store::LeaseMode::Optimistic, &["resource:db"]);
    let db_writer =
        task("T-005", TaskState::Ready, &["src/b.rs"], andaime_store::LeaseMode::Optimistic, &["resource:db"]);
    let path_writer = task("T-006", TaskState::Ready, &["src/c.rs"], andaime_store::LeaseMode::Optimistic, &[]);
    let tasks = vec![resource_holder.clone(), db_writer, path_writer];
    assert_eq!(
        blocked_ready(&resource_holder, &tasks, andaime_store::LeasePolicy::Optimistic),
        1,
        "exclusive resource blocks its writers"
    );
    resource_holder.data.exclusive.clear();
    assert_eq!(blocked_ready(&resource_holder, &tasks, andaime_store::LeasePolicy::Optimistic), 0);
}
