//! Deletes a project for good.
//!
//! What goes by the project's name goes at once, in one write: the project is gone, and a new one may
//! have its name. What its runs left (calls, messages, events) can be millions of rows, and one thread
//! writes for everybody, so that goes afterwards, a batch at a time ([`Store::clear_deleted`]). The row in
//! `deleted_projects` says what is still to do, so a controller that stopped in between goes on. It stays:
//! the names of the project's agents and the numbers of its tasks are never given out again, since a
//! worker that was away may still have their folders.

use crate::query::{query_all, query_one, query_value};
use crate::{ProjectState, Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};
use std::time::Duration;

/// The most rows one batch deletes.
const BATCH: u32 = 500;
/// Between two batches.
const PAUSE: Duration = Duration::from_millis(50);

/// What a project has under its name, in the order in which it goes.
const BY_PROJECT: [&str; 8] = [
    "DELETE FROM proof_runs WHERE project = ?1",
    "DELETE FROM proofs WHERE project = ?1",
    "DELETE FROM outcomes WHERE project = ?1",
    "DELETE FROM usage_by_project WHERE project = ?1",
    "DELETE FROM gate_cache WHERE project = ?1",
    "DELETE FROM project_members WHERE project_id = ?1",
    "DELETE FROM invitations WHERE project_id = ?1",
    // The runs stand until their rows are gone, and are of no project any more.
    "UPDATE runs SET project = '', ended_at = COALESCE(ended_at, started_at) WHERE project = ?1",
];
/// In `meta`: `<this>.<project>`.
const META_BY_PROJECT: [&str; 8] = ["brief", "chance", "crowded", "first-look", "lately", "pace", "wave", "wave-brief"];
/// In `meta`: `<this>.<project>.` and what it is of.
const META_IN_PROJECT: [&str; 2] = ["gate.legacy_cleaned", "rest"];
/// In `meta`: `<this>.<run>`, and whatever goes on from there with a `.`. One that is missing here only
/// takes a little room: no run ever has the number of another.
const META_BY_RUN: [&str; 19] = [
    "claims_validated",
    "critic",
    "doubt",
    "gate.dir_clean",
    "gate.parallel_off",
    "helper.close",
    "helper.notified",
    "kept",
    "main_check",
    "main_test",
    "plan_queue",
    "prove",
    "prove.apart",
    "prove.asked",
    "seats",
    "settle",
    "shaky",
    "walk",
    "yours",
];
/// The same for each of the run's agents.
const META_BY_AGENT: [&str; 4] = ["agent_mail", "plan_added", "plan_request", "setup_retry"];
/// The same for each of the run's tasks.
const META_BY_TASK: [&str; 2] = ["overseer_reissues", "test"];

/// What a run left, children first: each deletes at most `?2` rows of run `?1`.
const BY_RUN: [&str; 20] = [
    "DELETE FROM execs WHERE rowid IN (SELECT rowid FROM execs WHERE run_id = ?1 LIMIT ?2)",
    // Older ones say only which agent called. Those that failed have no index and go with their age.
    "DELETE FROM execs WHERE rowid IN
     (SELECT e.rowid FROM agents a CROSS JOIN execs e ON e.requested_by = a.id AND e.state = 'done'
      WHERE a.run_id = ?1 AND e.run_id IS NULL LIMIT ?2)",
    "DELETE FROM events WHERE id IN (SELECT id FROM events WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM agent_messages WHERE (agent_id, session, seq) IN
     (SELECT m.agent_id, m.session, m.seq FROM agents a JOIN agent_messages m ON m.agent_id = a.id
      WHERE a.run_id = ?1 LIMIT ?2)",
    "DELETE FROM agent_sessions WHERE (agent_id, session) IN
     (SELECT s.agent_id, s.session FROM agents a JOIN agent_sessions s ON s.agent_id = a.id
      WHERE a.run_id = ?1 LIMIT ?2)",
    "DELETE FROM bad_turns WHERE id IN
     (SELECT b.id FROM agents a JOIN bad_turns b ON b.agent_id = a.id WHERE a.run_id = ?1 LIMIT ?2)",
    "DELETE FROM egress_blocks WHERE id IN (SELECT id FROM egress_blocks WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM notes WHERE id IN (SELECT id FROM notes WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM desk_cards WHERE id IN (SELECT id FROM desk_cards WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM gate_batch_entry WHERE (batch_id, gate_id) IN
     (SELECT e.batch_id, e.gate_id FROM gate_batch b JOIN gate_batch_entry e ON e.batch_id = b.id
      WHERE b.run_id = ?1 LIMIT ?2)",
    "DELETE FROM gate_batch WHERE id IN (SELECT id FROM gate_batch WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM gate_attempt WHERE id IN (SELECT id FROM gate_attempt WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM gate WHERE id IN (SELECT id FROM gate WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM reviews WHERE id IN (SELECT id FROM reviews WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM test_samples WHERE rowid IN (SELECT rowid FROM test_samples WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM task_claims WHERE (task_id, generation) IN
     (SELECT task_id, generation FROM task_claims WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM task_deps WHERE (task_id, depends_on) IN
     (SELECT d.task_id, d.depends_on FROM tasks t JOIN task_deps d ON d.task_id = t.id WHERE t.run_id = ?1 LIMIT ?2)",
    "DELETE FROM tasks WHERE id IN (SELECT id FROM tasks WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM agents WHERE id IN (SELECT id FROM agents WHERE run_id = ?1 LIMIT ?2)",
    "DELETE FROM runs WHERE id = ?1 AND ?2 > 0",
];

/// A deleted project, and what of it still stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedProject {
    pub id: i64,
    /// What it was called.
    pub project: String,
    /// What went before the names of its agents, if it ever had one.
    pub agent_prefix: Option<String>,
    /// Its runs that still have rows.
    pub runs: Vec<i64>,
    /// The workers that have nothing of it any more.
    pub workers: Vec<String>,
    pub deleted_at: i64,
}

/// Takes `<name>.<of>` out of `meta` for each of `names`.
fn drop_meta(c: &Connection, names: &[&str], of: &str) -> Result<(), StoreError> {
    drop_keys(c, "DELETE FROM meta WHERE key = ?1", names, of)
}

/// Takes `<name>.<of>.` and whatever follows out of `meta` for each of `names`.
fn drop_meta_in(c: &Connection, names: &[&str], of: &str) -> Result<(), StoreError> {
    // `/` comes right after `.`, so the index finds them.
    drop_keys(c, "DELETE FROM meta WHERE key >= ?1 || '.' AND key < ?1 || '/'", names, of)
}

fn drop_keys(c: &Connection, sql: &str, names: &[&str], of: &str) -> Result<(), StoreError> {
    let mut st = c.prepare_cached(sql).ctx("prepare a deleted project's notes")?;
    for name in names {
        st.execute([format!("{name}.{of}")]).ctx("delete a project's notes")?;
    }
    Ok(())
}

/// The highest number a task ever had, those of deleted projects included.
pub(crate) fn last_task(c: &Connection) -> Result<i64, StoreError> {
    query_value(
        c,
        "SELECT MAX(COALESCE((SELECT MAX(seq) FROM tasks), 0),
                    COALESCE((SELECT MAX(last_task) FROM deleted_projects), 0))",
        [],
        |r| r.get(0),
        "number tasks",
    )
}

/// Whether the agents of a deleted project had names behind `prefix`.
pub(crate) fn had_prefix(c: &Connection, prefix: &str) -> Result<bool, StoreError> {
    query_value(
        c,
        "SELECT EXISTS (SELECT 1 FROM deleted_projects WHERE agent_prefix = ?1)",
        [prefix],
        |r| r.get(0),
        "read how a deleted project's agents were named",
    )
}

impl Store {
    /// Deletes the archived project `id`: it is in no list any more, and its name is free. What its runs
    /// left goes with [`Store::clear_deleted`]. Returns the row to clear, or nothing if there is no such project.
    ///
    /// # Errors
    /// The project is not archived, or the write failed.
    pub async fn delete_project(&self, id: &str) -> Result<Option<i64>, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let found: Option<(ProjectState, Option<String>)> = query_one(
                    c,
                    "SELECT state, agent_prefix FROM projects WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read a project to delete",
                )?;
                let Some((state, prefix)) = found else { return Ok(None) };
                if state != ProjectState::Archived {
                    return Err(StoreError::Refused("only an archived project can be deleted"));
                }
                let runs: Vec<i64> = query_all(
                    c,
                    "SELECT id FROM runs WHERE project = ?1 ORDER BY id",
                    [&id],
                    |r| r.get(0),
                    ("prepare a project's runs", "list a project's runs"),
                )?;
                let runs = serde_json::to_string(&runs).map_err(|_| StoreError::Encode("runs"))?;
                c.execute(
                    "INSERT INTO deleted_projects (project, agent_prefix, last_task, runs, deleted_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, prefix, last_task(c)?, runs, now_ms()],
                )
                .ctx("note a deleted project")?;
                let row = c.last_insert_rowid();
                for sql in BY_PROJECT {
                    c.execute(sql, [&id]).ctx("delete what a project had")?;
                }
                drop_meta(c, &META_BY_PROJECT, &id)?;
                drop_meta_in(c, &META_IN_PROJECT, &id)?;
                c.execute("DELETE FROM projects WHERE id = ?1", [&id]).ctx("delete a project")?;
                Ok(Some(row))
            })
            .await
    }

    /// Every project that was ever deleted, the first one first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn deleted_projects(&self) -> Result<Vec<DeletedProject>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT id, project, agent_prefix, runs, workers, deleted_at FROM deleted_projects ORDER BY id",
                    [],
                    |r| {
                        Ok(DeletedProject {
                            id: r.get(0)?,
                            project: r.get(1)?,
                            agent_prefix: r.get(2)?,
                            runs: crate::json_column(r, 3)?,
                            workers: crate::json_column(r, 4)?,
                            deleted_at: r.get(5)?,
                        })
                    },
                    ("prepare deleted projects", "list deleted projects"),
                )
            })
            .await
    }

    /// Deletes what the runs of a deleted project left, a batch at a time. It may stop anywhere and be
    /// called again.
    ///
    /// # Errors
    /// The read or a write failed. What the batches before it deleted stays deleted.
    pub async fn clear_deleted(&self, deleted: &DeletedProject) -> Result<(), StoreError> {
        for &run in &deleted.runs {
            self.drop_run_meta(run).await?;
            for sql in BY_RUN {
                loop {
                    let n = self
                        .db
                        .write(move |c| c.execute(sql, params![run, BATCH]).ctx("delete what a run left"))
                        .await?;
                    if n < BATCH as usize {
                        break;
                    }
                    tokio::time::sleep(PAUSE).await;
                }
            }
        }
        let id = deleted.id;
        self.db
            .write(move |c| {
                c.execute("UPDATE deleted_projects SET runs = '[]' WHERE id = ?1", [id])
                    .ctx("note a deleted project as cleared")
                    .map(drop)
            })
            .await
    }

    /// Takes what the run, its agents and its tasks have in `meta`, while it still says who they are.
    async fn drop_run_meta(&self, run: i64) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                drop_meta(c, &META_BY_RUN, &run.to_string())?;
                drop_meta_in(c, &META_BY_RUN, &run.to_string())?;
                for (table, names) in [("agents", &META_BY_AGENT[..]), ("tasks", &META_BY_TASK[..])] {
                    let ids: Vec<String> = query_all(
                        c,
                        &format!("SELECT id FROM {table} WHERE run_id = ?1"),
                        [run],
                        |r| r.get(0),
                        ("prepare a run's names", "list a run's names"),
                    )?;
                    for id in ids {
                        drop_meta(c, names, &id)?;
                        drop_meta_in(c, names, &id)?;
                    }
                }
                c.execute(
                    "DELETE FROM meta WHERE key IN (SELECT 'gate_progress.' || id FROM gate WHERE run_id = ?1)",
                    [run],
                )
                .ctx("delete a gate's notes")
                .map(drop)
            })
            .await
    }

    /// Notes that `worker` has nothing of a deleted project any more.
    ///
    /// # Errors
    /// The write failed.
    pub async fn note_deleted_on(&self, id: i64, worker: &str) -> Result<(), StoreError> {
        let worker = worker.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE deleted_projects SET workers = json_insert(workers, '$[#]', ?2)
                     WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM json_each(workers) WHERE value = ?2)",
                    params![id, worker],
                )
                .ctx("note where a deleted project is gone")
                .map(drop)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{NewAgent, NewTask};
    use rusqlite::types::Value;

    /// A column: its name, its type, and whether a row has to say something for it.
    type Column = (String, String, bool);

    /// Every table with a column that says whose a row is, and its columns.
    fn owned_tables(c: &Connection) -> Vec<(String, Vec<Column>)> {
        let names: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND sql LIKE 'CREATE TABLE%'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let columns = |table: &str| {
            c.prepare(&format!(
                "SELECT name, type, \"notnull\" AND dflt_value IS NULL FROM pragma_table_info('{table}')"
            ))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<Column>>()
        };
        let whose = ["run_id", "agent_id", "task_id", "project", "project_id", "batch_id"];
        names
            .into_iter()
            .map(|name| (columns(&name), name))
            // The log of who did what stays, and so does the list of what was deleted.
            .filter(|(_, name)| !["audit_log", "deleted_projects", "sqlite_sequence"].contains(&name.as_str()))
            .filter(|(columns, _)| columns.iter().any(|(column, ..)| whose.contains(&column.as_str())))
            .map(|(columns, name)| (name, columns))
            .collect()
    }

    /// One row of `project` in every such table, `n` in all its numbers.
    fn fill(c: &Connection, project: &str, n: i64) {
        c.pragma_update(None, "defer_foreign_keys", true).unwrap();
        for (table, columns) in owned_tables(c) {
            let row: Vec<(&str, Value)> = columns
                .iter()
                .filter_map(|(column, kind, needed)| {
                    let text = |s: String| Some((column.as_str(), Value::Text(s)));
                    match (column.as_str(), kind.as_str()) {
                        ("project" | "project_id", _) => text(project.into()),
                        ("agent_id" | "requested_by", _) => text(format!("{project}_builder-01")),
                        ("task_id" | "task" | "depends_on", _) => text(format!("T-{n}")),
                        ("run_id", _) => Some(("run_id", Value::Integer(n))),
                        ("worker_id", _) => text("w-01".into()),
                        ("user_id" | "created_by" | "invited_by", _) => text("u-1".into()),
                        ("id", "TEXT") => text(match table.as_str() {
                            "agents" => format!("{project}_builder-01"),
                            "tasks" => format!("T-{n}"),
                            _ => format!("{project}-{n}"),
                        }),
                        (_, "TEXT") if *needed => text(format!("{project}-{n}")),
                        (_, "INTEGER") if *needed || column == "id" => Some((column.as_str(), Value::Integer(n))),
                        _ => None,
                    }
                })
                .collect();
            let names: Vec<&str> = row.iter().map(|(name, _)| *name).collect();
            let marks = vec!["?"; names.len()].join(", ");
            c.execute(
                &format!("INSERT INTO {table} ({}) VALUES ({marks})", names.join(", ")),
                rusqlite::params_from_iter(row.iter().map(|(_, value)| value)),
            )
            .unwrap_or_else(|e| panic!("{table}: {e}"));
        }
    }

    fn meta_of(project: &str, n: i64) -> Vec<String> {
        let mut keys: Vec<String> = META_BY_PROJECT.iter().map(|k| format!("{k}.{project}")).collect();
        keys.extend(META_IN_PROJECT.iter().map(|k| format!("{k}.{project}.A1")));
        keys.extend(META_BY_RUN.iter().flat_map(|k| [format!("{k}.{n}"), format!("{k}.{n}.A1")]));
        keys.extend(META_BY_AGENT.iter().map(|k| format!("{k}.{project}_builder-01.3")));
        keys.extend(META_BY_TASK.iter().map(|k| format!("{k}.T-{n}")));
        keys.push(format!("gate_progress.{n}"));
        keys
    }

    /// How many rows of a project each table has, found by any cell that names it.
    fn traces(c: &Connection, project: &str, n: i64) -> Vec<(String, usize)> {
        let (agent, task) = (format!("{project}_builder-01"), format!("T-{n}"));
        owned_tables(c)
            .into_iter()
            .map(|(table, _)| {
                let mut st = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
                let names: Vec<String> = st.column_names().map(str::to_owned).collect();
                let ours = |r: &rusqlite::Row<'_>| {
                    Ok(names.iter().enumerate().any(|(i, name)| match r.get::<_, Value>(i).unwrap() {
                        Value::Text(t) => t == project || t == agent || t == task,
                        Value::Integer(run) => name == "run_id" && run == n,
                        _ => false,
                    }))
                };
                let rows = st.query_map([], ours).unwrap().filter(|r| *r.as_ref().unwrap()).count();
                (table, rows)
            })
            .collect()
    }

    async fn two_projects() -> (tempfile::TempDir, Store) {
        let (dir, s) = store().await;
        s.db.write(|c| {
            c.execute_batch(
                "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                     VALUES ('w-01', 1, 'a', 'fp', 't', 1);
                 INSERT INTO users (id, username, display_name, global_role, status, created_at, updated_at)
                     VALUES ('u-1', 'one', 'One', 'member', 'active', 1, 1);",
            )
            .ctx("a worker and a user")?;
            for (project, n) in [("gone", 40), ("stays", 41)] {
                c.execute(
                    "INSERT INTO projects (id, name, created_at, updated_at, agent_prefix) VALUES (?1, ?1, 1, 1, ?1 || '_')",
                    [project],
                )
                .ctx("a project")?;
                fill(c, project, n);
                for key in meta_of(project, n) {
                    c.execute("INSERT INTO meta (key, value) VALUES (?1, 'x')", [key]).ctx("a note")?;
                }
            }
            Ok(())
        })
        .await
        .unwrap();
        (dir, s)
    }

    async fn rows(s: &Store, project: &'static str, n: i64) -> Vec<(String, usize)> {
        s.db.write(move |c| Ok(traces(c, project, n))).await.unwrap()
    }

    #[tokio::test]
    async fn a_deleted_project_leaves_nothing_and_the_others_lose_nothing() {
        let (_dir, s) = two_projects().await;
        let kept = rows(&s, "stays", 41).await;
        assert!(kept.iter().all(|(_, n)| *n == 1), "the test has a row in every table that has an owner: {kept:?}");
        assert_eq!(rows(&s, "gone", 40).await, kept);

        let refused = s.delete_project("gone").await.unwrap_err();
        assert!(refused.to_string().contains("only an archived project"), "{refused}");
        assert_eq!(s.delete_project("nobody").await.unwrap(), None);
        s.update_project_state("gone", ProjectState::Archived).await.unwrap();
        let id = s.delete_project("gone").await.unwrap().unwrap();
        assert_eq!(s.project("gone").await.unwrap(), None);
        assert_eq!(s.open_run("gone").await.unwrap(), None, "a new project of that name begins anew");
        let deleted = s.deleted_projects().await.unwrap().remove(0);
        assert_eq!((deleted.id, deleted.runs.as_slice()), (id, &[40][..]));

        s.clear_deleted(&deleted).await.unwrap();
        let left: Vec<_> = rows(&s, "gone", 40).await.into_iter().filter(|(_, n)| *n > 0).collect();
        assert_eq!(left, [], "nothing names it");
        assert_eq!(s.run_by_id(40).await.unwrap(), None);
        assert_eq!(rows(&s, "stays", 41).await, kept);
        let notes: Vec<String> = s.meta_with_prefix("").await.unwrap().into_iter().map(|(key, _)| key).collect();
        let mut others = meta_of("stays", 41);
        others.sort();
        assert_eq!(notes.into_iter().filter(|k| !k.starts_with("schema")).collect::<Vec<_>>(), others);

        let cleared = s.deleted_projects().await.unwrap().remove(0);
        assert_eq!((cleared.runs.len(), cleared.workers.len()), (0, 0));
        s.clear_deleted(&cleared).await.unwrap();
        for worker in ["w-01", "w-02", "w-01"] {
            s.note_deleted_on(id, worker).await.unwrap();
        }
        assert_eq!(s.deleted_projects().await.unwrap()[0].workers, ["w-01", "w-02"]);
    }

    /// A worker that was away has the folders of `builder-01` and its `T-001` still: a new agent and a new
    /// task by those names would find them.
    #[tokio::test]
    async fn the_names_and_numbers_of_a_deleted_project_are_never_given_out_again() {
        let (_dir, s) = store().await;
        let start = async |project: &str| {
            let run = s.current_run(project).await.unwrap().id;
            let prefix = s.agent_prefix(project).await.unwrap();
            let agent = NewAgent {
                id: format!("{prefix}builder-01"),
                run_id: run,
                cluster: "c".into(),
                role: "builder".into(),
            };
            s.ensure_configured_agent(agent).await.unwrap();
            let task = NewTask { title: "one".into(), cluster: "c".into(), ..NewTask::default() };
            (prefix, s.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0))
        };
        assert_eq!(start("first").await, (String::new(), "T-001".into()));
        assert_eq!(start("shop").await, ("shop_".into(), "T-002".into()));
        for project in ["shop", "first"] {
            s.update_project_state(project, ProjectState::Archived).await.unwrap();
            s.delete_project(project).await.unwrap().unwrap();
        }
        for deleted in s.deleted_projects().await.unwrap() {
            s.clear_deleted(&deleted).await.unwrap();
        }
        assert_eq!(start("shop").await, ("shop-2_".into(), "T-003".into()));
        assert_eq!(start("first").await, ("first_".into(), "T-004".into()), "nobody gets the plain names again");
    }
}
