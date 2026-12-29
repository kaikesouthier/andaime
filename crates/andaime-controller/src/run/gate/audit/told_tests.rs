use super::{CHARS, names, told};
use crate::run::overseer::{OVERSEER_WROTE, OWNER_WROTE};
use crate::run::testkit::Kit;
use andaime_store::{Level, NewEvent};

#[test]
fn a_task_is_named_by_its_whole_id() {
    for text in ["T-114 (the page): leave it", "drop it (T-114)", "for T-114's sake", "T-114/T-115"] {
        assert!(names(text, "T-114"), "{text}");
    }
    for text in ["T-1142: go on", "XT-114", "nothing", ""] {
        assert!(!names(text, "T-114"), "{text}");
    }
}

#[tokio::test]
async fn an_auditor_hears_what_was_said_about_its_task_only() {
    let kit = Kit::new().await;
    let id = kit.add_task("The page").await;
    assert_eq!(id, "T-001");
    let task = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(told(&kit.ctx, &task).await.unwrap(), "");

    let wrote = async |kind: &'static str, title: &str, detail: &str| {
        let title = format!("{title}builder-01");
        let event =
            NewEvent { level: Level::Info, kind, subject: "x".into(), title, detail: detail.into(), link: "agents" };
        kit.ctx.store.add_event(event).await.unwrap();
    };
    wrote("overseer", OVERSEER_WROTE, "T-001: the page\nis T-002's, leave it.").await;
    wrote("overseer", OVERSEER_WROTE, "You are idle.").await;
    wrote("overseer", OVERSEER_WROTE, &format!("T-001 {}", "long ".repeat(CHARS))).await;
    wrote("agent", OWNER_WROTE, "T-001 works already.").await;
    let said = told(&kit.ctx, &task).await.unwrap();
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines.len(), 3, "{said}");
    assert_eq!(lines[0], "- The overseer: T-001: the page is T-002's, leave it.");
    assert!(lines[1].ends_with(" …") && lines[1].chars().count() < CHARS + 40, "{said}");
    assert_eq!(lines[2], "- The owner: T-001 works already.");
}
