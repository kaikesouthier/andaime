use super::*;
use andaime_store::GateCheck;

#[test]
fn gate_rows_fill_every_column_and_number_the_line() {
    let row = |id, task: &str, state, checks: Vec<GateCheck>| andaime_store::GateRow {
        id,
        run_id: 1,
        task_id: task.into(),
        entered_at: 10,
        started_at: Some(20),
        done_at: Some(30),
        state,
        checks,
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    };
    let check = |name: &str, state: &str| GateCheck { name: name.into(), state: state.into(), ..GateCheck::default() };
    let columns = vec!["Build".to_owned(), "Unit".to_owned(), "Audit lens".to_owned()];
    let titles: HashMap<&str, &str> = [("T-001", "Checkout")].into_iter().collect();
    let checking = row(1, "T-001", GateState::Checking, vec![check("Build", "pass"), check("Unit", "running")]);
    let first = row(2, "T-002", GateState::Queued, vec![]);
    let second = row(3, "T-003", GateState::Queued, vec![]);
    let line = vec![checking.clone(), first, second.clone()];
    let g = gate_row(&checking, &columns, &titles, &line);
    assert_eq!(g.checks, [CheckState::Pass, CheckState::Running, CheckState::Waiting]);
    assert_eq!((g.title.as_str(), g.at, g.position), ("Checkout", Some(20), None));
    let q = gate_row(&second, &columns, &titles, &line);
    assert_eq!((q.position, q.at, q.checks[0]), (Some(2), None, CheckState::Queued));
    let sent = row(4, "T-004", GateState::SentBack, vec![check("Build", "fail")]);
    let s = gate_row(&sent, &columns, &titles, &line);
    assert_eq!((s.checks[0], s.checks[1], s.at), (CheckState::Fail, CheckState::Skipped, Some(30)));
}

#[test]
fn cached_and_sharded_checks_keep_one_column_per_configured_check() {
    let columns = vec!["Build".to_owned(), "Unit".to_owned(), "Audit lens".to_owned()];
    let shards = vec![
        GateCheck { name: "unit-1".into(), state: "pass".into(), ..GateCheck::default() },
        GateCheck { name: "unit-2".into(), state: "pass".into(), ..GateCheck::default() },
    ];
    let checks = vec![
        GateCheck { name: "Build".into(), state: "pass".into(), ..GateCheck::default() },
        GateCheck {
            name: "Unit".into(),
            state: "pass".into(),
            cached: true,
            shards,
            duration_ms: Some(5),
            ..GateCheck::default()
        },
    ];
    let row = andaime_store::GateRow {
        id: 1,
        run_id: 1,
        task_id: "T-001".into(),
        entered_at: 10,
        started_at: Some(20),
        done_at: Some(30),
        state: GateState::Merged,
        checks,
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    };
    let titles: HashMap<&str, &str> = [("T-001", "Checkout")].into_iter().collect();
    let line = vec![row.clone()];
    let g = gate_row(&row, &columns, &titles, &line);
    assert_eq!(g.checks, [CheckState::Pass, CheckState::Pass, CheckState::Skipped]);
    assert_eq!(g.checks.len(), columns.len(), "one column per configured check plus the audit lens");
    // A shard name is not a column: it neither fills nor shifts the configured columns.
    let with_shard = vec!["Build".to_owned(), "Unit".to_owned(), "unit-1".to_owned(), "Audit lens".to_owned()];
    let g = gate_row(&row, &with_shard, &titles, &line);
    assert_eq!(
        g.checks,
        [CheckState::Pass, CheckState::Pass, CheckState::Skipped, CheckState::Skipped],
        "the shard child stays under its parent check"
    );
}
