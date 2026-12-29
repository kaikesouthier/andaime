//! The list is kept, and stays short.

use super::*;
use crate::run::plan::testkit::Kit;
use crate::run::tools::testkit::builder_caller;

#[tokio::test]
async fn todo_saves_a_bounded_checklist_on_the_agent_row() {
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let caller = builder_caller("T-001");
    let args = json!({"items": [{"text": "Read the API", "done": true}, {"text": "Write the tests"}]});
    let r = TodoTool.call(&kit.ctx, &caller, "t1", &args).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.starts_with("Checklist saved (1 of 2 done):"), "{}", r.content);
    assert!(r.content.contains("[x] 1. Read the API"), "{}", r.content);
    assert!(r.content.contains("[ ] 2. Write the tests"), "{}", r.content);
    let row = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(row.data["todo"]["items"][0]["text"], "Read the API");
    assert_eq!(row.data["todo"]["items"][0]["done"], true);
    assert_eq!(row.data["todo"]["items"][1]["done"], false);

    // A repeated call with the same exec id stores the same list and answers the same.
    let again = TodoTool.call(&kit.ctx, &caller, "t1", &args).await;
    assert_eq!(again, r);

    let cleared = TodoTool.call(&kit.ctx, &caller, "t2", &json!({"items": []})).await;
    assert!(!cleared.is_error && cleared.content.contains("Checklist cleared"), "{}", cleared.content);
    let row = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(row.data["todo"]["items"].as_array().map(Vec::len), Some(0));

    for (args, want) in [
        (json!({"items": [{"text": "  "}]}), "item 1 is empty"),
        (json!({"items": [{"text": "x".repeat(201)}]}), "longer than 200"),
        (json!({"items": (0..41).map(|i| json!({"text": format!("step {i}")})).collect::<Vec<_>>()}), "more than 40"),
        (json!({"items": [{"text": "a", "extra": true}]}), "unknown field"),
        (json!({"items": "not a list"}), "invalid input"),
        (json!({}), "missing field"),
    ] {
        let r = TodoTool.call(&kit.ctx, &caller, "bad", &args).await;
        assert!(r.is_error && r.content.contains(want), "missing {want:?} in {}", r.content);
    }
    // A too-long list in total is refused too.
    let many =
        json!({"items": (0..35).map(|i| json!({"text": format!("{i:03} {}", "y".repeat(190))})).collect::<Vec<_>>()});
    let r = TodoTool.call(&kit.ctx, &caller, "long", &many).await;
    assert!(r.is_error && r.content.contains("longer than 6000"), "{}", r.content);
}
