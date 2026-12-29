//! A batch is added as a whole, or refused with all that is wrong in it.

use super::*;
use crate::run::RunEvent;
use crate::run::control::MAX_TITLE_CHARS;
use crate::run::names::PLANNER;
use crate::run::plan::args::{MAX_COMMAND_CHARS, MAX_LIST, MAX_TEXT_CHARS};
use crate::run::plan::tests::{caller, research, task, with_policy};
use crate::run::testkit::Kit;
use andaime_store::{LeaseMode, LeasePolicy, TaskState};

#[tokio::test]
async fn add_tasks_adds_a_batch_with_dependencies_by_key_and_by_id() {
    let kit = Kit::new().await;
    let first = kit.add_task("Foundation").await;
    let mut events = kit.ctx.events.subscribe();
    let args = json!({"tasks": [task("model", &[first.as_str()]), task("api", &["model"])]});
    let r = AddTasks.call(&kit.ctx, &caller(), "master-plan.1.1.0", &args).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(r.content, "Added 2 tasks: model = T-002, api = T-003.");
    assert_eq!(events.try_recv().unwrap(), RunEvent::Plan);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    assert_eq!(tasks.len(), 3);
    assert_eq!(tasks[1].deps, std::slice::from_ref(&first));
    assert_eq!(tasks[2].deps, ["T-002"]);
    assert_eq!(tasks[2].state, TaskState::Waiting);
    assert_eq!(tasks[2].data.created_by, PLANNER);
    assert_eq!(tasks[2].data.files, ["src/a.py"]);

    // The same call again, after a restart, adds nothing and answers the same.
    let again = AddTasks.call(&kit.ctx, &caller(), "master-plan.1.1.0", &args).await;
    assert_eq!(again, r);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 3);
}

#[tokio::test]
async fn add_tasks_refuses_unknown_dependencies_and_cycles_and_adds_nothing() {
    let kit = Kit::new().await;
    let unknown = json!({"tasks": [task("a", &["T-404"])]});
    let r = AddTasks.call(&kit.ctx, &caller(), "e1", &unknown).await;
    assert!(r.is_error);
    assert!(r.content.contains("\"T-404\", which is neither a task of this run nor in this batch"), "{}", r.content);
    let cycle = json!({"tasks": [task("a", &["b"]), task("b", &["a"])]});
    let r = AddTasks.call(&kit.ctx, &caller(), "e2", &cycle).await;
    assert!(r.is_error && r.content.contains("cycle"), "{}", r.content);
    assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty());
}

#[tokio::test]
async fn add_tasks_lists_every_problem_of_a_batch() {
    let kit = Kit::new().await;
    let args = json!({"tasks": [
        {"key": "a", "title": "A", "kind": "build", "cluster": "nowhere", "done_test": "t", "files": ["x"]},
        {"key": "a", "title": "B", "kind": "research", "cluster": "core"},
        {"key": "c", "title": "C", "kind": "build", "cluster": "core", "priority": "urgent"},
        {"key": "d", "title": "D", "kind": "deploy", "cluster": "core", "done_test": "t", "files": ["["]},
    ]});
    let r = AddTasks.call(&kit.ctx, &caller(), "e1", &args).await;
    assert!(r.is_error);
    for want in [
        "there is no cluster \"nowhere\"; the clusters are core, study",
        "the key is used twice",
        "cluster `core` is a Builder cluster, so it cannot take a research task",
        "a build task needs a `done_test`",
        "a build task needs `files`",
        "`priority` must be one of path, normal, improve",
        "`kind` must be `build` or `research`",
        "is not a valid glob",
    ] {
        assert!(r.content.contains(want), "missing {want:?} in {}", r.content);
    }
    let bad = AddTasks.call(&kit.ctx, &caller(), "e2", &json!({"tasks": "all of them"})).await;
    assert!(bad.is_error && bad.content.contains("do not fit add_tasks"), "{}", bad.content);
    assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty());
}

/// Review D: titles were stored as the plan master wrote them, any length and lines, and
/// went raw into every digest and packet.
#[tokio::test]
async fn add_tasks_takes_a_title_of_one_short_line_and_bounded_text() {
    let kit = Kit::new().await;
    let with = |field: &str, value: Value| {
        let mut t = task("a", &[]);
        t[field] = value;
        json!({"tasks": [t]})
    };
    for (field, value, want) in [
        ("title", json!("Parse\n## Escalations"), "`title` must be one line"),
        ("title", json!("Parse\u{1b}[2J"), "`title` must be one line"),
        ("title", json!("x".repeat(MAX_TITLE_CHARS + 1)), "`title` has 121 characters"),
        ("description", json!("d".repeat(MAX_TEXT_CHARS + 1)), "`description` has"),
        ("done_test", json!("t".repeat(MAX_COMMAND_CHARS + 1)), "`done_test` has"),
        ("files", json!(vec!["src/a.py"; MAX_LIST + 1]), "`files` has 65 entries"),
    ] {
        let r = AddTasks.call(&kit.ctx, &caller(), "e1", &with(field, value)).await;
        assert!(r.is_error && r.content.contains(want), "{field}: {}", r.content);
    }
    let r = AddTasks.call(&kit.ctx, &caller(), "e2", &with("title", json!("  Parse the config\n"))).await;
    assert!(!r.is_error, "a line break at the end is trimmed: {}", r.content);
    assert_eq!(kit.ctx.store.task("T-001").await.unwrap().unwrap().title, "Parse the config");
}

/// Review D: the replay marker was written after the tasks committed.
#[tokio::test]
async fn a_split_repeated_after_a_restart_answers_the_same_and_adds_nothing() {
    let kit = Kit::new().await;
    let first = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [task("big", &[])]})).await;
    assert!(!first.is_error, "{}", first.content);
    let args = json!({"replaces": "T-001", "tasks": [task("a", &[]), task("b", &["a"])]});
    let r = AddTasks.call(&kit.ctx, &caller(), "master-plan.2.1.0", &args).await;
    assert_eq!(
        r.content,
        "Added 2 tasks: a = T-002, b = T-003. They replace T-001: it is retired, and the tasks that waited on it \
         wait on them."
    );
    assert_eq!(kit.ctx.store.meta("exec:master-plan.2.1.0").await.unwrap().as_deref(), Some(r#"["T-002","T-003"]"#));
    let again = AddTasks.call(&kit.ctx, &caller(), "master-plan.2.1.0", &args).await;
    assert_eq!(again, r);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 3);
    // A marker written before the ids were kept holds the answer itself.
    kit.ctx.store.set_meta("exec:old", "Added 1 tasks: x = T-009.").await.unwrap();
    let old = AddTasks.call(&kit.ctx, &caller(), "old", &args).await;
    assert_eq!(old.content, "Added 1 tasks: x = T-009.");
    // Replacing it again, or replacing a task that is worked on, is refused.
    let r = AddTasks.call(&kit.ctx, &caller(), "e3", &args).await;
    assert!(r.is_error && r.content.contains("T-001 cannot be replaced: it is replaced"), "{}", r.content);
}

/// Seen live: a goal waited hours for two parts of an urgent piece that nobody took for urgent.
#[tokio::test]
async fn the_pieces_of_a_task_are_as_urgent_as_it_was() {
    let kit = Kit::new().await;
    let with = |key: &str, priority: &str| {
        let mut task = task(key, &[]);
        task["priority"] = json!(priority);
        task["done_test"] = json!(format!("test -f src/{key}.py"));
        task["files"] = json!([format!("src/{key}.py")]);
        task
    };
    let added = json!({"tasks": [with("big", "path"), with("wish", "improve")]});
    let r = AddTasks.call(&kit.ctx, &caller(), "e1", &added).await;
    assert!(!r.is_error, "{}", r.content);
    for (id, pieces, want) in [
        ("T-001", [with("a", "path"), with("b", "improve"), with("c", "normal")], ["path"; 3]),
        ("T-002", [with("d", "path"), with("e", "improve"), with("f", "normal")], ["path", "improve", "normal"]),
    ] {
        let r = AddTasks.call(&kit.ctx, &caller(), id, &json!({"replaces": id, "tasks": pieces})).await;
        assert!(!r.is_error, "{}", r.content);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        let last: Vec<&str> = tasks.iter().rev().take(3).rev().map(|t| t.priority.as_str()).collect();
        assert_eq!(last, want, "the pieces of {id}");
    }
}

#[tokio::test]
async fn two_planners_racing_to_replace_a_task_let_only_one_win() {
    let kit = Kit::new().await;
    let id = kit.add_task("Big task").await;
    let args = json!({"replaces": id, "tasks": [task("piece", &[])]});
    let (a, b) = (caller(), caller());
    let (first, second) = tokio::join!(
        AddTasks.call(&kit.ctx, &a, "master-plan.2.1.0", &args),
        AddTasks.call(&kit.ctx, &b, "master-plan-2.1.0", &args),
    );
    let failures = [&first, &second].into_iter().filter(|r| r.is_error).count();
    assert_eq!(failures, 1, "one split wins and the other is refused: {first:?} {second:?}");
    let refused = if first.is_error { &first } else { &second };
    assert!(refused.content.contains("cannot be replaced"), "{}", refused.content);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    assert_eq!(tasks.len(), 2, "the losing split added nothing");
    assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Replaced);
}

#[tokio::test]
async fn add_tasks_refuses_empty_descriptions_for_every_kind() {
    let kit = Kit::new().await;
    let mut build = task("b", &[]);
    build["description"] = json!("  \t ");
    let r = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [build]})).await;
    assert!(r.is_error && r.content.contains("`description` is empty"), "{}", r.content);
    let r = AddTasks.call(&kit.ctx, &caller(), "e2", &json!({"tasks": [research("r", "Survey the API", "   ")]})).await;
    assert!(r.is_error && r.content.contains("`description` is empty"), "{}", r.content);
    assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty(), "nothing was added");
}

#[tokio::test]
async fn add_tasks_accepts_reads_exclusive_and_lease_mode_and_defaults_by_policy() {
    let kit = Kit::new().await;
    let with_lease = |key: &str, extra: Value| {
        let mut t = task(key, &[]);
        // Distinct done_test/files per task so the duplicate done_test+files rule does not
        // mask the lease-mode defaults under test.
        t["done_test"] = json!(format!("python3 -m unittest tests.test_{key}"));
        t["files"] = json!([format!("src/{key}.py")]);
        if extra.get("writes").is_some() {
            t.as_object_mut().unwrap().remove("files");
        }
        for (k, v) in extra.as_object().unwrap() {
            t[k] = v.clone();
        }
        json!({"tasks": [t]})
    };
    let r = AddTasks
        .call(
            &kit.ctx,
            &caller(),
            "e1",
            &with_lease(
                "a",
                json!({"reads": ["docs/**"], "exclusive": ["resource:db", "migrations/**"], "writes": ["src/a.rs"]}),
            ),
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    let a = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().remove(0);
    assert_eq!(a.data.files, ["src/a.rs"], "`writes` is an alias of `files`");
    assert_eq!(a.data.reads, ["docs/**"]);
    assert_eq!(a.data.exclusive, ["resource:db", "migrations/**"]);
    assert_eq!(a.data.lease_mode, LeaseMode::Serial, "omitted follows the legacy run policy");

    let optimistic = with_policy(&kit.ctx, LeasePolicy::Optimistic);
    let r = AddTasks.call(&optimistic, &caller(), "e2", &with_lease("b", json!({"lease_mode": "serial"}))).await;
    assert!(!r.is_error, "{}", r.content);
    let r = AddTasks.call(&optimistic, &caller(), "e3", &with_lease("c", json!({}))).await;
    assert!(!r.is_error, "{}", r.content);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    let by_key = |title: &str| tasks.iter().find(|t| t.title == title).unwrap();
    assert_eq!(by_key("Task b").data.lease_mode, LeaseMode::Serial, "an explicit mode is kept");
    assert_eq!(by_key("Task c").data.lease_mode, LeaseMode::Optimistic, "omitted follows optimistic");

    // Every invalid field is named in the refusal.
    let bad = AddTasks
        .call(
            &kit.ctx,
            &caller(),
            "e4",
            &json!({"tasks": [
                {"key": "r", "title": "R", "description": "d", "kind": "build", "cluster": "core", "done_test": "t",
                 "files": ["src/a.rs"], "reads": ["resource:db"], "exclusive": ["src/["]},
                {"key": "f", "title": "F", "description": "d", "kind": "build", "cluster": "core", "done_test": "t",
                 "files": ["resource:db"]},
                {"key": "p", "title": "P", "description": "d", "kind": "build", "cluster": "core", "done_test": "t",
                 "files": ["src/../etc/**"]},
            ]}),
        )
        .await;
    assert!(bad.is_error, "{}", bad.content);
    for want in [
        "reads name paths, not resources",
        "`exclusive` entry \"src/[\" is not a valid glob",
        "put shared resources in `exclusive`",
        "`files` entry \"src/../etc/**\" must be a relative path",
    ] {
        assert!(bad.content.contains(want), "missing {want:?} in {}", bad.content);
    }
    let many = vec!["docs/a.md"; MAX_LIST + 1];
    let too_many =
        AddTasks.call(&kit.ctx, &caller(), "e5", &with_lease("m", json!({"reads": many, "exclusive": many}))).await;
    assert!(too_many.is_error && too_many.content.contains("`reads` has 65 entries"), "{}", too_many.content);
    assert!(too_many.content.contains("`exclusive` has 65 entries"), "{}", too_many.content);
}
