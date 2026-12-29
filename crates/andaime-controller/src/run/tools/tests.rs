//! What a call says of its own work.

use super::*;

#[test]
fn test_counts_are_read_from_a_status_line() {
    assert_eq!(parse_counts("12 passed, 1 failed"), Some(TestCounts { passed: 12, failed: 1 }));
    assert_eq!(parse_counts("=== 3 passed in 0.2s ==="), Some(TestCounts { passed: 3, failed: 0 }));
    assert_eq!(parse_counts("all good"), None);
}

#[test]
fn a_status_block_is_always_an_object() {
    assert_eq!(status_of(&json!({"summary": "x"})), json!({"summary": "x"}));
    assert!(status_of(&json!("text")).is_object());
}

#[tokio::test]
async fn a_report_belongs_to_the_task_it_is_about() {
    let kit = crate::run::plan::testkit::Kit::new().await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    store.set_agent_work("builder-01", Some("T-001"), None).await.unwrap();
    let caller = testkit::builder_caller("T-001");
    let r = ReportTool.call(&kit.ctx, &caller, "x", &json!({"done": "the login works"})).await;
    assert!(!r.is_error, "{}", r.content);
    let told = async || store.agent("builder-01").await.unwrap().unwrap().data["status"].clone();
    assert_eq!(told().await, json!({"done": "the login works", "task": "T-001"}));
    store.set_agent_work("builder-01", Some("T-002"), None).await.unwrap();
    assert_eq!(told().await, Value::Null, "beside its next task it would read as if it were about that");
}
