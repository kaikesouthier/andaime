//! Which tasks a reader gets, and in what order.

use super::*;
use crate::tasks::testkit::task;
use crate::testing::store;
use crate::{Sql, TaskState};

#[tokio::test]
async fn open_tasks_leaves_out_the_closed_ones_and_names_every_open_state() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"]), task("c", &["a", "b"])]).await.unwrap().unwrap();
    let all = s.tasks(run).await.unwrap();
    let open = s.open_tasks(run).await.unwrap();
    assert_eq!(open, all, "the same rows, dependencies included");
    for row in &open {
        assert_eq!(row, &s.task(&row.id).await.unwrap().unwrap(), "dependencies included for {}", row.id);
    }
    let ids = |tasks: Vec<TaskRow>| tasks.into_iter().map(|t| t.id).collect::<Vec<_>>();
    for state in ["waiting", "ready", "running", "gate", "paused", "sent_back", "merged", "replaced"] {
        // Every state the enum knows is either named by the query or closed.
        s.db.write(move |c| c.execute("UPDATE tasks SET state = ?1 WHERE id = 'T-001'", [state]).ctx("set a state"))
            .await
            .unwrap();
        let closed = matches!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Merged | TaskState::Replaced);
        assert_eq!(ids(s.open_tasks(run).await.unwrap()).contains(&"T-001".to_owned()), !closed, "{state}");
    }
    let plan: Vec<String> =
        s.db.read(move |c| {
            query_all(
                c,
                "EXPLAIN QUERY PLAN SELECT data FROM tasks WHERE run_id = 1
                     AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back') ORDER BY +seq",
                [],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(plan.iter().any(|l| l.contains("tasks_by_run (run_id=? AND state=?)")), "{plan:?}");
}

#[tokio::test]
async fn project_tasks_over_covers_older_runs_and_ended_runs_after_the_grace() {
    let (_d, s) = store().await;
    let old = s.current_run("p").await.unwrap().id;
    s.add_tasks(old, vec![task("old merged", &[]), task("old open", &[])]).await.unwrap().unwrap();
    s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    // The owner starts another run: the old one is ended, and its open task will never resume.
    let new = s.new_run("p").await.unwrap().id;
    s.add_tasks(new, vec![task("new open", &[]), task("new merged", &[])]).await.unwrap().unwrap();
    s.set_task_state("T-004", TaskState::Merged, None).await.unwrap();
    let other = s.current_run("q").await.unwrap().id;
    s.add_tasks(other, vec![task("other merged", &[])]).await.unwrap().unwrap();
    s.set_task_state("T-005", TaskState::Merged, None).await.unwrap();
    s.db.write(move |c| {
        c.execute("UPDATE tasks SET updated_at = 10 WHERE id = 'T-001'", []).ctx("set a time")?;
        c.execute("UPDATE tasks SET updated_at = 10 WHERE id = 'T-004'", []).ctx("set a time")?;
        c.execute("UPDATE tasks SET updated_at = 10 WHERE id = 'T-005'", []).ctx("set a time")?;
        c.execute("UPDATE runs SET ended_at = 50 WHERE id = ?1", [old]).ctx("end the run")?;
        c.execute("UPDATE runs SET done_at = 80 WHERE id = ?1", [new]).ctx("finish the run")?;
        Ok(())
    })
    .await
    .unwrap();
    let over = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<HashSet<_>>();
    // T-001 ended; T-002 was open in the run that ended; T-004 is merged in the new run.
    // T-003 is open in the new run, whose own end is still past the grace at 60.
    assert_eq!(
        s.project_tasks_over("p", 60).await.unwrap(),
        over(&["T-001", "T-002", "T-004"]),
        "the ended run's task goes, and the new run's merged one; its open one waits"
    );
    assert_eq!(s.project_tasks_over("p", 100).await.unwrap(), over(&["T-001", "T-002", "T-003", "T-004"]));
    assert_eq!(s.project_tasks_over("p", 5).await.unwrap(), over(&[]), "nothing ended by then");
    assert_eq!(s.project_task_ids("p").await.unwrap(), over(&["T-001", "T-002", "T-003", "T-004"]));
}

#[tokio::test]
async fn merged_tasks_come_last_merged_first_a_page_at_a_time() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let batch = vec![task("a", &[]), task("b", &["a"]), task("c", &["a", "b"]), task("d", &[]), task("e", &[])];
    s.add_tasks(run, batch).await.unwrap().unwrap();
    s.db.write(|c| {
        for (id, state, at) in
            [("T-001", "merged", 30), ("T-002", "merged", 10), ("T-003", "merged", 30), ("T-004", "replaced", 40)]
        {
            c.execute("UPDATE tasks SET state = ?2, updated_at = ?3 WHERE id = ?1", params![id, state, at])
                .ctx("set a state")?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let over = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<HashSet<_>>();
    assert_eq!(s.tasks_over(run, 30).await.unwrap(), over(&["T-001", "T-002", "T-003"]));
    assert_eq!(s.tasks_over(run, 29).await.unwrap(), over(&["T-002"]), "those that ended by then");
    let page = async |offset, limit| s.merged_tasks(run, offset, limit).await.unwrap();
    let ids = |tasks: &[TaskRow]| tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    let all = page(0, 10).await;
    assert_eq!(ids(&all), ["T-003", "T-001", "T-002"], "the last merged first, then the last planned");
    for row in &all {
        assert_eq!(row, &s.task(&row.id).await.unwrap().unwrap(), "dependencies included for {}", row.id);
    }
    assert_eq!(ids(&page(1, 1).await), ["T-001"]);
    assert!(page(3, 10).await.is_empty());
    assert!(s.merged_tasks(run + 1, 0, 10).await.unwrap().is_empty());
    let plan: Vec<String> =
        s.db.read(|c| {
            query_all(
                c,
                &format!("EXPLAIN QUERY PLAN {MERGED_TASKS}"),
                params![1, 10, 0],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(plan.iter().any(|l| l.contains("tasks_by_run (run_id=? AND state=?)")), "{plan:?}");
    assert!(!plan.iter().any(|l| l.starts_with("SCAN tasks")), "{plan:?}");
}

#[tokio::test]
async fn task_titles_resolve_by_id_and_leave_unknown_ids_out() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let other = s.current_run("q").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
    s.add_tasks(other, vec![task("elsewhere", &[])]).await.unwrap().unwrap();
    // Closed tasks keep resolving, as a gate row or a worker's agent can still name them.
    s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    assert!(s.task_titles(&[]).await.unwrap().is_empty());
    let ids = ["T-001", "T-003", "T-999"].map(str::to_owned);
    let titles = s.task_titles(&ids).await.unwrap();
    assert_eq!(titles.len(), 2, "{titles:?}");
    assert_eq!(titles.get("T-001").map(String::as_str), Some("task a"));
    assert_eq!(titles.get("T-003").map(String::as_str), Some("task elsewhere"));
    assert!(!titles.contains_key("T-999"));
}

#[tokio::test]
async fn closed_task_queries_since_skip_older_tasks_and_other_runs() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let other = s.current_run("q").await.unwrap().id;
    let research = |key: &str, deps: &[&str]| {
        let mut t = task(key, deps);
        t.kind = "research".into();
        t.data.done_test = String::new();
        t
    };
    s.add_tasks(run, vec![research("a", &[]), research("b", &["a"]), task("c", &["a"]), research("d", &[])])
        .await
        .unwrap()
        .unwrap();
    s.add_tasks(other, vec![research("elsewhere", &[])]).await.unwrap().unwrap();
    s.db.write(|c| {
        for (id, state, at) in [
            ("T-001", "merged", 20),
            ("T-002", "replaced", 25),
            ("T-003", "merged", 40),
            ("T-004", "merged", 15),
            ("T-005", "merged", 50),
        ] {
            c.execute("UPDATE tasks SET state = ?2, updated_at = ?3 WHERE id = ?1", params![id, state, at])
                .ctx("set a state")?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let ids = |tasks: &[TaskRow]| tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    let closed = s.closed_research_tasks_since(run, 20).await.unwrap();
    assert_eq!(ids(&closed), ["T-001", "T-002"], "closed research tasks since, in plan order");
    assert_eq!(closed[0], s.task("T-001").await.unwrap().unwrap(), "dependencies included");
    assert_eq!(ids(&s.closed_research_tasks_since(run, 25).await.unwrap()), ["T-002"]);
    assert_eq!(ids(&s.closed_research_tasks_since(other, 20).await.unwrap()), ["T-005"]);

    let merged = s.merged_tasks_since(run, 20).await.unwrap();
    assert_eq!(ids(&merged), ["T-003", "T-001"], "merged tasks since, latest first");
    assert_eq!(merged[0], s.task("T-003").await.unwrap().unwrap(), "dependencies included");
    assert_eq!(ids(&s.merged_tasks_since(run, 40).await.unwrap()), ["T-003"]);
    assert_eq!(ids(&s.merged_tasks_since(other, 20).await.unwrap()), ["T-005"]);

    let closed_plan: Vec<String> =
        s.db.read(|c| {
            query_all(
                c,
                "EXPLAIN QUERY PLAN SELECT data FROM tasks WHERE run_id = 1
                     AND state IN ('merged', 'replaced') AND kind = 'research' AND updated_at >= 20",
                [],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(closed_plan.iter().any(|l| l.contains("USING INDEX tasks_by_run")), "{closed_plan:?}");
    assert!(!closed_plan.iter().any(|l| l.starts_with("SCAN tasks")), "{closed_plan:?}");
    let merged_plan: Vec<String> =
        s.db.read(|c| {
            query_all(
                c,
                "EXPLAIN QUERY PLAN SELECT data FROM tasks WHERE run_id = 1 AND state = 'merged' AND updated_at >= 20",
                [],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(merged_plan.iter().any(|l| l.contains("USING INDEX tasks_by_run")), "{merged_plan:?}");
    assert!(!merged_plan.iter().any(|l| l.starts_with("SCAN tasks")), "{merged_plan:?}");
}

#[tokio::test]
async fn dependent_count_and_other_open_outcome_task_are_run_scoped() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let other = s.current_run("q").await.unwrap().id;
    let with_outcome = |key: &str, outcome: &str, deps: &[&str]| {
        let mut t = task(key, deps);
        t.data.outcome = Some(outcome.into());
        t
    };
    s.add_tasks(
        run,
        vec![task("a", &[]), with_outcome("b", "A", &["a"]), task("c", &["a"]), with_outcome("d", "A", &[])],
    )
    .await
    .unwrap()
    .unwrap();
    s.add_tasks(other, vec![with_outcome("elsewhere", "A", &[])]).await.unwrap().unwrap();
    assert_eq!(s.count_task_dependents(run, "T-001").await.unwrap(), 2);
    s.set_task_state("T-003", TaskState::Merged, None).await.unwrap();
    assert_eq!(
        s.count_task_dependents(run, "T-001").await.unwrap(),
        2,
        "closed dependents count as the run's full scan counted them"
    );
    assert_eq!(s.count_task_dependents(run, "T-002").await.unwrap(), 0);
    // A dependency row naming the task from another run's task is not the run's.
    s.db.write(|c| {
        c.execute("INSERT INTO task_deps (task_id, depends_on) VALUES ('T-005', 'T-001')", [])
            .ctx("add a cross-run dependency")
            .map(drop)
    })
    .await
    .unwrap();
    assert_eq!(s.count_task_dependents(run, "T-001").await.unwrap(), 2, "only tasks of the run count");
    assert_eq!(s.count_task_dependents(other, "T-001").await.unwrap(), 1);

    assert!(s.has_other_open_outcome_task(run, "A", "T-004").await.unwrap());
    assert!(s.has_other_open_outcome_task(run, "A", "T-002").await.unwrap());
    assert!(
        !s.has_other_open_outcome_task(other, "A", "T-005").await.unwrap(),
        "another run's open task of the same outcome does not count"
    );
    for id in ["T-002", "T-004"] {
        s.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    assert!(!s.has_other_open_outcome_task(run, "A", "T-002").await.unwrap(), "closed siblings do not count");
    assert!(!s.has_other_open_outcome_task(run, "A", "T-004").await.unwrap(), "closed siblings do not count");
    assert!(!s.has_other_open_outcome_task(run, "B", "T-002").await.unwrap());

    let sqls = [
        (
            "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.task_id
             WHERE t.run_id = 1 AND d.depends_on = 'T-001'",
            "task_deps_reverse",
        ),
        (
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE run_id = 1
             AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back')
             AND id <> 'T-002' AND json_valid(data) AND json_extract(data, '$.outcome') = 'A')",
            "tasks_by_run",
        ),
    ];
    for (sql, want) in sqls {
        let plan: Vec<String> =
            s.db.read(move |c| {
                query_all(c, &format!("EXPLAIN QUERY PLAN {sql}"), [], |r| r.get(3), ("prepare a plan", "read a plan"))
            })
            .await
            .unwrap();
        assert!(plan.iter().any(|l| l.contains(want)), "{sql}\nexpected {want}: {plan:?}");
    }
}
