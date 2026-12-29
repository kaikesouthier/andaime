//! A store of any version becomes one of today, once; an unknown one is refused.

use super::*;

pub(super) fn version(c: &Connection) -> u32 {
    c.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap()
}

#[test]
fn migrating_twice_changes_nothing() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
}

/// A store at `version`, with a day of usage counted per provider and model.
pub(super) fn store_at(version: u32) -> Connection {
    let c = Connection::open_in_memory().unwrap();
    for (v, step) in (1..=version).zip(MIGRATIONS) {
        c.execute_batch(step).unwrap();
        c.pragma_update(None, "user_version", v).unwrap();
    }
    c.execute_batch(
        "INSERT INTO usage_daily (day, provider, model, requests, input, output, cached)
                 VALUES ('2026-12-18', 'deepseek', 'deepseek-flash', 3, 900, 60, 600),
                        ('2026-12-18', 'driftwood', 'qwen', 40, 50000, 4000, 1.0e19);",
    )
    .unwrap();
    c
}

#[test]
fn a_newer_schema_is_refused() {
    let mut c = Connection::open_in_memory().unwrap();
    c.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
    let err = migrate(&mut c).unwrap_err();
    assert!(
        matches!(err, StoreError::NewerSchema { found, supported } if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION),
        "{err}"
    );
}

pub(super) fn index_names(c: &Connection) -> Vec<String> {
    c.prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap()
}

pub(super) fn plan(c: &Connection, sql: &str) -> String {
    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let rows: Vec<String> = st.query_map([], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect();
    rows.join("\n")
}

/// The V9 indexes still there: V17 put `tasks_by_run_list` in the place of `tasks_by_run_seq`.
pub(super) const V9_INDEXES: [&str; 17] = [
    "tasks_by_seq",
    "agents_by_run_id",
    "agents_by_worker",
    "agent_sessions_by_started",
    "events_by_kind_at",
    "events_by_subject",
    "events_notable_by_id",
    "execs_by_state_created",
    "execs_finished_by_done",
    "gate_by_task",
    "gate_by_run_id",
    "gate_by_run_done",
    "desk_cards_by_run_id",
    "desk_cards_merged",
    "notes_by_run",
    "runs_by_project",
    "egress_blocks_by_at",
];

/// A store like a run of some days: `n` tasks, 30 of them open, and the rows that come with
/// them, with the planner's statistics taken.
pub(super) fn with_statistics(n: u32) -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    c.execute_batch(&format!(
        "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at) VALUES ('w-01', 1, 'n', 'f', 't', 1);
             CREATE TEMP TABLE n AS WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
                 SELECT i FROM n;
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, data, seq)
                 SELECT printf('T-%03d', i), 1, 'c', 't',
                        CASE WHEN i % ({n} / 30) = 0 THEN iif(i % 2, 'running', 'ready') ELSE 'merged' END, i,
                        json_object('brief', hex(zeroblob(1000))), i FROM n;
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at)
                 SELECT printf('builder-%02d', i), 1, 'c', 'builder', 'idle', i FROM n WHERE i <= 70;
             INSERT INTO agent_sessions (agent_id, session, kind, started_at)
                 SELECT printf('builder-%02d', i % 70 + 1), i, 'task', i FROM n;
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at)
                 SELECT 'x' || i || '.' || j, 'w-01', 'read', '{{}}', 1, 'done', printf('builder-%02d', i % 70 + 1), i, i
                 FROM n JOIN (SELECT i AS j FROM n WHERE i <= 5);
             INSERT INTO events (at, level, kind, subject, title)
                 SELECT i, iif(i % 5, 'info', 'warn'), iif(i % 7, 'task', 'watch'), printf('T-%03d', i), 't' FROM n;
             INSERT INTO gate (run_id, task_id, entered_at, state, done_at)
                 SELECT 1, printf('T-%03d', i), i, 'merged', i FROM n;
             INSERT INTO gate_attempt (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state,
                                       checks, created_at, ended_at)
                 SELECT i, 1, printf('T-%03d', i), 1, 0, 'd', 'b', 'p', iif(i % 3, 'superseded', 'merged'),
                        hex(zeroblob(500)), i, i FROM n;
             INSERT INTO desk_cards (run_id, kind, matter, source, title, state, closed_why, created_at, updated_at)
                 SELECT 1, 'status', 'spend', 'desk', 't', iif(i % 9, 'closed', 'merged'), i, i, i FROM n;
             INSERT INTO notes (run_id, at, agent_id, title, body) SELECT 1, i, 'a', 't', 'b' FROM n;
             INSERT INTO egress_blocks (run_id, at, agent_id, exec_id, profile, allowed, blocked)
                 SELECT 1, i, 'a', 'x' || i, 'p', 1, 1 FROM n;
             DROP TABLE n;"
    ))
    .unwrap();
    crate::db::optimize(&c).unwrap();
    c
}
