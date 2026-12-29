//! What a search of the notes finds.

use super::*;
use crate::run::plan::testkit::Kit;
use crate::run::tools::testkit::builder_caller;
use andaime_agent::Role;
use andaime_store::{NewTask, TaskData};

#[tokio::test]
async fn note_search_finds_shared_notes_by_words_or_newest_and_bounds_its_output() {
    let kit = Kit::new().await;
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let long_body = format!("unique marker {}", "detail ".repeat(400));
    for (agent, task, title, body) in [
        ("builder-01", Some("T-001"), "SQLite indexes", "Use CREATE INDEX on links(code)."),
        ("research-01", None, "Deployment note", "The panel runs on port 7300."),
        ("builder-01", Some("T-002"), "Long note", long_body.as_str()),
    ] {
        let added = kit
            .ctx
            .store
            .add_note(NewNote {
                run_id: kit.ctx.run_id,
                agent_id: agent.into(),
                task_id: task.map(str::to_owned),
                title: title.into(),
                body: body.into(),
            })
            .await
            .unwrap();
        assert!(added);
    }
    let r = NoteSearchTool.call(&kit.ctx, &caller, "n1", &json!({"query": "sqlite index"})).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("Found 1 note for `sqlite index`:"), "{}", r.content);
    assert!(
        r.content.contains("SQLite indexes")
            && r.content.contains("CREATE INDEX")
            && r.content.contains("from builder-01, task T-001"),
        "{}",
        r.content
    );
    assert!(!r.content.contains("Deployment note"), "{}", r.content);

    let latest = NoteSearchTool.call(&kit.ctx, &caller, "n2", &json!({"limit": 2})).await;
    assert!(!latest.is_error, "{}", latest.content);
    assert!(latest.content.starts_with("Latest 2 notes:"), "{}", latest.content);
    assert!(latest.content.contains("Long note") && latest.content.contains("Deployment note"), "{}", latest.content);
    assert!(!latest.content.contains("SQLite indexes"), "{}", latest.content);
    assert!(latest.content.contains("unique marker") && latest.content.contains("[note cut"), "{}", latest.content);

    let none = NoteSearchTool.call(&kit.ctx, &caller, "n3", &json!({"query": "zzzzqqqq"})).await;
    assert!(none.content.contains("No notes match `zzzzqqqq`."), "{}", none.content);
    let bad = NoteSearchTool.call(&kit.ctx, &caller, "n4", &json!({"limit": 0})).await;
    assert!(bad.is_error && bad.content.contains("between 1 and 10"), "{}", bad.content);
    let bad = NoteSearchTool.call(&kit.ctx, &caller, "n5", &json!({"surprise": true})).await;
    assert!(bad.is_error && bad.content.contains("invalid input"), "{}", bad.content);
    assert!(NoteSearchTool.read_only());
}

/// What the test of an outcome asks stays away from those who build it.
#[tokio::test]
async fn who_writes_a_test_leaves_no_notes() {
    let kit = Kit::new().await;
    let task = |kind: &str| NewTask {
        cluster: "core".into(),
        title: "Write the test".into(),
        kind: kind.into(),
        data: TaskData { outcome: Some("A1".into()), ..TaskData::default() },
        ..NewTask::default()
    };
    let both = vec![task("research"), task("build")];
    let ids = kit.ctx.store.add_tasks(kit.ctx.run_id, both).await.unwrap().unwrap();
    let args = json!({"title": "A1", "body": "The test pays twice."});
    let said = NoteTool.call(&kit.ctx, &builder_caller(&ids[0]), "c1", &args).await;
    assert!(said.is_error && said.content.contains("leaves no notes"), "{}", said.content);
    let said = NoteTool.call(&kit.ctx, &builder_caller(&ids[1]), "c2", &args).await;
    assert_eq!((said.is_error, said.content.as_str()), (false, "Noted."));
}

#[tokio::test]
async fn note_search_reports_an_empty_memory() {
    let kit = Kit::new().await;
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: None };
    let r = NoteSearchTool.call(&kit.ctx, &caller, "n1", &json!({})).await;
    assert!(!r.is_error && r.content.contains("No notes have been left"), "{}", r.content);
}
