use super::super::testkit::Kit;
use super::super::tests::{caller, with_request};
use super::super::{AddTasks, AmendTask, PLANNER, PlanRequest};
use super::remind;
use crate::run::{ControllerTool as _, GateSettings, RunCtx};
use andaime_store::{NewTask, TaskData, TaskState};
use serde_json::json;
use std::sync::Arc;

/// A task that `by` made to read the page of `name`.
async fn task_by(kit: &Kit, by: &str, name: &str) -> String {
    let data = TaskData {
        created_by: by.into(),
        description: format!("What does it say of {name}?"),
        done_test: format!("python3 -m unittest tests.test_{name}"),
        files: vec![format!("src/{name}.py")],
        ..TaskData::default()
    };
    let task = NewTask {
        key: "k".into(),
        cluster: "core".into(),
        title: format!("Read the page of {name}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data,
    };
    kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
}

/// A project that keeps the owner's words, or not, with a paused task of the owner's.
async fn paused(as_written: bool) -> (Kit, String) {
    let mut kit = Kit::new().await;
    let id = task_by(&kit, "owner", "delta").await;
    kit.ctx.store.set_task_state(&id, TaskState::Paused, None).await.unwrap();
    let mut settings = (*kit.ctx.settings).clone();
    settings.gate = GateSettings { as_written, ..settings.gate };
    kit.ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    (kit, id)
}

#[tokio::test]
async fn what_the_owner_handed_in_keeps_its_words_and_its_test() {
    let (kit, id) = paused(true).await;
    let data = || async { kit.ctx.store.task(&id).await.unwrap().unwrap().data };
    let was: TaskData = data().await;
    for (field, text) in [
        ("title", "Read another page"),
        ("description", "Something else"),
        ("contract", "Another form"),
        ("done_test", "python3 -m unittest tests.test_never"),
    ] {
        // One field of them is enough, whatever comes with it.
        let args = json!({"task": id, field: text, "files": ["src/z.py"], "requeue": true});
        let r = AmendTask.call(&kit.ctx, &caller(), "a", &args).await;
        assert!(r.is_error && r.content.contains(field) && r.content.contains("the owner handed in"), "{}", r.content);
    }
    assert_eq!(data().await, was, "nothing was written");

    // Where it works and when it goes on can be mended; words that are the same are no change.
    let args = json!({"task": id, "description": was.description, "done_test": was.done_test, "files": ["src/z.py"],
                      "requeue": true});
    let r = AmendTask.call(&kit.ctx, &caller(), "b", &args).await;
    assert!(!r.is_error && r.content.contains("Changed files."), "{}", r.content);
    let task = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.files.as_slice()), (TaskState::Ready, ["src/z.py".to_owned()].as_slice()));
    assert_eq!((task.data.description, task.data.done_test), (was.description, was.done_test));
}

#[tokio::test]
async fn no_other_task_takes_its_place() {
    for as_written in [true, false] {
        let (kit, id) = paused(as_written).await;
        let request = PlanRequest::reissue(&[id.as_str()], "repair it");
        with_request(&kit, PLANNER, 1, &request).await;
        let mut said = request.clone();
        remind(&kit.ctx, &mut said).await.unwrap();
        assert_eq!(said.reason.contains(&format!("the owner handed in {id}")), as_written, "{}", said.reason);
        let args = json!({"replaces": id, "tasks": [
            {"key": "a", "title": "Read it in parts", "description": "do it", "kind": "build", "cluster": "core",
             "done_test": "python3 -m unittest tests.test_parts", "files": ["src/parts.py"]}]});
        let r = AddTasks.call(&kit.ctx, &caller(), "a", &args).await;
        assert_eq!(r.is_error, as_written, "{}", r.content);
        assert_eq!(r.content.contains("no other task replaces it"), as_written, "{}", r.content);
        let state = kit.ctx.store.task(&id).await.unwrap().unwrap().state;
        assert_eq!(state, if as_written { TaskState::Paused } else { TaskState::Replaced });
    }
}

#[tokio::test]
async fn what_the_steering_made_itself_it_changes_as_before() {
    let change = async |kit: &Kit, id: &str| {
        AmendTask.call(&kit.ctx, &caller(), "a", &json!({"task": id, "description": "Something else"})).await
    };
    let (kit, owners) = paused(true).await;
    let own = task_by(&kit, PLANNER, "epsilon").await;
    let r = change(&kit, &own).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(change(&kit, &owners).await.is_error);
    let (free, owners) = paused(false).await;
    let r = change(&free, &owners).await;
    assert!(!r.is_error, "only where it is asked for: {}", r.content);
}
