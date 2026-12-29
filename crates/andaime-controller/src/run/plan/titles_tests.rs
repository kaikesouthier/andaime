//! Work that is there already, and work that is none, is not added.

use super::*;
use crate::run::ControllerTool;
use crate::run::plan::add::AddTasks;
use crate::run::plan::tests::{caller, research, task};
use crate::run::testkit::Kit;
use serde_json::{Value, json};

#[tokio::test]
async fn add_tasks_refuses_duplicate_titles_in_existing_work_and_within_a_batch() {
    let kit = Kit::new().await;
    let first = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [task("first", &[])]})).await;
    assert!(!first.is_error, "{}", first.content);
    let id = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap()[0].id.clone();

    let mut dup = task("dup", &[]);
    dup["title"] = json!("  task   FIRST ");
    let r = AddTasks.call(&kit.ctx, &caller(), "e2", &json!({"tasks": [dup]})).await;
    assert!(r.is_error && r.content.contains(&format!("duplicates existing {id}")), "{}", r.content);

    let mut a = task("a", &[]);
    a["title"] = json!("Parse the config");
    let mut b = task("b", &[]);
    b["title"] = json!(" parse   THE  CONFIG ");
    let r = AddTasks.call(&kit.ctx, &caller(), "e3", &json!({"tasks": [a, b]})).await;
    assert!(r.is_error && r.content.contains("duplicates task `a` in this call"), "{}", r.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1, "no partial batch was added");
}

#[tokio::test]
async fn a_split_may_reuse_the_title_of_the_task_it_replaces() {
    let kit = Kit::new().await;
    let first = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [task("big", &[])]})).await;
    assert!(!first.is_error, "{}", first.content);
    let mut piece = task("piece", &[]);
    piece["title"] = json!("Task big");
    let args = json!({"replaces": "T-001", "tasks": [piece]});
    let r = AddTasks.call(&kit.ctx, &caller(), "e2", &args).await;
    assert!(!r.is_error, "{}", r.content);
}

#[tokio::test]
async fn add_tasks_allows_research_with_a_new_subject() {
    let kit = Kit::new().await;
    let base = AddTasks
        .call(
            &kit.ctx,
            &caller(),
            "e1",
            &json!({"tasks": [research("base", "Sources and gaps", "Find what the goal lacks.")]}),
        )
        .await;
    assert!(!base.is_error, "{}", base.content);
    let r = AddTasks
        .call(
            &kit.ctx,
            &caller(),
            "e2",
            &json!({"tasks": [research("audit", "Audit the webhook retry path", "Find retry gaps.")]}),
        )
        .await;
    assert!(!r.is_error, "ordinary research with a new subject is allowed: {}", r.content);
}

#[tokio::test]
async fn canonical_title_and_done_test_files_dedup() {
    assert_eq!(canonical_title("  Pytest-Cleanup!  "), "pytest cleanup");
    assert_eq!(canonical_title("pytest_cleanup"), "pytest cleanup");
    let kit = Kit::new().await;
    let c = caller();
    let mut first = task("first", &[]);
    first["title"] = json!("Pytest cleanup");
    first["done_test"] = json!("python3 -m unittest tests.test_a");
    first["files"] = json!(["src/a.py"]);
    let r = AddTasks.call(&kit.ctx, &c, "d.1", &json!({"tasks": [first]})).await;
    assert!(!r.is_error, "{}", r.content);
    let id = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap()[0].id.clone();

    // Punctuation/case variant title is a duplicate.
    let mut punct = task("punct", &[]);
    punct["title"] = json!("pytest-cleanup!");
    punct["done_test"] = json!("python3 -m unittest tests.test_b");
    punct["files"] = json!(["src/b.py"]);
    let r = AddTasks.call(&kit.ctx, &c, "d.2", &json!({"tasks": [punct]})).await;
    assert!(r.is_error && r.content.contains(&format!("title duplicates existing {id}")), "{}", r.content);

    // A different title with the same done_test (whitespace-normalized) and overlapping files
    // is refused and names the conflicting task.
    let mut same = task("same", &[]);
    same["title"] = json!("Clean up the test suite");
    same["done_test"] = json!("python3   -m unittest tests.test_a ");
    same["files"] = json!(["src/a.py"]);
    let r = AddTasks.call(&kit.ctx, &c, "d.3", &json!({"tasks": [same]})).await;
    assert!(
        r.is_error
            && r.content.contains(&format!("`done_test` and `files` duplicate existing {id}"))
            && r.content.contains("state ready")
            && r.content.contains("cluster `core`")
            && r.content.contains("src/a.py"),
        "{}",
        r.content
    );

    // Declaring a dependency on the holder makes sequential work on the same files legitimate.
    let mut after = task("after", &[id.as_str()]);
    after["title"] = json!("Extend the cleaned tests");
    after["done_test"] = json!("python3 -m unittest tests.test_a");
    after["files"] = json!(["src/a.py"]);
    let r = AddTasks.call(&kit.ctx, &c, "d.4", &json!({"tasks": [after]})).await;
    assert!(!r.is_error, "{}", r.content);

    // Disjoint files with the same done_test are allowed.
    let mut disjoint = task("disjoint", &[]);
    disjoint["title"] = json!("Run the suite from another file");
    disjoint["done_test"] = json!("python3 -m unittest tests.test_a");
    disjoint["files"] = json!(["src/c.py"]);
    let r = AddTasks.call(&kit.ctx, &c, "d.5", &json!({"tasks": [disjoint]})).await;
    assert!(!r.is_error, "{}", r.content);

    // A different command spelling for the same test target and overlapping files is a
    // duplicate too (dotted module vs file path).
    let mut spelled = task("spelled", &[]);
    spelled["title"] = json!("Same test, other spelling");
    spelled["done_test"] = json!("python3 tests/test_a.py");
    spelled["files"] = json!(["src/a.py", "tests/test_a.py"]);
    let r = AddTasks.call(&kit.ctx, &c, "d.5b", &json!({"tasks": [spelled]})).await;
    assert!(r.is_error && r.content.contains("`done_test` and `files` duplicate existing"), "{}", r.content);

    // Independent duplicate done_test+files within one batch is refused.
    let kit = Kit::new().await;
    let pair = |key: &str, title: &str| {
        let mut t = task(key, &[]);
        t["title"] = json!(title);
        t["done_test"] = json!("python3 -m unittest tests.test_shared");
        t["files"] = json!(["src/shared.py"]);
        t
    };
    let r = AddTasks
        .call(&kit.ctx, &c, "d.6", &json!({"tasks": [pair("a", "Clean shared tests"), pair("b", "Tidy shared tests")]}))
        .await;
    assert!(
        r.is_error && r.content.contains("`done_test` and `files` duplicate task `a` in this call"),
        "{}",
        r.content
    );
}

#[tokio::test]
async fn add_tasks_refuses_bookkeeping_packets_and_keeps_real_work() {
    let kit = Kit::new().await;
    let c = caller();
    let with = |key: &str, title: &str, description: &str, files: Value| -> Value {
        json!({"tasks": [{
            "key": key, "title": title, "description": description, "kind": "build", "cluster": "core",
            "done_test": "python3 -m unittest tests.test_packet", "files": files
        }]})
    };
    for (i, (title, description)) in [
        (
            "T-999 withdrawal record + own-file stdlib guard only",
            "Write the withdrawal record and its own-file guard test.",
        ),
        (
            "Retire T-999: fragment + own-file stdlib guard only",
            "Write ONLY docs/supersessions/fragments/T-999.md and its guard.",
        ),
        (
            "Confirm T-123 is the single owner of core/jobs.py once T-999 is retired",
            "Confirm the canonical owner and record it.",
        ),
        (
            "Write ONLY docs/supersessions/fragments/T-999.md",
            "Supersession fragment for a superseded duplicate packet, with a guard.",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let r = AddTasks
            .call(
                &kit.ctx,
                &c,
                &format!("bk{i}"),
                &with("bk", title, description, json!(["docs/verification/record.md", "tests/test_packet.py"])),
            )
            .await;
        assert!(r.is_error && r.content.contains("bookkeeping about other tasks"), "{title}: {}", r.content);
        assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty(), "nothing was added");
    }
    // A real product task that happens to retire code is accepted.
    let r = AddTasks
        .call(
            &kit.ctx,
            &c,
            "real",
            &with(
                "real",
                "Retire the legacy /v1 invoice endpoint",
                "Remove the deprecated endpoint and update its client and tests.",
                json!(["api/invoices.py", "tests/test_packet.py"]),
            ),
        )
        .await;
    assert!(!r.is_error, "a real retirement of product code must stay allowed: {}", r.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_task_that_only_looks_whether_the_checks_are_clean_is_refused() {
    let docs = ["docs/verification/core.md".to_owned()];
    let guarded = [docs[0].clone(), "tests/test_core_lint_record.py".to_owned()];
    for (title, files) in [
        ("Verify core/ is ruff-clean under the pinned ruff and record the result", &guarded[..]),
        ("Verify abuse/ is ruff-clean and record the evidence in main", &[]),
        ("Verify repo-wide lint green and list any residuals", &docs),
        ("Verify `sh ./ci.sh` runs green end to end on current main", &docs),
        ("Confirm the web crate is clean under clippy", &[]),
    ] {
        assert!(only_rechecks(title, files), "{title}");
    }
    for (title, files) in [
        // Real tests: they write the test.
        ("Verify the status light is green when the service is up", &guarded[1..]),
        ("Verify the parser is clean of unsafe input with fuzz tests", &guarded[1..]),
        ("Check the clean-up job drops expired sessions", &guarded[1..]),
        // Real fixes and docs.
        ("Fix the ruff findings in core/ and verify it is clean", &docs),
        ("Make lint green for site/: fix all findings", &docs),
        ("Verify the backup restores on a new host and record the result", &docs),
        ("ADR-0003: verify the sources for the database choice", &docs),
        ("Runner detection core with evidence and unit tests", &guarded[1..]),
        ("Research: evidence records and retention for abuse cases", &[]),
    ] {
        assert!(!only_rechecks(title, files), "{title}");
    }

    let kit = Kit::new().await;
    let packet = |title: &str| {
        json!({"tasks": [{
            "key": "k", "title": title, "description": "Run the linter and write down what it says.",
            "kind": "build", "cluster": "core", "done_test": "python3 -m unittest tests.test_packet",
            "files": ["docs/verification/core.md", "tests/test_packet.py"]
        }]})
    };
    let refused = packet("Verify core/ is ruff-clean and record the evidence");
    let r = AddTasks.call(&kit.ctx, &caller(), "a", &refused).await;
    assert!(r.is_error && r.content.contains("the gate says that on every merge"), "{}", r.content);
    let real = packet("Verify the backup restores on a new host and record the result");
    let r = AddTasks.call(&kit.ctx, &caller(), "b", &real).await;
    assert!(!r.is_error, "{}", r.content);
}
