//! A finished test that its writer wants to give back.

use super::{Loop, draft_of_b};
use crate::run::prove::*;
use serde_json::json;

/// Seen live: the reader of a finished mend said that the product does not have a page yet. Its writer took that for the
/// end of it and gave the test back, and the next one began with the old test. That happened to 74 tests in four days.
#[tokio::test]
async fn a_finished_test_is_not_lost_because_its_reader_was_mistaken() {
    let mut l = Loop::new(&["A"]).await;
    let piece = l.look().await.remove(0).task.id;
    l.doubts("it types a name");
    l.merge(&piece).await;
    assert!(l.look().await.is_empty() && l.look().await.is_empty());
    l.kit.script.next_request().await;

    let files = draft_of_b().into_iter().map(|(name, text)| (name.replace("/B/", "/A/"), text)).collect::<Vec<_>>();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (name.as_str(), text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    let commit = |l: &Loop, id: &str| {
        *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    };
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    let (first, writer) = l.writer("A").await;
    commit(&l, &first);
    l.auditor_says(json!({"decision": "send_back", "reasons": ["the product has no page /pay"]}));
    let r = l.finish(&writer, "c1", json!({})).await;
    assert!(r.is_error && r.content.contains("- the product has no page /pay"), "{}", r.content);
    assert!(r.content.contains("Where a reason is mistaken, leave the test as it is there"), "{}", r.content);
    let seen = l.kit.script.seen();
    let reviewer = seen.last().expect("the test reviewer asked its model");
    assert_eq!(reviewer.system, andaime_agent::system_prompt(andaime_agent::Role::TestReviewer, None));
    assert!(reviewer.system.contains("# Role: test reviewer"));
    assert!(!reviewer.system.contains("You review one task's change before it merges"));
    l.kit.script.next_request().await;

    let back = json!({"outcome": "blocked", "reason": "There is no such page in the product"});
    let r = l.finish(&writer, "c2", back.clone()).await;
    assert!(r.is_error && !r.end && r.content.contains("the test you made is good"), "{}", r.content);
    assert!(r.content.contains("asked for this last:\n- the product has no page /pay"), "{}", r.content);
    assert!(l.finish(&writer, "c3", back).await.end, "it is told once");

    // The next one goes on from it, and what it says reaches the next reader.
    l.doubts("it types a name");
    for _ in 0..4 {
        assert!(l.look().await.is_empty(), "nobody builds for it");
    }
    l.kit.script.next_request().await;
    let (next, writer) = l.writer("A").await;
    assert_ne!(next, first);
    let task = l.kit.ctx.store.task(&next).await.unwrap().unwrap();
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    for part in
        [format!("**{first} has mended it before you").as_str(), "    | There is no such page", "- it types a name"]
    {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    let laid = write::lay(&l.kit.ctx, &task).await.unwrap().concat();
    assert!(laid.contains("test/b.py"), "{laid}");
    commit(&l, &next);
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&writer, "d1", json!({"done": "builders make that page"})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let read = l.kit.script.next_request().await;
    assert!(read.contains("- the product has no page /pay") && read.contains("> builders make that page"), "{read}");

    // It is the test now, and no draft that somebody has to go on from.
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(!told.contains("before you"), "{told}");
}
