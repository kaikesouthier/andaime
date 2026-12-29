//! A builder says that the test is wrong, and is answered while it waits.

use super::*;
use crate::run::prove::loop_tests::{Loop, asked_for};
use crate::run::prove::tool::{ProveTool, tell_auditor};
use crate::run::{Caller, ControllerTool, ModelRole};
use andaime_agent::HostResult;
use andaime_store::TaskState;
use serde_json::json;

const WHY: &str =
    "The test is wrong: it looks for a list named `plans`. /api answers {\"items\": []}, as the step says";

impl Loop {
    /// A builder of the next piece on A tries its work, which gets no further.
    async fn one_try(&mut self) -> (String, Caller) {
        let task = self.look().await.remove(0).task.id;
        let caller = self.build(&task, &[("src/door.rs", &format!("open({task})\n"))]).await;
        let tool = ProveTool::new(Arc::clone(&self.bench) as Arc<dyn WorkerLink>);
        assert!(!tool.call(&self.kit.ctx, &caller, &format!("p.{task}"), &json!({})).await.is_error);
        (task, caller)
    }

    async fn says(&self, caller: &Caller, n: u32) -> HostResult {
        self.finish(caller, &format!("f{n}"), json!({"outcome": "blocked", "reason": WHY})).await
    }

    async fn now_of(&self, task: &str) -> TaskState {
        self.kit.ctx.store.task(task).await.unwrap().unwrap().state
    }

    async fn known(&self) -> Doubt {
        Doubt::of(&self.kit.ctx, "A").await.unwrap()
    }
}

/// Four in five who said so were mistaken, and their work was given up all the same.
#[tokio::test]
async fn a_builder_who_blames_a_test_that_is_right_hears_what_is_missing_and_goes_on() {
    let mut l = Loop::new(&["A"]).await;
    let (task, caller) = l.one_try().await;
    let lacks = "`src/door.rs` answers before it is saved, so a customer sees an empty list";
    l.auditor_says(json!({"decision": "approve", "remarks": [lacks]}));
    let told = l.says(&caller, 1).await;
    assert!(!told.end && !told.is_error, "{}", told.content);
    for part in ["the test is right", "step 1 says", lacks, "call `prove` again: you have 5 runs left"] {
        assert!(told.content.contains(part), "{part}\n---\n{}", told.content);
    }
    assert_eq!(l.now_of(&task).await, TaskState::Running);
    let read = l.kit.script.next_request().await;
    for part in [
        "Somebody builds it, and with that work the test stops at step 1.",
        &format!("## What the builder of {task} says"),
        "Your workspace is the project with its work.",
        "say nothing there of how the test looks for it",
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }

    // It is answered twice. After that somebody else goes on, and the test is not looked at once more for that.
    l.auditor_says(json!({"decision": "approve"}));
    assert!(!l.says(&caller, 2).await.end);
    assert!(l.says(&caller, 3).await.end);
    assert_eq!((l.now_of(&task).await, l.kit.script.requests()), (TaskState::Paused, 2));
    l.look().await;
    assert_eq!(asked_for(&l.look().await), ["A"]);
    assert_eq!(l.kit.script.requests(), 2);
}

/// Its work was right, was never merged, and somebody else made it again once the test was mended.
#[tokio::test]
async fn work_that_a_wrong_test_refuses_lands_without_it() {
    let mut l = Loop::new(&["A"]).await;
    let (task, caller) = l.one_try().await;
    l.doubts("it looks for `plans`, and no name says so");
    let told = l.says(&caller, 1).await;
    assert!(!told.end && told.content.contains("You are right"), "{}", told.content);
    assert!(!told.content.contains("plans"), "nobody who builds hears how the test works: {}", told.content);
    let events = l.kit.ctx.store.recent_events(5).await.unwrap();
    assert!(events.iter().any(|e| e.title.starts_with("A: its test is wrong at step 1")), "{events:?}");

    // It is not measured by that test any more, and whoever reviews it knows.
    let row = l.kit.ctx.store.task(&task).await.unwrap().unwrap();
    let (asked, _) = tell_auditor(&l.kit.ctx, &row).await.unwrap().unwrap();
    assert!(asked.contains("found wrong"), "{asked}");
    let done = l.finish(&caller, "f2", json!({"outcome": "done"})).await;
    assert!(done.end && !done.is_error, "{}", done.content);
    assert_eq!(l.now_of(&task).await, TaskState::Gate);

    // The test is mended meanwhile, without another look at it.
    l.look().await;
    let (_, writer) = l.writers().await.remove(0);
    assert!(writer.title.starts_with("Mend the test of A: "), "{}", writer.title);
    assert_eq!(l.kit.script.requests(), 1);
}

/// Seen live: all that a builder had made was there only to please the test. It took that back as it was told, and two
/// reviewers sent the empty change back.
#[tokio::test]
async fn work_that_was_only_for_a_wrong_test_ends_without_a_review() {
    let mut l = Loop::new(&["A"]).await;
    l.git.land("src/door.rs", "shut()\n").await;
    let (task, caller) = l.one_try().await;
    l.doubts("it looks for `plans`, and no name says so");
    assert!(l.says(&caller, 1).await.content.contains("You are right"));

    let branch = format!("task/{task}");
    let own = l.git.rev(&branch).unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&own, &branch, &[("src/door.rs", "shut()\n")]);
    let main = l.git.land("src/wall.rs", "white()\n").await;
    let [_, _, merged] = l.git.merge(&branch, "main", &branch).unwrap();
    *l.bench.merged.lock().unwrap() = Some(merged);
    let done = l.finish(&caller, "f2", json!({"outcome": "done"})).await;
    assert!(done.end && !done.is_error, "{}", done.content);
    let row = l.kit.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, &row.data.result.unwrap()["commit"]), (TaskState::Merged, &json!(main)));
    assert!(l.git.rev(&branch).is_none(), "its branch holds nothing");
    assert_eq!(l.kit.script.requests(), 1, "nobody reviewed it");

    l.look().await;
    assert!(l.writers().await.remove(0).1.title.starts_with("Mend the test of A: "));
}

/// Seen live: tests and recipes change every quarter of an hour, and whoever had tried its work before that was
/// not answered at all. A new recipe alone changes nothing of what a step showed.
#[tokio::test]
async fn a_builder_whose_work_the_test_of_now_never_saw_tries_it_first() {
    let mut l = Loop::new(&["A"]).await;
    let (task, caller) = l.one_try().await;
    l.new_test("A", 40).await;
    let told = l.says(&caller, 1).await;
    assert!(!told.end && told.content.contains("Call `prove`, and go on"), "{}", told.content);
    assert_eq!((l.now_of(&task).await, l.kit.script.requests()), (TaskState::Running, 0));

    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    assert!(!tool.call(&l.kit.ctx, &caller, "p.again", &json!({})).await.is_error);
    l.new_recipe().await;
    l.auditor_says(json!({"decision": "approve", "remarks": ["the door stays shut"]}));
    let told = l.says(&caller, 2).await;
    assert!(told.content.contains("the test is right") && told.content.contains("stays shut"), "{}", told.content);
}

/// Seen live: the gate sent work back for something else, and its builder called the test wrong that had passed.
#[tokio::test]
async fn a_builder_whose_work_passed_the_test_mends_what_the_gate_named() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task.id;
    let caller = l.build(&task, &[("src/door.rs", "open()\n")]).await;
    *l.bench.green.lock().unwrap() = 3;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    assert!(!tool.call(&l.kit.ctx, &caller, "p.1", &json!({})).await.is_error);
    let told = l.says(&caller, 1).await;
    assert!(!told.end && told.content.contains("saw every step work"), "{}", told.content);
    assert_eq!((l.now_of(&task).await, l.kit.script.requests()), (TaskState::Running, 0));
}

#[tokio::test]
async fn what_is_no_claim_about_the_test_goes_to_the_next_one_at_once() {
    let mut l = Loop::new(&["A"]).await;
    let (task, caller) = l.one_try().await;
    let why = json!({"outcome": "blocked", "reason": "The page needs a server first"});
    assert!(l.finish(&caller, "f1", why).await.end);
    assert_eq!((l.now_of(&task).await, l.kit.script.requests()), (TaskState::Paused, 0));
    assert_eq!(l.known().await.answers(&task), 0);
}

/// The auditor cannot be asked: nobody waits for that.
#[tokio::test]
async fn where_nobody_can_say_the_work_goes_to_the_next_one() {
    let mut l = Loop::new(&["A"]).await;
    let (task, caller) = l.one_try().await;
    l.kit.models.over_budget(ModelRole::Audit, 1);
    let told = l.says(&caller, 1).await;
    assert!(told.end, "{}", told.content);
    assert_eq!((l.now_of(&task).await, l.known().await.answers(&task)), (TaskState::Paused, 1));
}
