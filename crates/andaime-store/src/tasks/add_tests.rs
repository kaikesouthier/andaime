//! A batch is numbered and written as a whole, or not at all.

use super::*;
use crate::TaskState;
use crate::tasks::testkit::task;
use crate::testing::store;

#[tokio::test]
async fn a_batch_is_numbered_and_only_free_tasks_start_ready() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let ids = s
        .add_tasks(run, vec![task("model", &[]), task("api", &["model"]), task("cli", &["model", "api"])])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-001", "T-002", "T-003"]);
    let tasks = s.tasks(run).await.unwrap();
    let states: Vec<_> = tasks.iter().map(|t| t.state).collect();
    assert_eq!(states, [TaskState::Ready, TaskState::Waiting, TaskState::Waiting]);
    assert_eq!(tasks[2].deps, ["T-001", "T-002"]);
    let more = s.add_tasks(run, vec![task("", &["T-001"])]).await.unwrap().unwrap();
    assert_eq!(more, ["T-004"], "numbers go on; existing ids work as dependencies");
}

#[tokio::test]
async fn bad_batches_add_nothing() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let e = s.add_tasks(run, vec![task("a", &["nope"])]).await.unwrap().unwrap_err();
    assert!(matches!(e, TaskProblem::UnknownDep(_, d) if d == "nope"));
    let e = s.add_tasks(run, vec![task("a", &["b"]), task("b", &["a"])]).await.unwrap().unwrap_err();
    assert!(matches!(e, TaskProblem::Cycle(_)));
    assert!(s.tasks(run).await.unwrap().is_empty());
}
