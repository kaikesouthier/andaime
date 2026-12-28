//! What the oversight reads and writes besides the task graph: the run's phase, the overseer's
//! reviews, an agent's recent turns, and which of its tool calls failed on the worker. Also the
//! graph's part of a split: retiring the task a re-plan's batch replaces.

use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskProblem, TaskState, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// One stored message of an agent's session, as JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRow {
    pub seq: u64,
    pub at: i64,
    pub message: String,
}

/// The latest messages of one session, for the rules in code and the watchdogs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentTurns {
    pub started_at: i64,
    /// Oldest first; the task packet (seq 0) is left out.
    pub turns: Vec<TurnRow>,
}

/// The information the store needs to retire one or more tasks in a replacement batch.
pub(crate) struct ReplacementInfo {
    /// Every task that waits on any replaced task, directly or transitively, plus the replaced
    /// tasks themselves: the replacing batch must not wait on any of them.
    pub below: HashSet<String>,
    /// The root task of the longest replacement lineage being replaced.
    pub lineage_root: String,
    /// The new tasks' depth in that lineage (max replaced depth + 1).
    pub reissue_depth: u32,
    /// The highest automatic-reissue count of the replaced tasks, inherited by the new tasks.
    pub auto_reissues: u32,
}

/// Checks that every task in `olds` may be replaced: a task of the run that nobody works on,
/// that is not in the gate, merged or replaced already, and with no open helper children.
/// Returns the union of everything that waits on any of them (directly or not) plus the
/// replacement lineage information for the new tasks.
pub(crate) fn replaceable_many(
    c: &Connection,
    run_id: i64,
    olds: &[String],
) -> Result<Result<ReplacementInfo, TaskProblem>, StoreError> {
    let mut seen = HashSet::new();
    let mut below = HashSet::new();
    let mut root: Option<String> = None;
    let mut depth = 0u32;
    let mut auto_reissues = 0u32;
    for old in olds {
        let old = old.trim();
        if old.is_empty() {
            return Ok(Err(TaskProblem::NotReplaceable(String::new(), "the task id is empty".into())));
        }
        if !seen.insert(old.to_owned()) {
            return Ok(Err(TaskProblem::NotReplaceable(old.to_owned(), "it is named twice".into())));
        }
        let row: Option<(TaskState, String)> = query_one(
            c,
            "SELECT state, data FROM tasks WHERE id = ?1 AND run_id = ?2",
            params![old, run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
            "read the task to replace",
        )?;
        let Some((state, raw)) = row else {
            return Ok(Err(TaskProblem::NotReplaceable(old.to_owned(), "it is not a task of this run".into())));
        };
        if matches!(state, TaskState::Running | TaskState::Gate | TaskState::Merged | TaskState::Replaced) {
            return Ok(Err(TaskProblem::NotReplaceable(old.to_owned(), format!("it is {state}"))));
        }
        let open_children: Vec<(String, TaskState)> = query_all(
            c,
            "SELECT id, state FROM tasks
             WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
               AND state NOT IN ('merged', 'replaced')
             ORDER BY seq",
            params![run_id, old],
            |r| Ok((r.get(0)?, r.get(1)?)),
            ("prepare open helper children", "list open helper children"),
        )?;
        if !open_children.is_empty() {
            let list: Vec<String> = open_children.iter().map(|(id, state)| format!("{id} {state}")).collect();
            return Ok(Err(TaskProblem::NotReplaceable(
                old.to_owned(),
                format!("it has open helper tasks ({})", list.join(", ")),
            )));
        }
        let data: crate::TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
        if root.is_none()
            && let Some(existing) = &data.lineage_root
        {
            root = Some(existing.clone());
        }
        depth = depth.max(data.reissue_depth);
        auto_reissues = auto_reissues.max(data.auto_reissues);
        let below_old: HashSet<String> = query_all(
            c,
            "WITH RECURSIVE below (id) AS
               (SELECT ?1 UNION SELECT d.task_id FROM task_deps d JOIN below b ON d.depends_on = b.id)
             SELECT id FROM below",
            [old],
            |r| r.get(0),
            ("prepare what waits on a task", "list what waits on a task"),
        )?
        .into_iter()
        .collect();
        below.extend(below_old);
    }
    let lineage_root = root.or_else(|| olds.first().map(|o| o.trim().to_owned())).unwrap_or_default();
    Ok(Ok(ReplacementInfo { below, lineage_root, reissue_depth: depth.saturating_add(1), auto_reissues }))
}

/// Retires every task in `olds` for the tasks in `new`: every task that waited on one of them
/// (and is not replaced itself) waits on all new tasks instead, the old rows become `replaced`
/// with no owner, their `replaced_by` lineage records the new ids, and their active claims are
/// deactivated.
pub(crate) fn retire_many(c: &Connection, olds: &[String], new: &[String]) -> Result<(), StoreError> {
    let old_set: HashSet<&str> = olds.iter().map(String::as_str).collect();
    for old in olds {
        let dependents: Vec<String> = query_all(
            c,
            "SELECT d.task_id FROM task_deps d JOIN tasks t ON t.id = d.task_id
             WHERE d.depends_on = ?1 AND t.state <> 'replaced'",
            [old],
            |r| r.get(0),
            ("prepare a task's dependents", "list a task's dependents"),
        )?;
        for d in dependents {
            if old_set.contains(d.as_str()) {
                continue;
            }
            c.execute("DELETE FROM task_deps WHERE task_id = ?1 AND depends_on = ?2", params![d, old])
                .ctx("unlink a replaced task")?;
            for n in new {
                c.execute("INSERT OR IGNORE INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", params![d, n])
                    .ctx("wait on a replacing task")?;
            }
        }
        c.execute("DELETE FROM task_deps WHERE task_id = ?1", [old]).ctx("drop a replaced task's dependencies")?;
        let now = now_ms();
        let raw: Option<String> =
            query_one(c, "SELECT data FROM tasks WHERE id = ?1", [old], |r| r.get(0), "read a replaced task's data")?;
        if let Some(raw) = raw {
            let mut data: crate::TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
            data.replaced_by = new.to_vec();
            data.repair_pending = false;
            let encoded = serde_json::to_string(&data).map_err(|_| StoreError::Encode("task data"))?;
            c.execute(
                "UPDATE tasks SET state = 'replaced', owner = NULL, data = ?2, updated_at = ?3 WHERE id = ?1",
                params![old, encoded, now],
            )
            .ctx("retire a replaced task")?;
        } else {
            c.execute(
                "UPDATE tasks SET state = 'replaced', owner = NULL, updated_at = ?2 WHERE id = ?1",
                params![old, now],
            )
            .ctx("retire a replaced task")?;
        }
        crate::claims::deactivate(c, old, now)?;
    }
    Ok(())
}

/// The failed execs with an id in a range. The `+` keeps SQLite on the ids: it would rather look
/// `state` up in its index, and then read every failed exec of the store.
const FAILED_EXECS: &str = "SELECT id FROM execs WHERE id >= ?1 AND id < ?2 AND +state = 'failed' ORDER BY id";

impl Store {
    /// Moves the run to `phase`. Returns whether the run exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_run_phase(&self, run_id: i64, phase: &str) -> Result<bool, StoreError> {
        let phase = phase.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE runs SET phase = ?2 WHERE id = ?1", params![run_id, phase])
                    .ctx("set a run's phase")
                    .map(|n| n == 1)
            })
            .await
    }

    /// Records one overseer review.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_review(&self, run_id: i64, summary: &str) -> Result<(), StoreError> {
        let summary = summary.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO reviews (run_id, at, summary) VALUES (?1, ?2, ?3)",
                    params![run_id, now_ms(), summary],
                )
                .ctx("record a review")
                .map(drop)
            })
            .await
    }

    /// The latest `limit` messages of an agent's session, oldest first, or `None` if there is
    /// no such session.
    ///
    /// # Errors
    /// The read failed.
    pub async fn recent_turns(&self, agent: &str, session: u32, limit: u32) -> Result<Option<RecentTurns>, StoreError> {
        let agent = agent.to_owned();
        self.db
            .read(move |c| {
                let started_at: Option<i64> = query_one(
                    c,
                    "SELECT started_at FROM agent_sessions WHERE agent_id = ?1 AND session = ?2",
                    params![agent, session],
                    |r| r.get(0),
                    "read a session's start",
                )?;
                let Some(started_at) = started_at else { return Ok(None) };
                let mut turns: Vec<TurnRow> = query_all(
                    c,
                    "SELECT seq, at, message FROM agent_messages WHERE agent_id = ?1 AND session = ?2 AND seq > 0
                     ORDER BY seq DESC LIMIT ?3",
                    params![agent, session, limit],
                    |r| {
                        Ok(TurnRow {
                            seq: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                            at: r.get(1)?,
                            message: r.get(2)?,
                        })
                    },
                    ("prepare recent turns", "read recent turns"),
                )?;
                turns.reverse();
                Ok(Some(RecentTurns { started_at, turns }))
            })
            .await
    }

    /// The ids of the session's execs that ended in an error (`<agent>.<session>.<seq>.<n>`).
    ///
    /// # Errors
    /// The read failed.
    pub async fn failed_execs(&self, agent: &str, session: u32) -> Result<Vec<String>, StoreError> {
        // Every id of the session sorts between `a.3.` and `a.3/` ('/' follows '.').
        let low = format!("{agent}.{session}.");
        let high = format!("{agent}.{session}/");
        self.db
            .read(move |c| {
                query_all(c, FAILED_EXECS, [low, high], |r| r.get(0), ("prepare failed execs", "list failed execs"))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::FAILED_EXECS;
    use crate::query::query_all;
    use crate::testing::store;
    use crate::workers::tests::enrolled;
    use crate::{BatchOptions, NewAgent, NewExec, NewTask, TaskData, TaskProblem, TaskState};
    use andaime_core::ToolOutput;
    use serde_json::json;

    fn task(key: &str, deps: &[&str]) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("task {key}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            data: TaskData::default(),
        }
    }

    fn replacing(old: &str) -> BatchOptions {
        BatchOptions { replaces: Some(old.into()), marker: None }
    }

    /// Review D: a split task stayed paused and its dependents waited on it forever.
    #[tokio::test]
    async fn a_replaced_task_is_retired_and_its_dependents_wait_on_the_new_tasks() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        // T-001 <- T-002 <- T-003, and T-004 on its own.
        s.add_tasks(run, vec![task("big", &[]), task("api", &["big"]), task("ui", &["api"]), task("logo", &[])])
            .await
            .unwrap()
            .unwrap();
        s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap();
        s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
        let pieces = vec![task("parser", &["T-004"]), task("loader", &["parser"])];
        let ids = s.add_tasks_with(run, pieces, replacing("T-001")).await.unwrap().unwrap();
        assert_eq!(ids, ["T-005", "T-006"]);
        let big = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((big.state, big.owner), (TaskState::Replaced, None));
        assert_eq!(s.task("T-002").await.unwrap().unwrap().deps, ["T-005", "T-006"]);
        assert_eq!(s.task("T-003").await.unwrap().unwrap().deps, ["T-002"], "only direct dependents move");
        for id in ["T-004", "T-005", "T-006"] {
            s.set_task_state(id, TaskState::Merged, None).await.unwrap();
        }
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Ready);

        // Nothing new may wait on a replaced task.
        let e = s.add_tasks(run, vec![task("late", &["T-001"])]).await.unwrap().unwrap_err();
        assert!(matches!(e, TaskProblem::ReplacedDep(_, d) if d == "T-001"));
    }

    #[tokio::test]
    async fn multi_target_replacement_repoints_all_dependents_and_records_lineage() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        // T-001 and T-002 are both needed by T-003, which T-004 waits on.
        s.add_tasks(run, vec![task("a", &[]), task("b", &[]), task("both", &["a", "b"]), task("after", &["both"])])
            .await
            .unwrap()
            .unwrap();
        let ids = s
            .add_tasks_with_admission(
                run,
                vec![task("x", &[]), task("y", &[]), task("z", &["x"])],
                BatchOptions::default(),
                vec!["T-001".into(), "T-002".into()],
                crate::AdmissionPolicy::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-005", "T-006", "T-007"]);
        for old in ["T-001", "T-002"] {
            let row = s.task(old).await.unwrap().unwrap();
            assert_eq!(row.state, TaskState::Replaced, "{old}");
            assert_eq!(row.data.replaced_by, ids, "{old} records every replacement");
        }
        let both = s.task("T-003").await.unwrap().unwrap();
        assert_eq!(both.deps, ["T-005", "T-006", "T-007"], "the dependent waits on every replacement");
        assert_eq!(s.task("T-004").await.unwrap().unwrap().deps, ["T-003"], "transitive dependents stay direct");
        let x = s.task("T-005").await.unwrap().unwrap();
        assert_eq!(x.data.replaces, ["T-001", "T-002"]);
        assert_eq!(x.data.lineage_root.as_deref(), Some("T-001"));
        assert_eq!(x.data.reissue_depth, 1);
        // Replacing a replacement continues the lineage.
        let next = s
            .add_tasks_with_admission(
                run,
                vec![task("x2", &[])],
                BatchOptions::default(),
                vec!["T-005".into()],
                crate::AdmissionPolicy::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let x2 = s.task(&next[0]).await.unwrap().unwrap();
        assert_eq!(x2.data.lineage_root.as_deref(), Some("T-001"));
        assert_eq!(x2.data.reissue_depth, 2);
        assert_eq!(x2.data.replaces, ["T-005"]);
        assert_eq!(
            s.task("T-003").await.unwrap().unwrap().deps,
            ["T-006", "T-007", "T-008"],
            "dependents follow the second replacement too"
        );
        // A replacement that waits on a dependent of any replaced task is refused atomically.
        let refused = s
            .add_tasks_with_admission(
                run,
                vec![task("bad", &["T-003"])],
                BatchOptions::default(),
                vec!["T-006".into()],
                crate::AdmissionPolicy::default(),
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&refused, TaskProblem::WaitsOnReplaced(_, d) if d == "T-003"), "{refused}");
        // Every target must be replaceable: one merged target refuses the whole batch.
        s.set_task_state("T-007", TaskState::Merged, None).await.unwrap();
        let refused = s
            .add_tasks_with_admission(
                run,
                vec![task("late", &[])],
                BatchOptions::default(),
                vec!["T-006".into(), "T-007".into()],
                crate::AdmissionPolicy::default(),
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::NotReplaceable(id, why) if id == "T-007" && why == "it is merged"),
            "{refused}"
        );
        assert_eq!(s.task("T-006").await.unwrap().unwrap().state, TaskState::Ready, "partial refusal writes nothing");
    }

    #[tokio::test]
    async fn a_replacement_that_would_wait_on_itself_or_a_task_in_work_is_refused() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("big", &[]), task("api", &["big"]), task("ui", &["api"]), task("busy", &[])])
            .await
            .unwrap()
            .unwrap();
        // The pieces would wait on T-003, which waits on T-001 through T-002: a cycle once T-002
        // waits on the pieces.
        let e = s.add_tasks_with(run, vec![task("x", &["T-003"])], replacing("T-001")).await.unwrap().unwrap_err();
        assert!(matches!(&e, TaskProblem::WaitsOnReplaced(_, d) if d == "T-003"), "{e}");
        let e = s.add_tasks_with(run, vec![task("x", &["T-001"])], replacing("T-001")).await.unwrap().unwrap_err();
        assert!(matches!(&e, TaskProblem::WaitsOnReplaced(_, d) if d == "T-001"), "{e}");
        s.claim_task("T-004", "builder-01", TaskData::default()).await.unwrap();
        let e = s.add_tasks_with(run, vec![task("x", &[])], replacing("T-004")).await.unwrap().unwrap_err();
        assert_eq!(e, TaskProblem::NotReplaceable("T-004".into(), "it is running".into()));
        let e = s.add_tasks_with(run, vec![], replacing("T-001")).await.unwrap().unwrap_err();
        assert!(matches!(e, TaskProblem::NotReplaceable(..)), "an empty batch would set its dependents free");
        let other = s.current_run("q").await.unwrap().id;
        let e = s.add_tasks_with(other, vec![task("x", &[])], replacing("T-001")).await.unwrap().unwrap_err();
        assert!(matches!(e, TaskProblem::NotReplaceable(..)), "{e}");
        let tasks = s.tasks(run).await.unwrap();
        assert_eq!(tasks.len(), 4, "a refused batch adds nothing");
        assert_eq!(tasks[0].state, TaskState::Ready);
        assert_eq!(tasks[1].deps, ["T-001"]);
    }

    /// Review D: dependencies were looked up in every run.
    #[tokio::test]
    async fn a_dependency_is_a_task_of_the_same_run() {
        let (_d, s) = store().await;
        let other = s.current_run("q").await.unwrap().id;
        s.add_tasks(other, vec![task("theirs", &[])]).await.unwrap().unwrap();
        let run = s.current_run("p").await.unwrap().id;
        let e = s.add_tasks(run, vec![task("mine", &["T-001"])]).await.unwrap().unwrap_err();
        assert!(matches!(e, TaskProblem::UnknownDep(_, d) if d == "T-001"));
    }

    /// Review D: `add_tasks` wrote its replay marker after the tasks committed, so a crash
    /// between the two added the tasks twice on the repeat.
    #[tokio::test]
    async fn a_batchs_marker_is_written_with_its_tasks() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let marked = BatchOptions { replaces: None, marker: Some("exec:master-plan.1.2.0".into()) };
        let ids =
            s.add_tasks_with(run, vec![task("a", &[]), task("b", &["a"])], marked.clone()).await.unwrap().unwrap();
        assert_eq!(s.meta("exec:master-plan.1.2.0").await.unwrap().as_deref(), Some(r#"["T-001","T-002"]"#));
        assert_eq!(ids, ["T-001", "T-002"]);
        let refused = BatchOptions { replaces: None, marker: Some("exec:master-plan.1.3.0".into()) };
        s.add_tasks_with(run, vec![task("c", &["T-404"])], refused).await.unwrap().unwrap_err();
        assert_eq!(s.meta("exec:master-plan.1.3.0").await.unwrap(), None, "a refused batch is not marked");
    }

    #[tokio::test]
    async fn phase_and_reviews_are_recorded() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap();
        assert!(s.set_run_phase(run.id, "build").await.unwrap());
        assert!(!s.set_run_phase(run.id + 99, "build").await.unwrap());
        assert_eq!(s.current_run("demo").await.unwrap().phase, "build");
        s.add_review(run.id, "all well").await.unwrap();
        let reviews = s.recent_reviews(run.id, 5).await.unwrap();
        assert_eq!(reviews.iter().map(|r| r.summary.as_str()).collect::<Vec<_>>(), ["all well"]);
    }

    #[tokio::test]
    async fn recent_turns_are_the_newest_oldest_first() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap();
        s.upsert_agent(NewAgent { id: "b-01".into(), run_id: run.id, cluster: "core".into(), role: "builder".into() })
            .await
            .unwrap();
        assert_eq!(s.recent_turns("b-01", 1, 10).await.unwrap(), None);
        let session = s.start_agent_session("b-01", "task", None, "packet").await.unwrap();
        for seq in 1..=5 {
            s.put_message("b-01", session, seq, &format!("m{seq}"), None).await.unwrap();
        }
        let got = s.recent_turns("b-01", session, 3).await.unwrap().unwrap();
        assert_eq!(got.turns.iter().map(|t| t.seq).collect::<Vec<_>>(), [3, 4, 5]);
        assert_eq!(got.turns[2].message, "m5");
        assert!(got.started_at > 0);
    }

    #[tokio::test]
    async fn failed_execs_are_those_of_the_session() {
        let (_d, s) = store().await;
        let w = enrolled(&s, "w").await;
        let exec = |id: &str| NewExec {
            id: Some(id.into()),
            worker_id: w.clone(),
            tool: "read".into(),
            input: json!({"path": "a"}),
            cwd: None,
            timeout_secs: 5,
            requested_by: "b-01".into(),
        };
        for (id, failed) in [
            ("b-01.2.4.0", true),
            ("b-01.2.4.1", false),
            ("b-01.2.9.0", true),
            ("b-01.3.1.0", true),
            ("b-011.2.1.0", true),
        ] {
            s.create_exec(exec(id)).await.unwrap();
            let out = if failed { ToolOutput::error("no") } else { ToolOutput::ok("yes") };
            s.finish_exec(id, &out, 1).await.unwrap();
        }
        assert_eq!(s.failed_execs("b-01", 2).await.unwrap(), ["b-01.2.4.0", "b-01.2.9.0"]);

        // A long run has tens of thousands of failed calls, nearly all of them other sessions'.
        s.optimize().await.unwrap();
        let plan: Vec<String> =
            s.db.read(|c| {
                query_all(
                    c,
                    &format!("EXPLAIN QUERY PLAN {FAILED_EXECS}"),
                    ["a", "b"],
                    |r| r.get(3),
                    ("plan", "read a plan"),
                )
            })
            .await
            .unwrap();
        assert!(plan.len() == 1 && plan[0].contains("(id>? AND id<?)"), "{plan:?}");
    }
}
