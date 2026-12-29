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
    assert_eq!(s.open_tasks(run).await.unwrap(), all, "the same rows, dependencies included");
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
    assert_eq!(all[0], s.task("T-003").await.unwrap().unwrap(), "the same row, dependencies included");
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
