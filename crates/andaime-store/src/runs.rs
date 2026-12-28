//! Runs, how they end, and what the Overview counts in them.
//!
//! A run is **done** when the project's done-test passed on the commit main is at and no task
//! is open, or, for a project without a done-test, when the overseer finishes it. Done is set
//! once ([`Store::finish_run`], which checks that no task is open in the same transaction) and
//! the run stays its project's current run: a restart does not start another.

use crate::query::{query_all, query_one, query_value};
use crate::{Sql, Store, StoreError, TaskState, TestCounts, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

/// [`Store::merged_by_cluster`].
const MERGED_BY_CLUSTER: &str =
    "SELECT cluster, COUNT(*) FROM tasks WHERE run_id = ?1 AND state = 'merged' GROUP BY cluster ORDER BY cluster";

/// One stretch of work on a project, through its phases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRow {
    pub id: i64,
    pub project: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub phase: String,
    pub paused: bool,
    /// When the run was done; `None` while it runs.
    pub done_at: Option<i64>,
    /// The commit main was at when the run was done.
    pub done_commit: Option<String>,
    /// Why it is done: the done-test's counts (`17 tests passed`), or the overseer's summary.
    pub done_summary: Option<String>,
}

impl RunRow {
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done_at.is_some()
    }
}

/// How many agents of a run are in one cluster and state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCount {
    pub cluster: String,
    pub state: String,
    pub n: u32,
}

/// The project's done-test result at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSample {
    pub at: i64,
    pub passing: u32,
    pub defined: u32,
}

/// One overseer review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRow {
    pub at: i64,
    pub summary: String,
}

/// The project's done-test on one commit of main: run by the merge gate on the merge that
/// moved main there, or on main itself when nobody knew.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainTest {
    pub commit: String,
    pub passed: bool,
    pub tests: Option<TestCounts>,
    /// Why it failed: the counts, or the first failing line of its log. Empty when it passed.
    #[serde(default)]
    pub detail: String,
    pub at: i64,
    /// The `EnvIdentity::digest` the verdict ran under; empty when the cache was off or the
    /// environment was incomplete (an old row deserializes as empty).
    #[serde(default)]
    pub env: String,
}

/// A run's tasks: how many there are, and the ones still open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskTally {
    pub total: u32,
    /// Open tasks' ids, in order (see [`TaskState::is_open`]).
    pub open: Vec<String>,
}

/// What [`Store::finish_run`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEnd {
    /// The run is done now.
    Done(RunRow),
    /// It was done already; nothing changed.
    AlreadyDone(RunRow),
    /// These tasks are open: nothing changed.
    Open(Vec<String>),
    /// There is no such run.
    Missing,
}

/// The columns [`run_from_row`] reads, in order.
pub(crate) const RUN_COLS: &str =
    "id, project, started_at, ended_at, phase, paused, done_at, done_commit, done_summary";

pub(crate) fn run_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        project: r.get(1)?,
        started_at: r.get(2)?,
        ended_at: r.get(3)?,
        phase: r.get(4)?,
        paused: r.get(5)?,
        done_at: r.get(6)?,
        done_commit: r.get(7)?,
        done_summary: r.get(8)?,
    })
}

/// The project's open run, if it has one.
fn open_run(c: &Connection, project: &str) -> Result<Option<RunRow>, StoreError> {
    query_one(
        c,
        &format!("SELECT {RUN_COLS} FROM runs WHERE project = ?1 AND ended_at IS NULL ORDER BY id DESC LIMIT 1"),
        [project],
        run_from_row,
        "find the current run",
    )
}

/// The key in `meta` of the run's latest verdict on main.
fn main_test_key(run_id: i64) -> String {
    format!("main_test.{run_id}")
}

/// Stores the run's verdict on main, in the caller's transaction.
pub(crate) fn put_main_test(c: &Connection, run_id: i64, test: &MainTest) -> Result<(), StoreError> {
    let value = serde_json::to_string(test).map_err(|_| StoreError::Encode("main's done-test"))?;
    c.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![main_test_key(run_id), value],
    )
    .ctx("store main's done-test")
    .map(drop)
}

/// The run's task count and its open tasks, in the caller's transaction.
pub(crate) fn tally(c: &Connection, run_id: i64) -> Result<TaskTally, StoreError> {
    let rows: Vec<(String, TaskState)> = query_all(
        c,
        "SELECT id, state FROM tasks WHERE run_id = ?1 ORDER BY seq",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
        ("prepare a tally", "tally tasks"),
    )?;
    let total = u32::try_from(rows.len()).unwrap_or(u32::MAX);
    let open = rows.into_iter().filter(|(_, s)| s.is_open()).map(|(id, _)| id).collect();
    Ok(TaskTally { total, open })
}

/// Whether the run is done, in the caller's transaction. A run that does not exist is not.
pub(crate) fn is_done(c: &Connection, run_id: i64) -> Result<bool, StoreError> {
    let done: Option<Option<i64>> =
        query_one(c, "SELECT done_at FROM runs WHERE id = ?1", [run_id], |r| r.get(0), "read whether a run is done")?;
    Ok(done.flatten().is_some())
}

impl Store {
    /// The project's open run, if it has one: none is started.
    ///
    /// # Errors
    /// The read failed.
    pub async fn open_run(&self, project: &str) -> Result<Option<RunRow>, StoreError> {
        let project = project.to_owned();
        self.db.read(move |c| open_run(c, &project)).await
    }

    /// The runs of all projects that are not done and that no newer one replaced.
    ///
    /// # Errors
    /// The read failed.
    pub async fn unfinished_runs(&self) -> Result<Vec<i64>, StoreError> {
        let sql = "SELECT id FROM runs WHERE done_at IS NULL AND ended_at IS NULL ORDER BY id";
        self.db
            .read(move |c| query_all(c, sql, [], |r| r.get(0), ("prepare the runs", "list the unfinished runs")))
            .await
    }

    /// The project's open run, started now if there is none. A done run is still open: it stays
    /// current until the owner starts another.
    ///
    /// # Errors
    /// The read or the write failed.
    pub async fn current_run(&self, project: &str) -> Result<RunRow, StoreError> {
        let project = project.to_owned();
        // Nearly always there is one, and asking for it must not wait for the writer.
        let name = project.clone();
        if let Some(run) = self.db.read(move |c| open_run(c, &name)).await? {
            return Ok(run);
        }
        self.db
            .write(move |c| {
                // Another caller may have started it meanwhile.
                if let Some(run) = open_run(c, &project)? {
                    return Ok(run);
                }
                let now = now_ms();
                c.execute("INSERT INTO runs (project, started_at) VALUES (?1, ?2)", params![project, now])
                    .ctx("start a run")?;
                Ok(RunRow {
                    id: c.last_insert_rowid(),
                    project,
                    started_at: now,
                    ended_at: None,
                    phase: "discover".into(),
                    paused: false,
                    done_at: None,
                    done_commit: None,
                    done_summary: None,
                })
            })
            .await
    }

    /// Ends the project's current run (`ended_at` now, whatever its state) and opens its next
    /// run, returning the new row. Used by the explicit `run/new` action; a plain restart keeps
    /// using [`current_run`](Self::current_run).
    ///
    /// # Errors
    /// The write failed.
    pub async fn new_run(&self, project: &str) -> Result<RunRow, StoreError> {
        let project = project.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE runs SET ended_at = ?2 WHERE project = ?1 AND ended_at IS NULL",
                    params![project, now],
                )
                .ctx("end the current run")?;
                c.execute("INSERT INTO runs (project, started_at) VALUES (?1, ?2)", params![project, now])
                    .ctx("start a new run")?;
                Ok(RunRow {
                    id: c.last_insert_rowid(),
                    project,
                    started_at: now,
                    ended_at: None,
                    phase: "discover".into(),
                    paused: false,
                    done_at: None,
                    done_commit: None,
                    done_summary: None,
                })
            })
            .await
    }

    /// The run's number among its project's runs, 1 for the first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn run_number(&self, run: &RunRow) -> Result<u32, StoreError> {
        let (project, id) = (run.project.clone(), run.id);
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COUNT(*) FROM runs WHERE project = ?1 AND id <= ?2",
                    params![project, id],
                    |r| r.get(0),
                    "number a run",
                )
            })
            .await
    }

    /// # Errors
    /// The write failed.
    pub async fn set_run_paused(&self, run_id: i64, paused: bool) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                c.execute("UPDATE runs SET paused = ?2 WHERE id = ?1", params![run_id, paused])
                    .ctx("pause a run")
                    .map(drop)
            })
            .await
    }

    /// How many tasks the run has, and which are open.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn task_tally(&self, run_id: i64) -> Result<TaskTally, StoreError> {
        self.db.read(move |c| tally(c, run_id)).await
    }

    /// The run's latest verdict on main: the project's done-test on the commit it names.
    ///
    /// # Errors
    /// The read failed or the stored verdict is corrupt.
    pub async fn main_test(&self, run_id: i64) -> Result<Option<MainTest>, StoreError> {
        let Some(text) = self.meta(&main_test_key(run_id)).await? else { return Ok(None) };
        serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("main's done-test"))
    }

    /// Stores the run's verdict on main and, when it has counts, a tests-passing sample, in one
    /// transaction.
    ///
    /// # Errors
    /// The write failed.
    pub async fn record_main_test(&self, run_id: i64, test: &MainTest) -> Result<(), StoreError> {
        let test = test.clone();
        self.db
            .write(move |c| {
                put_main_test(c, run_id, &test)?;
                if let Some(t) = test.tests {
                    c.execute(
                        "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                        params![run_id, test.at, t.passed, t.passed.saturating_add(t.failed)],
                    )
                    .ctx("add a test sample")?;
                }
                Ok(())
            })
            .await
    }

    /// Ends the run as done on `commit` (main's), with `summary`, unless a task is open: the
    /// check and the write are one transaction, so a task added meanwhile keeps the run going.
    ///
    /// # Errors
    /// The write failed or a row is corrupt.
    pub async fn finish_run(&self, run_id: i64, commit: Option<&str>, summary: &str) -> Result<RunEnd, StoreError> {
        let (commit, summary) = (commit.map(str::to_owned), summary.to_owned());
        self.db
            .write(move |c| {
                let sql = format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1");
                let Some(run) = query_one(c, &sql, [run_id], run_from_row, "read a run")? else {
                    return Ok(RunEnd::Missing);
                };
                if run.is_done() {
                    return Ok(RunEnd::AlreadyDone(run));
                }
                let open = tally(c, run_id)?.open;
                if !open.is_empty() {
                    return Ok(RunEnd::Open(open));
                }
                let now = now_ms();
                c.execute(
                    "UPDATE runs SET done_at = ?2, done_commit = ?3, done_summary = ?4 WHERE id = ?1",
                    params![run_id, now, commit, summary],
                )
                .ctx("finish a run")?;
                Ok(RunEnd::Done(RunRow { done_at: Some(now), done_commit: commit, done_summary: Some(summary), ..run }))
            })
            .await
    }

    /// The run's agents by cluster and state, without those that retired: they are history.
    ///
    /// # Errors
    /// The read failed.
    pub async fn agent_counts(&self, run_id: i64) -> Result<Vec<AgentCount>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT cluster, state, COUNT(*) FROM agents
                     WHERE run_id = ?1 AND NOT (origin = 'extra' AND state = 'stopped' AND paused_reason = ?2)
                     GROUP BY cluster, state",
                    params![run_id, crate::agents::POOL_RETIRED_REASON],
                    |r| Ok(AgentCount { cluster: r.get(0)?, state: r.get(1)?, n: r.get(2)? }),
                    ("prepare agent counts", "count agents"),
                )
            })
            .await
    }

    /// The run's tasks by state.
    ///
    /// # Errors
    /// The read failed.
    pub async fn task_counts(&self, run_id: i64) -> Result<Vec<(String, u32)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT state, COUNT(*) FROM tasks WHERE run_id = ?1 GROUP BY state",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare task counts", "count tasks"),
                )
            })
            .await
    }

    /// The run's merged tasks by cluster: how far each cluster has come, for the feeder, which
    /// reads only the open tasks.
    ///
    /// # Errors
    /// The read failed.
    pub async fn merged_by_cluster(&self, run_id: i64) -> Result<Vec<(String, u32)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    MERGED_BY_CLUSTER,
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare merged counts", "count merged tasks"),
                )
            })
            .await
    }

    /// The run's done-test results, oldest first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn test_samples(&self, run_id: i64) -> Result<Vec<TestSample>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT at, passing, defined FROM test_samples WHERE run_id = ?1 ORDER BY at",
                    [run_id],
                    |r| Ok(TestSample { at: r.get(0)?, passing: r.get(1)?, defined: r.get(2)? }),
                    ("prepare test samples", "list test samples"),
                )
            })
            .await
    }

    /// The run's latest overseer reviews, newest first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn recent_reviews(&self, run_id: i64, limit: u32) -> Result<Vec<ReviewRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT at, summary FROM reviews WHERE run_id = ?1 ORDER BY at DESC, id DESC LIMIT ?2",
                    params![run_id, limit],
                    |r| Ok(ReviewRow { at: r.get(0)?, summary: r.get(1)? }),
                    ("prepare reviews", "list reviews"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    #[tokio::test]
    async fn a_project_keeps_its_open_run() {
        let (_d, s) = store().await;
        let r1 = s.current_run("demo").await.unwrap();
        assert_eq!(s.current_run("demo").await.unwrap(), r1);
        assert_eq!(s.run_number(&r1).await.unwrap(), 1);
        let other = s.current_run("other").await.unwrap();
        assert_ne!(other.id, r1.id);
        assert_eq!(s.run_number(&other).await.unwrap(), 1);
        s.set_run_paused(r1.id, true).await.unwrap();
        assert!(s.current_run("demo").await.unwrap().paused);
    }

    fn task(key: &str) -> crate::NewTask {
        crate::NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("task {key}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: crate::TaskData::default(),
        }
    }

    #[tokio::test]
    async fn a_run_is_done_once_and_only_with_no_task_open_and_stays_current() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap();
        assert!(!run.is_done());
        s.add_tasks(run.id, vec![task("a"), task("b"), task("c")]).await.unwrap().unwrap();
        s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
        s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
        assert_eq!(
            s.task_tally(run.id).await.unwrap(),
            TaskTally { total: 3, open: vec!["T-002".into(), "T-003".into()] }
        );
        assert_eq!(
            s.finish_run(run.id, Some("abc"), "done").await.unwrap(),
            RunEnd::Open(vec!["T-002".into(), "T-003".into()]),
            "held and ready tasks are open"
        );
        s.set_task_state("T-002", TaskState::Replaced, None).await.unwrap();
        s.set_task_state("T-003", TaskState::Merged, None).await.unwrap();
        let RunEnd::Done(done) = s.finish_run(run.id, Some("abc"), "3 tests passed").await.unwrap() else {
            panic!("the run should be done")
        };
        assert!(done.is_done());
        assert_eq!((done.done_commit.as_deref(), done.done_summary.as_deref()), (Some("abc"), Some("3 tests passed")));
        let current = s.current_run("demo").await.unwrap();
        assert_eq!(current, done, "a done run stays the current run: no new one starts");
        assert_eq!(s.run_by_id(run.id).await.unwrap(), Some(done.clone()));
        assert_eq!(s.finish_run(run.id, Some("def"), "again").await.unwrap(), RunEnd::AlreadyDone(done));
        assert_eq!(s.finish_run(999, None, "x").await.unwrap(), RunEnd::Missing);

        // A done run takes no new task.
        let refused = s.add_tasks(run.id, vec![task("late")]).await.unwrap();
        assert_eq!(refused, Err(crate::TaskProblem::RunDone));
        assert_eq!(s.task_tally(run.id).await.unwrap().total, 3);
    }

    #[tokio::test]
    async fn mains_verdict_is_kept_with_its_commit_and_samples_the_chart() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        assert_eq!(s.main_test(run).await.unwrap(), None);
        let failed = MainTest {
            commit: "abc".into(),
            passed: false,
            tests: Some(TestCounts { passed: 3, failed: 2 }),
            detail: "3 passed, 2 failed".into(),
            at: 5,
            env: String::new(),
        };
        s.record_main_test(run, &failed).await.unwrap();
        assert_eq!(s.main_test(run).await.unwrap(), Some(failed));
        let passed = MainTest {
            commit: "def".into(),
            passed: true,
            tests: None,
            detail: String::new(),
            at: 6,
            env: String::new(),
        };
        s.record_main_test(run, &passed).await.unwrap();
        assert_eq!(s.main_test(run).await.unwrap(), Some(passed), "the latest verdict replaces the one before");
        let samples = s.test_samples(run).await.unwrap();
        assert_eq!(samples, [TestSample { at: 5, passing: 3, defined: 5 }], "a verdict without counts adds no sample");
    }

    #[tokio::test]
    async fn main_test_env_defaults_empty_and_round_trips() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        let old: MainTest = serde_json::from_str(r#"{"commit":"abc","passed":true,"tests":null,"at":1}"#).unwrap();
        assert_eq!(old.env, "", "an old verdict without an environment digest reads as cache-off");
        let test = MainTest {
            commit: "abc".into(),
            passed: true,
            tests: Some(TestCounts { passed: 2, failed: 0 }),
            detail: String::new(),
            at: 7,
            env: "e".repeat(64),
        };
        s.record_main_test(run, &test).await.unwrap();
        assert_eq!(s.main_test(run).await.unwrap(), Some(test));
    }

    #[tokio::test]
    async fn counts_samples_and_reviews_read_what_was_written() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap();
        let id = run.id;
        s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES ('a1', {id}, 'core', 'build', 'busy', 0);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES ('a2', {id}, 'core', 'build', 'busy', 0);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin, paused_reason)
                     VALUES ('gone', {id}, 'core', 'build', 'stopped', 0, 'extra', 'pool: retired');
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t1', {id}, 'core', 'x', 'done', 0);
                 INSERT INTO test_samples VALUES ({id}, 20, 3, 10);
                 INSERT INTO test_samples VALUES ({id}, 10, 1, 10);
                 INSERT INTO reviews (run_id, at, summary) VALUES ({id}, 5, 'old');
                 INSERT INTO reviews (run_id, at, summary) VALUES ({id}, 9, 'new');"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();
        let agents = s.agent_counts(id).await.unwrap();
        assert_eq!(
            agents,
            [AgentCount { cluster: "core".into(), state: "busy".into(), n: 2 }],
            "who retired is not counted"
        );
        assert_eq!(s.task_counts(id).await.unwrap(), [("done".to_owned(), 1)]);
        let at: Vec<_> = s.test_samples(id).await.unwrap().into_iter().map(|t| t.at).collect();
        assert_eq!(at, [10, 20]);
        let reviews: Vec<_> = s.recent_reviews(id, 1).await.unwrap().into_iter().map(|r| r.summary).collect();
        assert_eq!(reviews, ["new"]);
    }

    #[tokio::test]
    async fn merged_tasks_are_counted_by_cluster_from_the_index() {
        let (_d, s) = store().await;
        let id = s.current_run("demo").await.unwrap().id;
        s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t1', {id}, 'web', 'x', 'merged', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t2', {id}, 'core', 'x', 'merged', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t3', {id}, 'core', 'x', 'merged', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t4', {id}, 'core', 'x', 'replaced', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t5', {id}, 'study', 'x', 'ready', 0);"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();
        assert_eq!(s.merged_by_cluster(id).await.unwrap(), [("core".to_owned(), 2), ("web".to_owned(), 1)]);
        let plan: Vec<String> =
            s.db.read(|c| {
                query_all(
                    c,
                    &format!("EXPLAIN QUERY PLAN {MERGED_BY_CLUSTER}"),
                    [1],
                    |r| r.get(3),
                    ("prepare a plan", "read a plan"),
                )
            })
            .await
            .unwrap();
        assert!(plan.iter().any(|l| l.contains("tasks_by_run (run_id=? AND state=?)")), "{plan:?}");
    }

    /// The Overview asks for the run with every build: an open one is read, not queued behind the
    /// writes. A store that takes no writes any more shows which it was.
    #[tokio::test]
    async fn an_open_run_is_found_without_the_writer() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap();
        s.close().await;
        assert_eq!(s.current_run("demo").await.unwrap(), run);
        assert!(matches!(s.current_run("new").await, Err(StoreError::Closed)), "a new run is written");
    }
}
