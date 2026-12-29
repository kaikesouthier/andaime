//! A done-test runs files that somebody writes.

use super::*;
use crate::run::ControllerTool;
use crate::run::plan::add::AddTasks;
use crate::run::plan::amend::AmendTask;
use crate::run::plan::tests::caller;
use crate::run::testkit::Kit;
use serde_json::{Value, json};
use std::sync::Arc;

#[test]
fn what_a_done_test_runs_is_read_from_its_command() {
    let names = |cmd: &str| needed_tests(cmd).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
    assert_eq!(
        names("python3 -m unittest tests.test_a.SomeCase tests.test_b -v && sh ./ci.sh"),
        ["ci.sh", "tests.test_a.SomeCase", "tests.test_b"]
    );
    assert_eq!(
        names("python3 -m unittest -v -k one.two tests.test_a; python3 -m unittest b.test_c"),
        ["b.test_c", "tests.test_a"]
    );
    // As it is written: `FooTest.java` and `footest.java` are two files.
    assert_eq!(names("java -cp out ./src/FooTest.java"), ["src/FooTest.java"]);
    for none in [
        "python3 -m unittest discover -s tests -p 'test_*.py'",
        "python3 -m unittest",
        "cargo test -p a.b",
        "go test ./...",
        "cd panel && python3 -m unittest tests.test_a",
        "PYTHONPATH=lib python3 -m unittest tests.test_a",
        "python3 -c 'import tests.test_a, sys; sys.exit(1)'",
        "node ../other/x.test.js",
    ] {
        assert_eq!(names(none), Vec::<String>::new(), "{none}");
    }
    let files = needed_tests("python3 -m unittest tests.test_a.SomeCase").remove(0).1;
    assert_eq!(files, ["tests.py", "tests/test_a.py", "tests/test_a/SomeCase.py", "tests/test_a/SomeCase/__init__.py"]);
}

#[tokio::test]
async fn a_done_test_whose_file_nobody_makes_is_refused() {
    let kit = Kit::new().await;
    let c = caller();
    let task = |key: &str, done_test: &str, files: Value, reads: Value, deps: Value| -> Value {
        json!({
            "key": key, "title": format!("Work on the {key} part"), "description": "Do it.", "kind": "build",
            "cluster": "core", "done_test": done_test, "files": files, "reads": reads, "deps": deps
        })
    };
    let add = async |id: &str, tasks: Vec<Value>| AddTasks.call(&kit.ctx, &c, id, &json!({"tasks": tasks})).await;
    // A new project has no main yet: there is nothing to look a file up in.
    let r =
        add("n.0", vec![task("first", "python3 -m unittest tests.test_new", json!(["a.sh"]), json!([]), json!([]))])
            .await;
    assert!(!r.is_error, "{}", r.content);

    let git = crate::run::tools::testgit::TestGit::new(&kit).await;
    git.land("tests/test_there.py", "x = 1\n").await;
    git.land("spec/FooTest.java", "class FooTest {}\n").await;
    let missing = "main does not have";
    // Named as a module, and as a file the task may only read.
    for (n, (done_test, reads)) in [
        ("python3 -m unittest tests.test_gone.SomeCase && sh ./ci.sh", json!(["ci.sh"])),
        ("python3 tests/test_gone.py", json!(["tests/**"])),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("gone{n}");
        let r = add(&format!("g.{n}"), vec![task(&key, done_test, json!(["ci.sh"]), reads, json!([]))]).await;
        assert!(r.is_error && r.content.contains(missing) && r.content.contains("test_gone"), "{}", r.content);
        assert!(r.content.contains(&format!("Work on the {key} part")), "{}", r.content);
    }
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1, "a refused call adds nothing");

    // On main, in the task's own files, or in those of a task it depends on: fine.
    let r = add(
        "ok",
        vec![
            task("there", "python3 -m unittest tests.test_there.SomeCase", json!(["b.sh"]), json!([]), json!([])),
            task("capital", "java spec/FooTest.java", json!(["src/Foo.java"]), json!(["spec/FooTest.java"]), json!([])),
            task("maker", "python3 -m unittest tests.test_made", json!(["tests/test_made.py"]), json!([]), json!([])),
            task("user", "python3 -m unittest tests.test_made.Other", json!(["c.sh"]), json!([]), json!(["maker"])),
        ],
    )
    .await;
    assert!(!r.is_error, "{}", r.content);

    // A repair is held to it too, with the dependencies the task has.
    let row = async |title: &str| {
        let all = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        all.into_iter().find(|t| t.title == format!("Work on the {title} part")).unwrap().id
    };
    let amend = async |id: &str, change: Value| {
        let mut args = change;
        args["task"] = json!(id);
        AmendTask.call(&kit.ctx, &c, "a", &args).await
    };
    let there = row("there").await;
    let r = amend(&there, json!({"done_test": "python3 -m unittest tests.test_gone"})).await;
    assert!(r.is_error && r.content.contains(missing), "{}", r.content);
    let r =
        amend(&there, json!({"done_test": "python3 -m unittest tests.test_gone", "files": ["tests/test_g*.py"]})).await;
    assert!(!r.is_error, "{}", r.content);
    let r = amend(&row("user").await, json!({"done_test": "python3 -m unittest tests.test_made.More"})).await;
    assert!(!r.is_error, "{}", r.content);
}

#[tokio::test]
async fn add_tasks_validates_normalizes_and_rejects_bad_done_tests_and_placeholders() {
    let kit = Kit::new().await;
    let c = caller();
    let with = |key: &str, title: &str, done_test: &str, files: Value| -> Value {
        json!({"tasks": [{
            "key": key, "title": title, "description": "Do it.", "kind": "build", "cluster": "core",
            "done_test": done_test, "files": files
        }]})
    };
    let accept = Kit::new().await;
    let r = AddTasks
        .call(
            &accept.ctx,
            &c,
            "v.1",
            &with("p", "Pytest task", "python -m pytest tests/test_a.py", json!(["src/a.py", "tests/test_a.py"])),
        )
        .await;
    assert!(!r.is_error, "pytest is available on workers: {}", r.content);
    for (i, bad) in
        ["true", "echo ok", "python3 -c \"import sys; sys.exit(0)\"", "test 1 -eq 1"].into_iter().enumerate()
    {
        let r = AddTasks
            .call(&kit.ctx, &c, &format!("v.bad{i}"), &with("b", &format!("Bad {i}"), bad, json!(["src/b.py"])))
            .await;
        assert!(r.is_error, "{bad:?} accepted: {}", r.content);
        assert!(
            r.content.contains("placeholder") || r.content.contains("no test") || r.content.contains("always-pass"),
            "{bad:?}: {}",
            r.content
        );
    }
    // Bare `python` is normalized to `python3` and the answer records it.
    let r = AddTasks
        .call(&kit.ctx, &c, "v.ok", &with("ok", "Good task", "python -m unittest tests.test_a", json!(["src/a.py"])))
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("normalized `done_test`"), "{}", r.content);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    assert_eq!(tasks[0].data.done_test, "python3 -m unittest tests.test_a");
    // A done-test that names a test file outside the task's lease/reads is refused.
    let r = AddTasks
        .call(&kit.ctx, &c, "v.path", &with("path", "Path task", "python3 tests/test_hidden.py", json!(["src/a.py"])))
        .await;
    assert!(r.is_error && r.content.contains("outside `files` and `reads`"), "{}", r.content);
    let r = AddTasks
        .call(
            &kit.ctx,
            &c,
            "v.path2",
            &with(
                "path2",
                "Path task covered",
                "python3 tests/test_covered.py",
                json!(["src/a.py", "tests/test_covered.py"]),
            ),
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    // A done-test that repeats a configured check/project test is refused.
    let mut settings = (*kit.ctx.settings).clone();
    settings.done_test = Some("cargo test".into());
    let dup_ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let r = AddTasks.call(&dup_ctx, &c, "v.dup", &with("dup", "Whole CI", "cargo test", json!(["src/a.py"]))).await;
    assert!(r.is_error && r.content.contains("repeats the project's done-test"), "{}", r.content);
}
