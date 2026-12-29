//! Work that is called done and changes nothing.

use crate::run::tools::closing::tests::World;
use andaime_store::TaskState;
use serde_json::json;

/// Seen live: one piece came to the reviewer empty seven times in a row, each time with a new report.
#[tokio::test]
async fn work_that_changes_nothing_is_not_handed_in() {
    let w = World::new().await;
    let main = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &main).await;
    let branch = format!("task/{id}");
    // In two steps: made at once on main, it would be the very commit that others bring.
    let own = w.git.commit_on(&main, &branch, "src/b.rs", "y = 1\n");
    let own = w.git.commit_on(&own, &branch, "src/b.rs", "y = 2\n");
    let same = w.git.land("src/b.rs", "y = 2\n").await;
    // Others brought the same to main meanwhile; or it took back what it had changed.
    let back = w.git.commit_on(&main, "gate/other", "src/a.rs", "x = 9\n");
    let back = w.git.commit_on(&back, "gate/other", "src/a.rs", "x = 1\n");
    for (n, head) in [&back, &own].into_iter().enumerate() {
        w.git.push(head, &branch);
        w.link.set("commit", &json!({"commit": head, "committed": true, "files": ["src/b.rs"]}));
        let r = w.finish(&caller, &format!("c{n}"), json!({})).await;
        assert!(r.is_error && !r.end, "{}", r.content);
        assert!(r.content.contains("nothing to merge"), "{}", r.content);
        assert_eq!(w.row(&id).await.state, TaskState::Running);
    }

    // What it says of main is then looked at there, though its branch has a commit that main does not have.
    w.link.set("checkout_status", &json!({"head": own, "clean": true}));
    w.link.set("sync", &json!({"merged": true, "head": same, "clean": true, "conflicts": []}));
    w.link.asked();
    let r = w.finish(&caller, "c3", json!({"outcome": "already_satisfied", "reason": "b is there"})).await;
    assert!(!r.content.contains("commits that main does not have"), "{}", r.content);
    assert_eq!(w.link.asked(), ["checkout_status", "sync", "shell"]);

    // Work that does change something goes to the gate as before.
    let more = w.git.commit_on(&same, &branch, "src/c.rs", "z = 3\n");
    w.link.set("commit", &json!({"commit": more, "committed": true, "files": ["src/c.rs"]}));
    let r = w.finish(&caller, "c4", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.row(&id).await.state, TaskState::Gate);
}
