//! Read-only views for the panel's Overview, Agents and Tasks pages and `andaime status`: a run by
//! id, a subject's history and whose it is, the merge gate's line and how its last attempts ended,
//! and the shared notes, searched.

use crate::events::{EVENT_COLS, event_row};
use crate::query::{query_all, query_one, query_value};
use crate::runs::{RUN_COLS, run_from_row};
use crate::tasks::{GATE_COLS, gate_from_row};
use crate::{AttemptState, EventRow, GateRow, RunRow, Store, StoreError};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One shared note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteView {
    pub id: i64,
    pub at: i64,
    pub agent_id: String,
    pub task_id: Option<String>,
    pub title: String,
    pub body: String,
}

/// How one attempt of the gate ended: what the gate's rates count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndedAttempt {
    pub task_id: String,
    pub state: AttemptState,
    pub ended_at: i64,
}

/// [`Store::attempts_ended_since`].
const ATTEMPTS_ENDED: &str = "SELECT task_id, state, ended_at FROM gate_attempt WHERE run_id = ?1 AND ended_at >= ?2";
/// [`Store::notable_events_titled`].
const EVENTS_TITLED: &str = "SELECT COUNT(*) FROM events
     WHERE kind = ?1 AND at >= ?2 AND level <> 'info' AND substr(title, 1, length(?3)) = ?3";

/// The longest search the notes take, in characters; the rest is ignored.
const MAX_QUERY_CHARS: usize = 200;

/// A search for FTS5 from what a person typed: each word quoted, so punctuation and FTS5's own
/// operators match as text instead of failing the query. Words must all appear. `None` when
/// nothing searchable is left.
fn fts_query(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect::<String>()
        .split_whitespace()
        .map(|w| w.replace('"', ""))
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .map(|w| format!("\"{w}\""))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

impl Store {
    /// A run by its id.
    ///
    /// # Errors
    /// The read failed.
    pub async fn run_by_id(&self, run_id: i64) -> Result<Option<RunRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1"),
                    [run_id],
                    run_from_row,
                    "read a run",
                )
            })
            .await
    }

    /// The latest events about `subject` (a task or an agent id), oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn subject_events(&self, subject: &str, limit: u32) -> Result<Vec<EventRow>, StoreError> {
        let subject = subject.to_owned();
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {EVENT_COLS} FROM
                         (SELECT * FROM events WHERE subject = ?1{whose} ORDER BY id DESC LIMIT ?2) ORDER BY id"
                    ),
                    params![subject, limit],
                    event_row,
                    ("prepare a subject's events", "list a subject's events"),
                )
            })
            .await
    }

    /// Whose each of these event subjects is, for the run's project: `true` when it is this
    /// project's, `false` when it is another's. A subject is a task, an agent, a desk card
    /// (`D-3`), a batch of the gate (`batch-3`) or a project; one that is none of these (a worker,
    /// an account) is left out. A worker id is never classified, even when a project has the same
    /// id (`w-01` is a valid project id): its events are the machine's, not that project's own.
    ///
    /// # Errors
    /// The read failed.
    pub async fn subjects_in_project(
        &self,
        run_id: i64,
        subjects: Vec<String>,
    ) -> Result<HashMap<String, bool>, StoreError> {
        self.db
            .read(move |c| {
                let mut found = HashMap::new();
                for subject in subjects {
                    let number = |prefix: &str| subject.strip_prefix(prefix).and_then(|n| n.parse::<i64>().ok());
                    let ours: Option<bool> = query_value(
                        c,
                        "SELECT CASE
                             WHEN EXISTS (SELECT 1 FROM workers WHERE id = ?1) THEN NULL
                             ELSE COALESCE(
                                 (SELECT r.project FROM tasks t JOIN runs r ON r.id = t.run_id WHERE t.id = ?1),
                                 (SELECT r.project FROM agents a JOIN runs r ON r.id = a.run_id WHERE a.id = ?1),
                                 (SELECT r.project FROM desk_cards d JOIN runs r ON r.id = d.run_id WHERE d.id = ?2),
                                 (SELECT r.project FROM gate_batch b JOIN runs r ON r.id = b.run_id WHERE b.id = ?3),
                                 (SELECT project FROM runs WHERE project = ?1 LIMIT 1),
                                 (SELECT id FROM projects WHERE id = ?1)
                             ) = (SELECT project FROM runs WHERE id = ?4)
                         END",
                        params![subject, number("D-"), number("batch-"), run_id],
                        |r| r.get(0),
                        "read whose a subject is",
                    )?;
                    if let Some(ours) = ours {
                        found.insert(subject, ours);
                    }
                }
                Ok(found)
            })
            .await
    }

    /// The run's gate attempts that ended at `since_ms` or later, in no order. Read from an index
    /// alone: an attempt's row holds its checks' output.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn attempts_ended_since(&self, run_id: i64, since_ms: i64) -> Result<Vec<EndedAttempt>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    ATTEMPTS_ENDED,
                    [run_id, since_ms],
                    |r| Ok(EndedAttempt { task_id: r.get(0)?, state: r.get(1)?, ended_at: r.get(2)? }),
                    ("prepare ended attempts", "list ended attempts"),
                )
            })
            .await
    }

    /// How many events of `kind` above `info` since `since_ms` have a title that starts with
    /// `title`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn notable_events_titled(&self, kind: &str, since_ms: i64, title: &str) -> Result<u32, StoreError> {
        let (kind, title) = (kind.to_owned(), title.to_owned());
        let sql = format!("{EVENTS_TITLED}{}", self.whose());
        self.db
            .read(move |c| query_value(c, &sql, params![kind, since_ms, title], |r| r.get(0), "count titled events"))
            .await
    }

    /// The latest events of `kind` since `since_ms` whose title starts with `title`, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn events_titled(
        &self,
        kind: &str,
        since_ms: i64,
        title: &str,
        limit: u32,
    ) -> Result<Vec<EventRow>, StoreError> {
        let (kind, title) = (kind.to_owned(), title.to_owned());
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {EVENT_COLS} FROM events
                         WHERE kind = ?1 AND at >= ?2 AND substr(title, 1, length(?3)) = ?3{whose}
                         ORDER BY at DESC, id DESC LIMIT ?4"
                    ),
                    params![kind, since_ms, title, limit],
                    event_row,
                    ("prepare titled events", "list titled events"),
                )
            })
            .await
    }

    /// The gate's line in serving order: the entry being checked, then the queued ones, oldest
    /// first. Only the open entries are read (through the `gate_by_run` index), not the run's
    /// whole gate history.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_queue(&self, run_id: i64) -> Result<Vec<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {GATE_COLS} FROM gate WHERE run_id = ?1 AND state IN ('checking', 'queued')
                         ORDER BY state = 'queued', id"
                    ),
                    [run_id],
                    gate_from_row,
                    ("prepare the gate's line", "read the gate's line"),
                )
            })
            .await
    }

    /// The run's notes that match every word of `query`, best match first; the latest notes
    /// when the query has no words.
    ///
    /// # Errors
    /// The read failed.
    pub async fn notes_matching(&self, run_id: i64, query: &str, limit: u32) -> Result<Vec<NoteView>, StoreError> {
        let fts = fts_query(query);
        self.db
            .read(move |c| {
                let note = |r: &rusqlite::Row<'_>| {
                    Ok(NoteView {
                        id: r.get(0)?,
                        at: r.get(1)?,
                        agent_id: r.get(2)?,
                        task_id: r.get(3)?,
                        title: r.get(4)?,
                        body: r.get(5)?,
                    })
                };
                if let Some(fts) = fts {
                    query_all(
                        c,
                        "SELECT n.id, n.at, n.agent_id, n.task_id, n.title, n.body FROM notes_fts f
                         JOIN notes n ON n.id = f.rowid
                         WHERE notes_fts MATCH ?1 AND n.run_id = ?2 ORDER BY f.rank, n.id DESC LIMIT ?3",
                        params![fts, run_id, limit],
                        note,
                        ("prepare a notes search", "search notes"),
                    )
                } else {
                    query_all(
                        c,
                        "SELECT id, at, agent_id, task_id, title, body FROM notes WHERE run_id = ?1
                         ORDER BY id DESC LIMIT ?2",
                        params![run_id, limit],
                        note,
                        ("prepare the latest notes", "list notes"),
                    )
                }
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sql;
    use crate::testing::store;
    use crate::{GateState, Level, NewEvent, NewTask, TaskData};

    #[test]
    fn searches_quote_every_word() {
        assert_eq!(fts_query("links  json"), Some("\"links\" \"json\"".into()));
        assert_eq!(fts_query("a\"b OR (c*"), Some("\"ab\" \"OR\" \"(c*\"".into()));
        assert_eq!(fts_query("  -- ()  "), None);
    }

    #[tokio::test]
    async fn a_run_is_read_by_its_id() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap();
        assert_eq!(s.run_by_id(run.id).await.unwrap(), Some(run.clone()));
        assert_eq!(s.run_by_id(run.id + 1).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_subjects_history_is_its_latest_events_oldest_first() {
        let (_d, s) = store().await;
        for (subject, title) in [("T-001", "one"), ("T-002", "other"), ("T-001", "two"), ("T-001", "three")] {
            let event = NewEvent {
                level: Level::Info,
                kind: "task",
                subject: subject.into(),
                title: title.into(),
                detail: String::new(),
                link: "tasks",
            };
            s.add_event(event).await.unwrap();
        }
        let titles: Vec<String> = s.subject_events("T-001", 2).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles, ["two", "three"]);
        assert!(s.subject_events("T-404", 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_gate_line_starts_with_the_entry_being_checked() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let task = |key: &str| NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: vec![],
            data: TaskData::default(),
        };
        s.add_tasks(run, vec![task("a"), task("b"), task("c"), task("d")]).await.unwrap().unwrap();
        let first = s.gate_enter(run, "T-001").await.unwrap();
        let second = s.gate_enter(run, "T-002").await.unwrap();
        let third = s.gate_enter(run, "T-003").await.unwrap();
        let done = s.gate_enter(run, "T-004").await.unwrap();
        s.gate_update(second, GateState::Checking, &[], "", None).await.unwrap();
        s.gate_update(done, GateState::Merged, &[], "", Some("abc")).await.unwrap();
        let line: Vec<i64> = s.gate_queue(run).await.unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(line, [second, first, third]);
    }

    #[tokio::test]
    async fn notes_are_searched_by_word_within_the_run() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let other = s.current_run("q").await.unwrap().id;
        s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO notes (run_id, at, agent_id, task_id, title, body) VALUES
                     ({run}, 1, 'builder-01', 'T-001', 'Database layout', 'links live in links.json'),
                     ({run}, 2, 'builder-02', NULL, 'Ports', 'the API listens on 8080'),
                     ({other}, 3, 'builder-03', NULL, 'Elsewhere', 'links too');"
            ))
            .ctx("seed notes")
        })
        .await
        .unwrap();
        let found = s.notes_matching(run, "links.json", 10).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].title.as_str(), found[0].task_id.as_deref()), ("Database layout", Some("T-001")));
        assert!(s.notes_matching(run, "links missing", 10).await.unwrap().is_empty(), "every word must match");
        assert_eq!(s.notes_matching(run, "OR (", 10).await.unwrap().len(), 0, "operators are text, not errors");
        let latest: Vec<String> = s.notes_matching(run, " ", 10).await.unwrap().into_iter().map(|n| n.title).collect();
        assert_eq!(latest, ["Ports", "Database layout"], "no words: the run's latest notes");
    }

    #[tokio::test]
    async fn a_subject_is_placed_in_its_project_or_not_at_all() {
        let (_d, s) = store().await;
        let run = s.current_run("shop").await.unwrap().id;
        let other = s.current_run("blog").await.unwrap().id;
        s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES
                     ('T-001', {run}, 'c', 't', 'ready', 1), ('T-002', {other}, 'c', 't', 'ready', 1);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES
                     ('builder-01', {run}, 'c', 'builder', 'idle', 1), ('builder-02', {other}, 'c', 'builder', 'idle', 1);
                 INSERT INTO desk_cards (id, run_id, kind, matter, source, title, created_at, updated_at) VALUES
                     (3, {run}, 'status', 'scope', 'desk', 't', 1, 1), (4, {other}, 'status', 'scope', 'desk', 't', 1, 1);
                 INSERT INTO gate_batch (id, run_id, state, base_sha, plan_fp, checkout_dir, branch, created_at) VALUES
                     (7, {other}, 'merged', 'b', 'p', 'd', 'b', 1);"
            ))
            .ctx("seed subjects")
        })
        .await
        .unwrap();
        let subjects = [
            ("T-001", Some(true)),
            ("T-002", Some(false)),
            ("builder-01", Some(true)),
            ("builder-02", Some(false)),
            ("D-3", Some(true)),
            ("D-4", Some(false)),
            ("batch-7", Some(false)),
            ("shop", Some(true)),
            ("blog", Some(false)),
            ("w-01", None),
            ("deepseek", None),
            ("D-x", None),
            ("", None),
        ];
        let asked = subjects.iter().map(|(subject, _)| (*subject).to_owned()).collect();
        let found = s.subjects_in_project(run, asked).await.unwrap();
        for (subject, ours) in subjects {
            assert_eq!(found.get(subject).copied(), ours, "{subject:?}");
        }
    }

    /// Project ids may be `w-01`, and worker ids are `w-01`, `w-02`, …: an event about the worker
    /// must stay the machine's, not become a project's own (which would leak it to its members).
    #[tokio::test]
    async fn a_worker_id_is_not_classified_as_a_project_of_the_same_name() {
        let (_d, s) = store().await;
        let run = s.current_run("w-01").await.unwrap().id;
        let other = s.current_run("shop").await.unwrap().id;
        s.db.write(|c| {
            c.execute(
                "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                 VALUES ('w-01', 1, 'vm', 'fp', 't', 1)",
                [],
            )
            .ctx("seed a worker")?;
            Ok(())
        })
        .await
        .unwrap();
        let asked = vec!["w-01".to_owned(), "shop".to_owned(), "w-02".to_owned()];
        let found = s.subjects_in_project(run, asked.clone()).await.unwrap();
        assert_eq!(found.get("w-01"), None, "a worker event is not the project's own");
        assert_eq!(found.get("shop"), Some(&false));
        assert_eq!(found.get("w-02"), None);
        let found = s.subjects_in_project(other, asked).await.unwrap();
        assert_eq!(found.get("w-01"), None, "the worker event stays the machine's for every project");
        assert_eq!(found.get("shop"), Some(&true));
    }

    #[tokio::test]
    async fn the_gates_last_endings_come_from_an_index_alone() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let other = s.current_run("q").await.unwrap().id;
        s.db.write(move |c| {
            let rows = [
                (1, run, "merged", Some(99)),
                (2, run, "merged", Some(100)),
                (3, run, "held", Some(200)),
                (4, run, "running", None),
                (5, other, "sent_back", Some(200)),
            ];
            for (id, run, state, ended) in rows {
                c.execute(
                    "INSERT INTO gate (id, run_id, task_id, entered_at, state) VALUES (?1, ?2, 'T-' || ?1, 1, 'checking')",
                    params![id, run],
                )
                .ctx("seed an entry")?;
                c.execute(
                    "INSERT INTO gate_attempt (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch,
                                               plan_fp, state, created_at, ended_at)
                     VALUES (?1, ?2, 'T-' || ?1, 1, 0, 'd', 'b', 'p', ?3, 1, ?4)",
                    params![id, run, state, ended],
                )
                .ctx("seed an attempt")?;
            }
            Ok(())
        })
        .await
        .unwrap();
        let mut ended = s.attempts_ended_since(run, 100).await.unwrap();
        ended.sort_by_key(|a| a.ended_at);
        let ended: Vec<_> = ended.iter().map(|a| (a.task_id.as_str(), a.state, a.ended_at)).collect();
        assert_eq!(ended, [("T-2", AttemptState::Merged, 100), ("T-3", AttemptState::Held, 200)]);
    }

    #[tokio::test]
    async fn titled_events_are_counted_since_a_time_and_above_info() {
        let (_d, s) = store().await;
        for (level, kind, title) in [
            (Level::Warn, "plan", "The feeder asked for more work"),
            (Level::Info, "plan", "The feeder asked for more work"),
            (Level::Warn, "plan", "Another title: The feeder asked"),
            (Level::Warn, "task", "The feeder asked for more work"),
        ] {
            let (title, detail) = (title.into(), String::new());
            s.add_event(NewEvent { level, kind, subject: "master-plan".into(), title, detail, link: "" })
                .await
                .unwrap();
        }
        assert_eq!(s.notable_events_titled("plan", 0, "The feeder asked").await.unwrap(), 1);
        assert_eq!(s.notable_events_titled("plan", crate::now_ms() + 1000, "The feeder asked").await.unwrap(), 0);
    }
}
