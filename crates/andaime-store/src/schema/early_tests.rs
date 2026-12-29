//! What a store of the first versions keeps when it is brought up to date.

use super::*;
use crate::schema::tests::{V9_INDEXES, index_names, store_at, version};
use crate::schema::{SCHEMA_VERSION, migrate};
use rusqlite::Connection;

#[test]
fn a_version_1_store_keeps_its_rows_through_version_2() {
    let mut c = Connection::open_in_memory().unwrap();
    c.execute_batch(V1).unwrap();
    c.pragma_update(None, "user_version", 1).unwrap();
    c.execute_batch(
        "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES ('a', 1, 'c', 'builder', 'idle', 1);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('T-001', 1, 'c', 't', 'ready', 1);",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let (turns, doing): (u32, String) =
        c.query_row("SELECT turns, doing FROM agents WHERE id = 'a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((turns, doing.as_str()), (0, ""));
    let (kind, priority): (String, String) =
        c.query_row("SELECT kind, priority FROM tasks WHERE id = 'T-001'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((kind.as_str(), priority.as_str()), ("build", "normal"));
}

#[test]
fn a_version_3_store_keeps_its_execs_through_version_4() {
    let mut c = Connection::open_in_memory().unwrap();
    for (v, step) in (1..).zip([V1, V2, V3]) {
        c.execute_batch(step).unwrap();
        c.pragma_update(None, "user_version", v).unwrap();
    }
    c.execute_batch(
        "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at) VALUES ('w-01', 1, 'a', 'fp', 't', 1);
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, created_at)
                 VALUES ('x_1', 'w-01', 'shell', '{}', 5, 'queued', 1);",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let sandbox: Option<String> = c.query_row("SELECT sandbox FROM execs WHERE id = 'x_1'", [], |r| r.get(0)).unwrap();
    assert_eq!(sandbox, None, "an exec from before runs as it was asked: as the worker");
    let n: u32 = c.query_row("SELECT COUNT(*) FROM egress_blocks", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}

#[test]
fn version_3_and_4_stores_keep_their_usage_through_version_5() {
    for from in [3, 4] {
        let mut c = store_at(from);
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let daily: Vec<(String, i64)> = c
            .prepare("SELECT provider, requests FROM usage_daily ORDER BY provider")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(daily, [("deepseek".to_owned(), 3), ("driftwood".to_owned(), 40)], "from {from}");
        // The rows counted before are moved over as they are, damage included, as no one's.
        let moved = c
            .query_row(
                "SELECT COUNT(*), SUM(requests), SUM(cached) FROM usage_by_role
                     WHERE day = '2026-12-18' AND role = 'unattributed'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?)),
            )
            .unwrap();
        assert_eq!((moved.0, moved.1), (2, 43), "from {from}");
        assert!(moved.2 >= 1.0e19, "from {from}");
    }
}

/// V7 reads and writes only `runs`, so it holds from V4 (before the usage per role) as from
/// V5 and V6.
#[test]
fn version_4_to_6_stores_keep_their_runs_through_version_7_not_done() {
    for from in [4, 5, 6] {
        let mut c = store_at(from);
        c.execute_batch(
            "INSERT INTO runs (project, started_at, phase, paused) VALUES ('linkshort', 7, 'build', 1);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('T-001', 1, 'c', 't', 'merged', 1);",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let run = c
            .query_row(
                "SELECT project, started_at, phase, paused, ended_at, done_at, done_commit, done_summary FROM runs",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            run,
            ("linkshort".into(), 7, "build".into(), true, None, None, None, None),
            "from {from}: a run from before is kept, and is not done"
        );
        c.execute("UPDATE runs SET done_at = 9, done_commit = 'abc', done_summary = '2 tests passed'", []).unwrap();
    }
}

/// V8 only adds the desk's table: a V7 store keeps its runs and events, and gets an empty desk.
#[test]
fn a_version_7_store_gets_an_empty_desk_through_version_8() {
    let mut c = store_at(7);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase, done_at) VALUES ('linkshort', 7, 'build', 9);
             INSERT INTO events (at, level, kind, title) VALUES (8, 'warn', 'budget', 'deepseek spend is past its daily target');",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let (project, done_at): (String, i64) =
        c.query_row("SELECT project, done_at FROM runs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((project.as_str(), done_at), ("linkshort", 9));
    let events: u32 = c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
    assert_eq!(events, 1);
    let cards: u32 = c.query_row("SELECT COUNT(*) FROM desk_cards", [], |r| r.get(0)).unwrap();
    assert_eq!(cards, 0);
    c.execute(
        "INSERT INTO desk_cards (run_id, kind, matter, source, title, created_at, updated_at)
             VALUES (1, 'decision', 'scope', 'overseer', 'Go past M0?', 10, 10)",
        [],
    )
    .unwrap();
    let (state, options): (String, String) =
        c.query_row("SELECT state, options FROM desk_cards", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((state.as_str(), options.as_str()), ("open", "[]"));
}

#[test]
fn notes_are_searchable() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    c.execute_batch(
        "INSERT INTO runs (project, started_at) VALUES ('p', 1);
             INSERT INTO notes (run_id, at, agent_id, title, body) VALUES (1, 1, 'a', 'Database layout', 'links live in links.json');
             INSERT INTO notes (run_id, at, agent_id, title, body) VALUES (1, 1, 'a', 'Other', 'nothing here');",
    )
    .unwrap();
    let n: u32 = c.query_row("SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'links'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    c.execute("DELETE FROM notes WHERE title = 'Database layout'", []).unwrap();
    let n: u32 = c.query_row("SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'links'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0, "the index follows deletes");
}

type DeskCardCols = (String, Option<String>, String, Option<String>, Option<String>);

const V10_INDEXES: [&str; 9] = [
    "projects_by_state",
    "users_by_role",
    "project_members_by_user",
    "invitations_by_project",
    "audit_by_at",
    "audit_by_project",
    "audit_by_actor",
    "audit_by_action",
    "sessions_by_user",
];

#[test]
fn a_version_9_store_migrates_to_v10_keeping_rows_and_seeding_the_owner() {
    let mut c = store_at(9);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase) VALUES ('linkshort', 7, 'build');
             INSERT INTO events (at, level, kind, title) VALUES (8, 'warn', 'budget', 'kept');
             INSERT INTO panel_sessions (id_hash, created_at, expires_at, method)
                 VALUES ('cookie-hash', 1000, 9999999999999, 'token');
             INSERT INTO desk_cards (run_id, kind, matter, source, title, created_at, updated_at)
                 VALUES (1, 'decision', 'scope', 'overseer', 'still open?', 10, 10);
             INSERT INTO desk_cards (run_id, kind, matter, source, title, state, answer, answered_at,
                                     created_at, updated_at)
                 VALUES (1, 'decision', 'spend', 'desk', 'answered before', 'answered', 'a', 20, 10, 20);",
    )
    .unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);

    let name_indexes = index_names(&c);
    for want in V10_INDEXES {
        assert!(name_indexes.iter().any(|n| n == want), "missing index {want}: {name_indexes:?}");
    }

    // Seeded break-glass owner admin, exactly once.
    let owners: u32 = c.query_row("SELECT COUNT(*) FROM users WHERE id = 'owner'", [], |r| r.get(0)).unwrap();
    assert_eq!(owners, 1);
    let owner = c
        .query_row(
            "SELECT username, display_name, email, global_role, status, is_system FROM users WHERE id = 'owner'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        owner,
        ("owner".into(), "Owner".into(), None, "admin".into(), "active".into(), true),
        "the built-in owner is active admin and system"
    );
    let passwords: u32 = c.query_row("SELECT COUNT(*) FROM user_passwords", [], |r| r.get(0)).unwrap();
    assert_eq!(passwords, 0, "the owner has no password until one is set");

    // Existing runs get their project registered and the owner is a member.
    let project = c
        .query_row("SELECT id, name, state, archived_at FROM projects WHERE id = 'linkshort'", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?))
        })
        .unwrap();
    assert_eq!(project, ("linkshort".into(), "linkshort".into(), "active".into(), None));
    let member: (String, String) = c
        .query_row("SELECT user_id, role FROM project_members WHERE project_id = 'linkshort'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(member, ("owner".into(), "owner".into()));

    // Existing sessions become the owner's token sessions and keep their timestamps.
    let session = c
        .query_row(
            "SELECT user_id, created_at, expires_at, method, auth_level, last_seen_at, revoked_at,
                        label, request_id, user_agent
                 FROM panel_sessions WHERE id_hash = 'cookie-hash'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, String>(9)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        session,
        (
            "owner".into(),
            1000,
            9999999999999,
            "token".into(),
            "token".into(),
            0,
            None,
            String::new(),
            None,
            String::new()
        ),
        "an old cookie still resolves as an owner token session with no idle clock yet"
    );

    // Old desk cards keep their state and gain empty attribution defaults.
    let cards: Vec<DeskCardCols> = c
        .prepare(
            "SELECT state, answered_by, answered_by_name, answered_role, answered_via
                 FROM desk_cards ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        cards,
        [("open".into(), None, String::new(), None, None), ("answered".into(), None, String::new(), None, None),]
    );

    // Unrelated rows survive untouched.
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM runs WHERE project = 'linkshort'", [], |r| r.get::<_, u32>(0)).unwrap(),
        1
    );
    assert_eq!(c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
}

#[test]
fn a_fresh_store_seeds_exactly_one_owner_and_the_new_tables() {
    let mut c = Connection::open_in_memory().unwrap();
    migrate(&mut c).unwrap();
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM users WHERE id = 'owner'", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
    for table in [
        "projects",
        "users",
        "user_passwords",
        "project_members",
        "invitations",
        "audit_log",
        "gate_attempt",
        "gate_cache",
        "task_claims",
        "gate_batch",
        "gate_batch_entry",
    ] {
        let n: u32 = c
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "missing table {table}");
    }
    let origin_cols: u32 = c
        .query_row("SELECT COUNT(*) FROM pragma_table_info('agents') WHERE name = 'origin'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(origin_cols, 1, "agents gains the origin column");
    assert!(index_names(&c).iter().any(|n| n == "agents_by_run_origin"), "the origin index is created");
}

#[test]
fn a_version_8_store_keeps_its_rows_and_gains_the_lookup_indexes() {
    let mut c = store_at(8);
    c.execute_batch(
        "INSERT INTO runs (project, started_at, phase, done_at) VALUES ('linkshort', 7, 'build', 9);
             INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, seq)
                 VALUES ('T-001', 1, 'c', 't', 'merged', 1, 1);
             INSERT INTO events (at, level, kind, subject, title)
                 VALUES (8, 'warn', 'budget', 'T-001', 'deepseek spend is past its daily target');
             INSERT INTO notes (run_id, at, agent_id, title, body)
                 VALUES (1, 8, 'builder-01', 'Database layout', 'links live in links.json');
             INSERT INTO desk_cards (run_id, kind, matter, source, title, created_at, updated_at)
                 VALUES (1, 'decision', 'scope', 'overseer', 'Go past M0?', 10, 10);",
    )
    .unwrap();
    assert!(index_names(&c).iter().all(|n| !V9_INDEXES.contains(&n.as_str())));
    migrate(&mut c).unwrap();
    assert_eq!(version(&c), SCHEMA_VERSION);
    let names = index_names(&c);
    for want in V9_INDEXES {
        assert!(names.iter().any(|n| n == want), "missing index {want}: {names:?}");
    }
    assert_eq!(c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM desk_cards", [], |r| r.get::<_, u32>(0)).unwrap(), 1);
    assert_eq!(
        c.query_row("SELECT project, done_at FROM runs", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap(),
        ("linkshort".into(), 9)
    );
}
