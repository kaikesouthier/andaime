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
const BY_PROJECT: [&str; 9] = [
    "DELETE FROM proof_runs WHERE project = ?1",
    "DELETE FROM proofs WHERE project = ?1",
    "DELETE FROM outcomes WHERE project = ?1",
    "DELETE FROM usage_by_project WHERE project = ?1",
    "DELETE FROM usage_by_key WHERE project = ?1",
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
const META_BY_RUN: [&str; 21] = [
    "claims_validated",
    "critic",
    "doubt",
    "gate.dir_clean",
    "gate.parallel_off",
    "helper.close",
    "helper.notified",
    "kept",
    "looks",
    "made",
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
            .await?;
        self.db.empty_log();
        Ok(())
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
#[path = "forget_tests.rs"]
mod tests;
