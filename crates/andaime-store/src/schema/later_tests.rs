//! What a store of a later version keeps when it is brought up to date.

use crate::schema::tests::{index_names, plan, store_at, version};
use crate::schema::{SCHEMA_VERSION, migrate};
use rusqlite::Connection;

#[test]
fn a_version_24_store_gains_usage_by_key_with_its_day_backfilled() {
    let mut c = store_at(24);
    let before: u32 = c
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'usage_by_key'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(before, 0, "a version 24 store has no usage_by_key table");
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    assert!(index_names(&c).iter().any(|n| n == "usage_by_key_by_account"));
    let rows: Vec<(String, String, String, String, String, i64)> = c
        .prepare("SELECT day, provider, key, account, model, requests FROM usage_by_key ORDER BY provider")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("2026-12-18".into(), "deepseek".into(), String::new(), String::new(), "deepseek-flash".into(), 3),
            ("2026-12-18".into(), "driftwood".into(), String::new(), String::new(), "qwen".into(), 40),
        ],
        "the legacy day is kept under an empty key and account, to be read through the provider's account"
    );
    let daily: i64 = c.query_row("SELECT SUM(requests) FROM usage_daily", [], |r| r.get(0)).unwrap();
    let by_key: i64 = c.query_row("SELECT SUM(requests) FROM usage_by_key", [], |r| r.get(0)).unwrap();
    assert_eq!(daily, by_key, "the backfilled rows add up to the day");
    let plan = plan(&c, "SELECT key, provider FROM usage_by_key WHERE day = '2026-12-18' AND account = 'acct'");
    assert!(plan.contains("usage_by_key_by_account"), "{plan}");
}

/// Version 22 only adds indexes; what each is for uses it, on a store that has its statistics.
#[test]
fn a_version_21_store_migrates_to_v22_keeping_rows_and_gaining_indexes() {
    let mut c = store_at(21);
    c.execute_batch(
        "INSERT INTO runs (id, project, phase, started_at) VALUES (1, 'p', 'build', 1);
             WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO notes (run_id, at, agent_id, task_id, title, body)
             SELECT 1, i, 'b-1', 'T-' || (i % 200), 't', 'b' || i FROM n;",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    crate::db::optimize(&c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let notes: u32 = c.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0)).unwrap();
    assert_eq!(notes, 2000);
    let cases = [
        (
            "SELECT n.id FROM notes n WHERE n.run_id = 1 AND n.task_id IN (SELECT value FROM json_each('[\"T-1\"]'))",
            "INDEX notes_by_task (run_id=? AND task_id=?)",
        ),
        (
            "SELECT 1 FROM notes WHERE run_id = 1 AND agent_id = 'b-1' AND task_id IS 'T-1' AND title = 't' AND body = 'b'",
            "INDEX notes_by_task (run_id=? AND task_id=?)",
        ),
        (
            "SELECT MAX(version) FROM proofs WHERE project = 'p' AND outcome = 'A' AND body = 'null'",
            "COVERING INDEX proofs_taken_away (project=? AND outcome=?)",
        ),
    ];
    for (sql, want) in cases {
        let got = plan(&c, sql);
        assert!(got.contains(want), "{sql}\nexpected {want}, got:\n{got}");
    }
}

#[test]
fn a_version_12_store_migrates_to_v13_keeping_gate_attempts_and_gaining_the_gate_cache() {
    let mut c = store_at(12);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'gate', 1, 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '');
             INSERT INTO gate_attempt
                 (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state, created_at)
                 VALUES (9, 1, 'T-001', 0, 0, 'gate-attempts/linkshort/9.0.x', 'gate/T-001.9.0.x', 'fp', 'running', 6);",
    )
    .unwrap();
    // A version 12 store has no gate_cache table yet.
    let before: u32 = c
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'gate_cache'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, 0);
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let names = index_names(&c);
    for want in ["gate_cache_by_expiry", "gate_cache_by_run"] {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    let table: u32 = c
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'gate_cache'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(table, 1, "the gate cache table exists");
    let entries: u32 = c.query_row("SELECT COUNT(*) FROM gate_cache", [], |r| r.get(0)).unwrap();
    assert_eq!(entries, 0, "the migration caches nothing");
    let attempt: (i64, String, String) = c
        .query_row("SELECT gate_id, task_id, state FROM gate_attempt WHERE gate_id = 9", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(attempt, (9, "T-001".into(), "running".into()), "old attempts stay untouched");
    let row: (i64, String, String) = c
        .query_row("SELECT id, task_id, state FROM gate WHERE id = 9", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(row, (9, "T-001".into(), "checking".into()));
}

#[test]
fn a_version_10_store_keeps_its_agents_through_version_11() {
    type AgentV11Row = (String, String, i64, Option<String>, String, u32, u32, String, String);
    let mut c = store_at(10);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at, worker_id, task_id, doing, turns,
                                 session, paused_reason, data)
                 VALUES ('builder-01', 1, 'build', 'builder', 'idle', 11, NULL, NULL, 'coding', 4, 2, '', '{\"k\":1}'),
                        ('builder-02', 1, 'build', 'builder', 'paused', 12, 'w-01', NULL, '', 0, 0, 'owner', '{}');",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    assert!(index_names(&c).iter().any(|n| n == "agents_by_run_origin"), "the origin index exists");
    let rows: Vec<AgentV11Row> = c
        .prepare(
            "SELECT id, state, updated_at, worker_id, doing, turns, session, paused_reason, origin
                 FROM agents ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("builder-01".into(), "idle".into(), 11, None, "coding".into(), 4, 2, String::new(), "configured".into()),
            (
                "builder-02".into(),
                "paused".into(),
                12,
                Some("w-01".into()),
                String::new(),
                0,
                0,
                "owner".into(),
                "configured".into()
            ),
        ],
        "old columns are unchanged and pre-existing rows become configured"
    );
}

#[test]
fn a_version_11_store_migrates_to_v12_keeping_gate_rows_and_progress() {
    let mut c = store_at(11);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'gate', 1, 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '');
             INSERT INTO meta (key, value) VALUES ('gate_progress.9', '{\"round\":2,\"failures\":1}');",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let names = index_names(&c);
    for want in [
        "gate_attempt_by_gate_no",
        "gate_attempt_one_active",
        "gate_attempt_active_slot",
        "gate_attempt_by_run_state",
        "gate_attempt_by_gate",
        "gate_attempt_cleanup",
        "gate_attempt_by_merged",
    ] {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    let row: (i64, String, String) = c
        .query_row("SELECT id, task_id, state FROM gate WHERE id = 9", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(row, (9, "T-001".into(), "checking".into()), "old gate rows stay untouched");
    let progress: String =
        c.query_row("SELECT value FROM meta WHERE key = 'gate_progress.9'", [], |r| r.get(0)).unwrap();
    assert!(progress.contains("\"round\":2"), "legacy progress stays until the first claim: {progress}");
    let attempts: u32 = c.query_row("SELECT COUNT(*) FROM gate_attempt", [], |r| r.get(0)).unwrap();
    assert_eq!(attempts, 0, "the migration rewrites no legacy row into an attempt");
}

#[test]
fn a_version_13_store_keeps_its_rows_and_gains_the_helper_index_through_v14() {
    let mut c = store_at(13);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq, data)
                 VALUES ('T-001', 1, 'c', 'parent', 'running', 1, 1, '{\"description\":\"p\"}'),
                        ('T-002', 1, 'c', 'helper', 'ready', 2, 2, '{\"parent\":\"T-001\"}');",
    )
    .unwrap();
    assert!(index_names(&c).iter().all(|n| n != "tasks_by_run_parent"));
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    assert!(index_names(&c).iter().any(|n| n == "tasks_by_run_parent"));
    assert_eq!(c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, u32>(0)).unwrap(), 2);
    let helper: (String, String) =
        c.query_row("SELECT id, title FROM tasks WHERE id = 'T-002'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(helper, ("T-002".into(), "helper".into()));
}

#[test]
fn a_version_14_store_migrates_to_v15_keeping_rows_and_gaining_task_claims() {
    let mut c = store_at(14);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq, data)
                 VALUES ('T-001', 1, 'c', 'parent', 'running', 1, 1, '{\"description\":\"p\",\"claims\":2}'),
                        ('T-002', 1, 'c', 'ready', 'ready', 2, 2, '{}');
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '');",
    )
    .unwrap();
    assert!(index_names(&c).iter().all(|n| n != "task_claims_active" && n != "task_claims_by_run"));
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let names = index_names(&c);
    for want in ["task_claims_active", "task_claims_by_run"] {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    let claims: u32 = c.query_row("SELECT COUNT(*) FROM task_claims", [], |r| r.get(0)).unwrap();
    assert_eq!(claims, 0, "the migration writes no claim row");
    let tasks: Vec<(String, String, String)> = c
        .prepare("SELECT id, state, data FROM tasks ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!((tasks[0].0.as_str(), tasks[0].1.as_str()), ("T-001", "running"));
    assert!(tasks[0].2.contains("\"claims\":2"), "old task data stays untouched: {}", tasks[0].2);
    let gate: (i64, String, String) = c
        .query_row("SELECT id, task_id, state FROM gate WHERE id = 9", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(gate, (9, "T-001".into(), "checking".into()));

    // The partial unique index admits only one active claim per task, any number inactive.
    c.execute_batch(
        "INSERT INTO task_claims (task_id, generation, run_id, mode, active, claimed_at)
                 VALUES ('T-001', 1, 1, 'serial', 1, 1);
             INSERT INTO task_claims (task_id, generation, run_id, mode, active, claimed_at)
                 VALUES ('T-001', 2, 1, 'serial', 0, 2);",
    )
    .unwrap();
    assert!(
        c.execute(
            "INSERT INTO task_claims (task_id, generation, run_id, mode, active, claimed_at)
                 VALUES ('T-001', 3, 1, 'serial', 1, 3)",
            []
        )
        .is_err(),
        "one active claim per task is enforced in SQL"
    );
    let plan = plan(&c, "SELECT task_id FROM task_claims WHERE run_id = 1 AND active = 1");
    assert!(plan.contains("task_claims_by_run"), "{plan}");
}

#[test]
fn a_version_15_store_migrates_to_v16_keeping_attempts_and_gaining_batches() {
    let mut c = store_at(15);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'gate', 1, 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state, checks, reason, commit_sha)
                 VALUES (9, 1, 'T-001', 5, 'checking', '[]', '', NULL);
             INSERT INTO gate_attempt
                 (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state, created_at)
                 VALUES (9, 1, 'T-001', 0, 0, 'gate-attempts/linkshort/9.0.x', 'gate/T-001.9.0.x', 'fp', 'ready', 6);",
    )
    .unwrap();
    assert!(index_names(&c).iter().all(|n| !n.starts_with("gate_batch")));
    let before: u32 = c
        .query_row("SELECT COUNT(*) FROM pragma_table_info('gate_attempt') WHERE name = 'batch_blocked'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(before, 0, "a v15 store has no batch_blocked column");
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);

    let names = index_names(&c);
    for want in [
        "gate_batch_active",
        "gate_batch_by_run",
        "gate_batch_by_head",
        "gate_batch_cleanup",
        "gate_batch_entry_by_attempt",
        "gate_batch_entry_by_rank",
    ] {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    let cols: u32 = c
        .query_row("SELECT COUNT(*) FROM pragma_table_info('gate_attempt') WHERE name = 'batch_blocked'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(cols, 1, "gate_attempt gains batch_blocked");
    let gate_cols: u32 = c
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('gate') WHERE name IN ('checks_commit_sha', 'checks_tree_sha')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(gate_cols, 2, "gate rows record the tree their checks covered");

    // Old rows are kept with the safe defaults.
    let attempt: (String, bool) = c
        .query_row("SELECT state, batch_blocked FROM gate_attempt WHERE gate_id = 9", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(attempt, ("ready".into(), false), "old attempts stay untouched and unblocked");
    let gate: (String, Option<String>, Option<String>) = c
        .query_row("SELECT state, checks_commit_sha, checks_tree_sha FROM gate WHERE id = 9", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(gate, ("checking".into(), None, None));
    assert_eq!(c.query_row("SELECT COUNT(*) FROM gate_batch", [], |r| r.get::<_, u32>(0)).unwrap(), 0);

    // Several batches are checked at once on the same main.
    for dir in ["gate-batches/linkshort/1.x", "gate-batches/linkshort/2.x"] {
        c.execute(
            "INSERT INTO gate_batch (run_id, state, base_sha, plan_fp, checkout_dir, branch, created_at)
                 VALUES (1, 'checking', 'base', 'fp', ?1, '', 1)",
            [dir],
        )
        .unwrap();
    }
}

#[test]
fn the_day_per_project_that_was_one_value_becomes_rows() {
    let days = [
        (
            r#"{"day":"2026-12-23","rows":[{"project":"shop","provider":"p","requests":2,"input":200,"output":20,"cached":120}]}"#,
            1,
        ),
        (r#"{"day":"2026-12-23","rows":[]}"#, 0),
        (r#"{"day":"2026-12-23","rows":[{"project":"shop"}]}"#, 0),
        ("{", 0),
    ];
    for (kept, rows) in days {
        let mut c = store_at(18);
        c.execute("INSERT INTO meta (key, value) VALUES ('usage.projects_today', ?1)", [kept]).unwrap();
        migrate(&mut c).unwrap();
        let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, u32>(0)).unwrap();
        assert_eq!(count("SELECT COUNT(*) FROM usage_by_project"), rows, "{kept}");
        let whole = "SELECT COUNT(*) FROM usage_by_project WHERE day = '2026-12-23' AND provider = 'p' AND model = ''
                         AND project = 'shop' AND (requests, input, output, cached) = (2, 200, 20, 120)";
        assert_eq!(count(whole), rows, "{kept}");
        assert_eq!(count("SELECT COUNT(*) FROM meta WHERE key = 'usage.projects_today'"), 0);
    }
}

fn runs_of_events(c: &Connection) -> Vec<(String, Option<i64>)> {
    let mut st = c.prepare("SELECT title, run_id FROM events ORDER BY id").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

fn event_at(c: &Connection, at: i64, kind: &str, subject: &str, title: &str) {
    c.execute(
        "INSERT INTO events (at, level, kind, subject, title) VALUES (?1, 'warn', ?2, ?3, ?4)",
        rusqlite::params![at, kind, subject, title],
    )
    .unwrap();
}

#[test]
fn a_version_18_store_keeps_everything_and_its_events_find_their_run() {
    let mut c = store_at(18);
    c.execute_batch(
        "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                 VALUES ('w-01', 1, 'n', 'f', 't', 1);
             INSERT INTO projects (id, name, created_at, updated_at) VALUES ('linkshort', 'L', 1, 1);
             -- `looked` never had work: the inline project of a controller that ran another.
             INSERT INTO runs (project, started_at) VALUES ('linkshort', 10), ('looked', 15), ('linkshort', 20);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1), ('T-002', 3, 'c', 't', 'ready', 2, 2);
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at)
                 VALUES ('builder-01', 3, 'c', 'builder', 'idle', 1), ('overseer', 3, 'center', 'overseer', 'idle', 1);
             INSERT INTO desk_cards (id, run_id, kind, matter, source, title, created_at, updated_at)
                 VALUES (4, 1, 'status', 'spend', 'desk', 't', 1, 1);
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at)
                 VALUES ('x.1', 'w-01', 'read', '{}', 1, 'done', 'builder-01', 21);",
    )
    .unwrap();
    for (at, kind, subject, title) in [
        (5, "task", "builder-01", "before any run"),
        (12, "task", "T-002", "a task's, whenever it was"),
        (12, "watch", "builder-01", "an agent's, in the run open then"),
        (22, "watch", "builder-01", "an agent's, in the next"),
        (22, "desk", "D-4", "a card's"),
        (22, "run", "linkshort", "the project's"),
        (22, "exec", "w-01", "a call that names its worker"),
        (22, "exec", "builder-01", "an agent's call"),
        (22, "worker", "w-01", "a worker's"),
        (22, "controller", "controller", "the controller's"),
        (22, "something", "else", "of a kind nobody knows"),
    ] {
        event_at(&c, at, kind, subject, title);
    }
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    assert_eq!(
        runs_of_events(&c),
        [
            ("before any run", None),
            ("a task's, whenever it was", Some(3)),
            ("an agent's, in the run open then", Some(1)),
            ("an agent's, in the next", Some(3)),
            ("a card's", Some(1)),
            ("the project's", Some(3)),
            ("a call that names its worker", Some(3)),
            ("an agent's call", Some(3)),
            ("a worker's", None),
            ("the controller's", None),
            ("of a kind nobody knows", None),
        ]
        .map(|(title, run)| (title.to_owned(), run))
    );
    let agents: Vec<String> = c
        .prepare("SELECT id FROM agents ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(agents, ["builder-01", "overseer"]);
    let project: (String, Option<String>, bool) = c
        .query_row("SELECT id, agent_prefix, wanted FROM projects", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(project, ("linkshort".into(), None, false));
    let exec: (String, Option<i64>) =
        c.query_row("SELECT id, run_id FROM execs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(exec, ("x.1".into(), None));
}

/// Agents went from one project to the next, so what names only an agent is not certain where
/// two projects worked.
#[test]
fn events_of_two_projects_find_their_run_only_where_it_is_certain() {
    let mut c = store_at(18);
    c.execute_batch(
        "INSERT INTO runs (project, started_at) VALUES ('one', 10), ('two', 20);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1), ('T-002', 2, 'c', 't', 'ready', 2, 2);",
    )
    .unwrap();
    event_at(&c, 30, "gate", "T-001", "a task's");
    event_at(&c, 30, "watch", "builder-01", "an agent's");
    event_at(&c, 30, "run", "two", "a project's");
    // By then nothing was heard of `two` for days, and `one` works on.
    let later = 3 * 86_400_000;
    event_at(&c, later, "gate", "T-001", "a task's, later");
    event_at(&c, later - 5, "watch", "builder-01", "an agent's, later");
    migrate(&mut c).unwrap();
    assert_eq!(
        runs_of_events(&c),
        [
            ("a task's", Some(1)),
            ("an agent's", None),
            ("a project's", Some(2)),
            ("a task's, later", Some(1)),
            ("an agent's, later", Some(1)),
        ]
        .map(|(title, run)| (title.to_owned(), run))
    );
}
