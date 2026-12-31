//! What an agent is offered, and whose turn comes first.

use super::*;
use crate::run::supervisor::setup::testkit::{SetupLink, setup_world};
use andaime_store::{NewTask, OutcomeData, TaskData, TaskState};
use std::sync::Arc;

#[tokio::test]
async fn nobody_is_offered_a_tool_that_only_refuses() {
    let kit = crate::run::testkit::Kit::new().await;
    let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
    let task = |kind: &str, outcome: Option<&str>| NewTask {
        title: "Work".into(),
        cluster: "core".into(),
        kind: kind.into(),
        data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
        ..NewTask::default()
    };
    let all = vec![task("research", Some("A1")), task("build", Some("A1")), task("research", None)];
    let ids = store.add_tasks(run, all).await.unwrap().unwrap();
    // Who writes the test of an outcome, who builds it, and who finds something out.
    for (id, has) in ids.iter().zip([[false, true, false], [true, false, true], [false, false, true]]) {
        let task = store.task(id).await.unwrap().unwrap();
        assert_eq!([PROVE, TRY_TEST, NOTE].map(|tool| of_use(&task, tool)), has, "{id}");
        assert!(of_use(&task, "shell"));
    }
}

#[tokio::test]
async fn work_that_others_wait_for_and_repairs_go_first() {
    let mut task = setup_world(Arc::new(SetupLink::default())).await.task;
    task.priority = "normal".into();
    assert_eq!((urgency(&task, false, false), urgency(&task, true, false)), (Priority::Normal, Priority::Path));
    task.data.send_backs = 1;
    assert_eq!(urgency(&task, false, false), Priority::Path);
    (task.data.send_backs, task.data.mends) = (0, 2);
    assert_eq!(urgency(&task, false, false), Priority::Path, "it repairs what broke");
    task.priority = "low".into();
    assert_eq!(urgency(&task, true, false), priority_of("low"), "what the plan holds back stays back");
    task.data.send_backs = 1;
    assert_eq!(urgency(&task, false, false), Priority::Normal, "until it is nearly done");

    // What only improves a goal is no piece of it.
    assert_eq!(urgency(&task, false, true), Priority::Normal);
    task.priority = "path".into();
    assert_eq!((urgency(&task, false, false), urgency(&task, false, true)), (Priority::Path, Priority::Goal));
}

/// Seen live: the parts of a piece are ordinary work, and the last of them was all a goal waited for.
#[tokio::test]
async fn the_last_part_of_a_goal_goes_first_and_the_others_when_something_waits_for_them() {
    let w = setup_world(Arc::new(SetupLink::default())).await;
    let data = OutcomeData { says: "It works".into(), ..OutcomeData::default() };
    w.store.put_outcome(&w.ctx.settings.project, "A", 1, data).await.unwrap();
    let mut task = w.task.clone();
    (task.priority, task.data.outcome) = ("normal".into(), Some("A".into()));
    w.store.set_task_data(&task.id, &task.data).await.unwrap();
    let part = NewTask { title: "Another part".into(), cluster: task.cluster.clone(), ..NewTask::default() };
    let part = NewTask { data: task.data.clone(), deps: vec![task.id.clone()], ..part };
    let other = w.store.add_tasks(w.ctx.run_id, vec![part]).await.unwrap().unwrap().remove(0);
    let of = async |task: &TaskRow| w.sup.urgency_of(task).await.unwrap();
    assert_eq!(of(&task).await, (Priority::Goal, 1), "the other part waits for it");
    let last = w.store.task(&other).await.unwrap().unwrap();
    let last = TaskRow { priority: "normal".into(), ..last };
    assert_eq!(of(&last).await, (Priority::Path, 0));
    w.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    assert_eq!(of(&last).await, (Priority::Goal, 0), "nothing else is left of A");
}

/// Another run's open tasks and this run's merged tasks must not make a goal wait; any dependent
/// of this run, even one already merged, still counts.
#[tokio::test]
async fn urgency_counts_only_this_runs_dependents_and_open_pieces() {
    let w = setup_world(Arc::new(SetupLink::default())).await;
    let data = OutcomeData { says: "It works".into(), ..OutcomeData::default() };
    w.store.put_outcome(&w.ctx.settings.project, "A", 1, data).await.unwrap();
    let piece = |title: &str, outcome: Option<&str>, deps: Vec<String>| NewTask {
        title: title.into(),
        cluster: "build".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps,
        data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
        ..NewTask::default()
    };
    let task =
        w.store.add_tasks(w.ctx.run_id, vec![piece("piece", Some("A"), Vec::new())]).await.unwrap().unwrap().remove(0);
    let task_row = w.store.task(&task).await.unwrap().unwrap();
    let of = async |t: &TaskRow| w.sup.urgency_of(t).await.unwrap();
    assert_eq!(of(&task_row).await, (Priority::Goal, 0), "the only open piece of A");
    // Another run's open piece of A is not this run's sibling.
    let other = w.store.current_run("other").await.unwrap().id;
    w.store.add_tasks(other, vec![piece("elsewhere", Some("A"), Vec::new())]).await.unwrap().unwrap();
    assert_eq!(of(&task_row).await, (Priority::Goal, 0), "another run's task is not this run's");
    // A merged sibling of this run does not make A wait either.
    let closed =
        w.store.add_tasks(w.ctx.run_id, vec![piece("closed", Some("A"), Vec::new())]).await.unwrap().unwrap().remove(0);
    w.store.set_task_state(&closed, TaskState::Merged, None).await.unwrap();
    assert_eq!(of(&task_row).await, (Priority::Goal, 0), "a merged sibling does not count");
    // An open sibling of A in this run makes A wait for more.
    let _sib = w
        .store
        .add_tasks(w.ctx.run_id, vec![piece("sibling", Some("A"), Vec::new())])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    assert_eq!(of(&task_row).await, (Priority::Path, 0), "another open piece of A makes A wait");
    // A dependent of any state counts, as the full scan counted it.
    let dep = w
        .store
        .add_tasks(w.ctx.run_id, vec![piece("dependent", None, vec![task.clone()])])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    assert_eq!(of(&task_row).await, (Priority::Goal, 1));
    w.store.set_task_state(&dep, TaskState::Merged, None).await.unwrap();
    assert_eq!(of(&task_row).await, (Priority::Goal, 1), "a merged dependent still counts");
}
