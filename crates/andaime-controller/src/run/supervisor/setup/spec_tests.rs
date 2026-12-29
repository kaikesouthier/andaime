//! What an agent is offered, and whose turn comes first.

use super::*;
use crate::run::supervisor::setup::testkit::{SetupLink, setup_world};
use andaime_store::{NewTask, TaskData};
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
    assert_eq!((urgency(&task, 0), urgency(&task, 1)), (Priority::Normal, Priority::Path));
    task.data.send_backs = 1;
    assert_eq!(urgency(&task, 0), Priority::Path);
    (task.data.send_backs, task.data.mends) = (0, 2);
    assert_eq!(urgency(&task, 0), Priority::Path, "it repairs what broke");
    task.priority = "low".into();
    assert_eq!(urgency(&task, 1), priority_of("low"), "what the plan holds back stays back");
    task.data.send_backs = 1;
    assert_eq!(urgency(&task, 0), Priority::Normal, "until it is nearly done");
}
