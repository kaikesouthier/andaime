//! The questions that are asked often are answered from an index.

use super::tests::{V9_INDEXES, index_names, plan, store_at, version, with_statistics};
use super::*;

#[test]
fn a_fresh_store_has_the_lookup_indexes_and_its_queries_use_them() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    let names = index_names(&c);
    for want in V9_INDEXES {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    let cases = [
        ("SELECT id, state FROM tasks WHERE run_id = 1 ORDER BY seq", "tasks_by_run_list"),
        ("SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks", "tasks_by_seq"),
        ("SELECT id FROM agents WHERE run_id = 1 ORDER BY id", "agents_by_run_id"),
        ("SELECT id FROM agents WHERE run_id = 1 AND worker_id = 'w' ORDER BY id", "agents_by_worker"),
        ("SELECT id FROM events WHERE level <> 'info' ORDER BY id DESC LIMIT 10", "events_notable_by_id"),
        (
            "SELECT level, COUNT(*) FROM events WHERE kind = 'watch' AND at >= 1 GROUP BY level ORDER BY level",
            "events_by_kind_at",
        ),
        ("SELECT id FROM events WHERE subject = 'T-001' ORDER BY id DESC LIMIT 5", "events_by_subject"),
        ("SELECT state, reason FROM gate WHERE task_id = 'T-001' ORDER BY id DESC LIMIT 1", "gate_by_task"),
        ("SELECT id FROM gate WHERE run_id = 1 ORDER BY id DESC LIMIT 5", "gate_by_run_id"),
        ("SELECT COALESCE(SUM(state = 'merged'), 0) FROM gate WHERE run_id = 1 AND done_at >= 1", "gate_by_run_done"),
        ("SELECT id FROM desk_cards WHERE run_id = 1 ORDER BY id DESC LIMIT 5", "desk_cards_by_run_id"),
        ("SELECT id FROM desk_cards WHERE state = 'merged' AND closed_why = 'x' ORDER BY id", "desk_cards_merged"),
        ("SELECT id FROM notes WHERE run_id = 1 ORDER BY id DESC LIMIT 5", "notes_by_run"),
        ("SELECT id FROM runs WHERE project = 'p' AND ended_at IS NULL ORDER BY id DESC LIMIT 1", "runs_by_project"),
        ("SELECT id FROM execs WHERE done_at IS NOT NULL AND done_at < 100", "execs_finished_by_done"),
        (
            "SELECT requested_by, MAX(done_at) FROM execs
                 WHERE created_at >= 1 AND state = 'done' AND done_at IS NOT NULL GROUP BY requested_by",
            "execs_by_state_created",
        ),
        ("SELECT MAX(started_at) FROM agent_sessions WHERE agent_id = 'a'", "agent_sessions_by_started"),
        ("SELECT id FROM egress_blocks WHERE at < 100", "egress_blocks_by_at"),
    ];
    let stores = [(c, "a fresh store"), (with_statistics(1_500), "one with statistics")];
    for (sql, want) in cases {
        for (c, which) in &stores {
            let got = plan(c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want} on {which}, got:\n{got}");
        }
    }
}

#[test]
fn a_version_16_store_keeps_its_rows_and_gains_the_overview_indexes_through_v17() {
    let mut c = store_at(16);
    c.execute_batch(
        "INSERT INTO runs (project, started_at) VALUES ('linkshort', 7);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1), ('T-002', 1, 'c', 't', 'ready', 2, 2);",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let names = index_names(&c);
    for want in ["tasks_by_run", "tasks_by_run_list", "gate_attempt_by_run_ended", "execs_last_ok"] {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    assert!(!names.iter().any(|n| n == "tasks_by_run_seq"), "tasks_by_run_list does its work");
    let mut st = c.prepare("SELECT id FROM tasks WHERE run_id = 1 ORDER BY seq").unwrap();
    let ids: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(ids, ["T-001", "T-002"]);
}

/// The V17 indexes serve what they are for, and take no query from an index that serves it
/// better, on a fresh store, a young one and a grown one.
#[test]
fn the_overview_indexes_serve_their_queries_and_take_no_other() {
    let mut fresh = Connection::open_in_memory().unwrap();
    migrate(&mut fresh).unwrap();
    let stores = [(fresh, "fresh"), (with_statistics(60), "young"), (with_statistics(3_000), "grown")];
    let cases = [
        ("SELECT id, state FROM tasks WHERE run_id = 1 ORDER BY seq", "COVERING INDEX tasks_by_run_list (run_id=?)"),
        (
            "SELECT task_id, state, ended_at FROM gate_attempt WHERE run_id = 1 AND ended_at >= 5",
            "COVERING INDEX gate_attempt_by_run_ended (run_id=? AND ended_at>?)",
        ),
        (
            "SELECT MAX(done_at) FROM execs WHERE requested_by = 'builder-01' AND state = 'done'",
            "COVERING INDEX execs_last_ok (requested_by=?)",
        ),
        // One state of a run, or the open ones, never the run's whole list.
        (
            "SELECT data FROM tasks WHERE run_id = 1
                 AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back') ORDER BY +seq",
            "tasks_by_run (run_id=? AND state=?)",
        ),
        (
            "SELECT id FROM tasks WHERE run_id = 1 AND state = 'merged' ORDER BY updated_at DESC, seq DESC LIMIT 9",
            "COVERING INDEX tasks_by_run (run_id=? AND state=?)",
        ),
        (
            "UPDATE tasks SET state = 'ready', updated_at = 9 WHERE run_id = 1 AND state = 'waiting'
                 AND NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                                 WHERE d.task_id = tasks.id AND t.state <> 'merged')",
            "COVERING INDEX tasks_by_run (run_id=? AND state=?)",
        ),
        // The gate's own queries keep their indexes.
        (
            "SELECT checks FROM gate_attempt WHERE run_id = 1 AND state IN ('running', 'ready', 'landing') ORDER BY id",
            "gate_attempt_by_run_state (run_id=? AND state=?)",
        ),
        (
            "SELECT checks FROM gate_attempt WHERE run_id = 1 AND dir_clean = 0 AND ended_at <= 100
                 AND state IN ('merged', 'sent_back', 'held', 'superseded') ORDER BY ended_at, id LIMIT 8",
            "gate_attempt_cleanup (run_id=? AND ended_at<?)",
        ),
    ];
    for (sql, want) in cases {
        for (c, which) in &stores {
            let got = plan(c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want} on a {which} store, got:\n{got}");
        }
    }
}

#[test]
fn fresh_store_gate_cache_indexes_serve_the_queries() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    let cases = [
        ("SELECT key FROM gate_cache WHERE expires_at <= 100", "gate_cache_by_expiry"),
        ("SELECT key FROM gate_cache WHERE project = 'demo' AND run_id = 1 AND kind = 'check'", "gate_cache_by_run"),
    ];
    for (sql, want) in cases {
        let got = plan(&c, sql);
        assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
    }
}

#[test]
fn fresh_store_gate_attempt_indexes_serve_the_queries() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    let cases = [
        (
            "SELECT id FROM gate_attempt WHERE run_id = 1 AND state IN ('running', 'ready', 'landing') ORDER BY id",
            "gate_attempt_by_run_state",
        ),
        ("SELECT id FROM gate_attempt WHERE gate_id = 1 ORDER BY id", "gate_attempt_by_gate"),
        (
            "SELECT id FROM gate_attempt WHERE gate_id = 1 AND state IN ('running', 'ready', 'landing')",
            "gate_attempt_one_active",
        ),
        (
            "SELECT id FROM gate_attempt WHERE run_id = 1 AND slot = 0 AND state IN ('running', 'ready', 'landing')",
            "gate_attempt_active_slot",
        ),
        (
            "SELECT id FROM gate_attempt WHERE run_id = 1 AND state IN ('merged', 'sent_back', 'held', 'superseded')
                 AND dir_clean = 0 AND ended_at IS NOT NULL AND ended_at <= 100 ORDER BY ended_at, id LIMIT 8",
            "gate_attempt_cleanup",
        ),
        (
            "SELECT 1 FROM gate_attempt WHERE run_id = 1 AND merged_sha = 'abc' AND state IN ('landing', 'merged') LIMIT 1",
            "gate_attempt_by_merged",
        ),
        ("SELECT id FROM gate_attempt WHERE gate_id = 1 ORDER BY attempt_no DESC", "gate_attempt_by_gate_no"),
    ];
    for (sql, want) in cases {
        let got = plan(&c, sql);
        assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
    }
}

#[test]
fn fresh_store_helper_index_serves_the_queries() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    // A malformed legacy row neither breaks the index nor the queries that use it.
    c.execute_batch(
        "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq, data)
                 VALUES ('T-001', 1, 'c', 'bad', 'ready', 1, 1, 'not-json');",
    )
    .unwrap();
    let cases = [
        (
            "SELECT id, state FROM tasks
                 WHERE run_id = 1 AND json_valid(data) AND json_extract(data, '$.parent') = 'T-001' ORDER BY seq",
            "tasks_by_run_parent",
        ),
        (
            "SELECT id, state FROM tasks
                 WHERE run_id = 1 AND json_valid(data) AND json_extract(data, '$.parent') = 'T-001'
                   AND state NOT IN ('merged', 'replaced') ORDER BY seq",
            "tasks_by_run_parent",
        ),
        (
            "SELECT COUNT(*) FROM tasks
                 WHERE run_id = 1 AND json_valid(data) AND json_extract(data, '$.parent') IS NOT NULL",
            "tasks_by_run_parent",
        ),
    ];
    for (sql, want) in cases {
        let got = plan(&c, sql);
        assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
    }
}

#[test]
fn fresh_store_gate_batch_indexes_serve_the_queries() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    let cases = [
        (
            "SELECT id FROM gate_batch WHERE run_id = 1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
            "gate_batch_active",
        ),
        ("SELECT id FROM gate_batch WHERE run_id = 1 ORDER BY id LIMIT 1", "gate_batch_by_run"),
        ("SELECT id FROM gate_batch WHERE run_id = 1 AND head_sha = 'abc'", "gate_batch_by_head"),
        (
            "SELECT id FROM gate_batch WHERE run_id = 1 AND state IN ('merged', 'failed', 'superseded')
                 AND dir_clean = 0 AND ended_at <= 100 ORDER BY ended_at, id LIMIT 8",
            "gate_batch_cleanup",
        ),
        ("SELECT batch_id FROM gate_batch_entry WHERE attempt_id = 1", "gate_batch_entry_by_attempt"),
        ("SELECT batch_id FROM gate_batch_entry WHERE batch_id = 1 ORDER BY rank", "gate_batch_entry_by_rank"),
    ];
    for (sql, want) in cases {
        let got = plan(&c, sql);
        assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
    }
}

/// One run's events and calls are read and counted without going through another's.
#[test]
fn a_runs_events_and_calls_come_from_an_index() {
    let mut fresh = Connection::open_in_memory().unwrap();
    migrate(&mut fresh).unwrap();
    let stores = [(fresh, "fresh"), (with_statistics(60), "young"), (with_statistics(3_000), "grown")];
    let cases = [
        (
            "SELECT id FROM events INDEXED BY events_by_run WHERE run_id IS NULL AND TRUE ORDER BY id DESC LIMIT 5",
            "events_by_run (run_id=?)",
        ),
        (
            "SELECT id FROM events INDEXED BY events_notable_by_run WHERE run_id = 1 AND level <> 'info'
                 AND kind <> 'task' ORDER BY id DESC LIMIT 5",
            "events_notable_by_run (run_id=?)",
        ),
        (
            "SELECT level, COUNT(*) FROM events WHERE kind = 'watch' AND at >= 1 AND (run_id = 1 OR run_id IS NULL)
                 GROUP BY level ORDER BY level",
            "COVERING INDEX events_by_kind_at (kind=? AND at>?)",
        ),
        (
            "SELECT COUNT(*) FROM execs WHERE created_at >= 1 AND (run_id = 1 OR run_id IS NULL)",
            "COVERING INDEX execs_by_run (",
        ),
        (
            "SELECT id, output FROM execs INDEXED BY execs_by_created WHERE TRUE AND (run_id = 1 OR run_id IS NULL)
                 ORDER BY created_at DESC, rowid DESC LIMIT 5",
            "USING INDEX execs_by_created",
        ),
    ];
    for (sql, want) in cases {
        for (c, which) in &stores {
            let got = plan(c, sql);
            assert!(got.contains(want), "{sql}\nexpected {want} on a {which} store, got:\n{got}");
            assert!(!got.contains("TEMP B-TREE FOR ORDER BY") || sql.contains("GROUP"), "{sql}\n{got}");
        }
    }
}
