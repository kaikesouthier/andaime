//! What `finish` refuses, and what it lets into the gate.

use super::*;
use crate::run::plan::testkit::Kit;
use crate::run::tools::commit::commit_work;
use crate::run::tools::testgit;
use crate::run::tools::testkit::{CommitLink, builder_caller, claimed_task, finish_args};
use andaime_store::LeaseMode;
use andaime_store::lease::LeasePolicy;

#[tokio::test]
async fn serial_finish_rejects_outside_files_and_allows_exclusive_paths() {
    let kit = Kit::new().await;
    let id = claimed_task(&kit, &["src/**"], &["migrations/**", "resource:db"], LeaseMode::Serial).await;
    let link = CommitLink::new(&["docs/outside.md"]);
    let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
    let r = tool.call(&kit.ctx, &builder_caller(&id), "c1", &finish_args()).await;
    assert!(r.is_error, "{}", r.content);
    assert!(r.content.contains("docs/outside.md") && r.content.contains("migrations/**"), "{}", r.content);
    let task = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert!(task.data.actual_files.is_empty());
    assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty());

    // A commit inside `files` and an `exclusive` path passes; a resource names no path.
    link.set(&["src/a.rs", "migrations/001.sql"]);
    let r = tool.call(&kit.ctx, &builder_caller(&id), "c2", &finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(task.data.actual_files, ["src/a.rs", "migrations/001.sql"]);
    assert_eq!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().len(), 1);

    // A resource-only exclusive does not allow an unrelated path. The first task's gate
    // reservation would overlap this one's src/** lease, so finish it first.
    kit.ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
    let id = claimed_task(&kit, &["src/**"], &["resource:db"], LeaseMode::Serial).await;
    let link = CommitLink::new(&["other/x.rs"]);
    let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
    let r = tool.call(&kit.ctx, &builder_caller(&id), "c3", &finish_args()).await;
    assert!(r.is_error && r.content.contains("other/x.rs"), "{}", r.content);
}

#[tokio::test]
async fn serial_finish_cross_checks_a_worker_that_omits_changed_files() {
    let kit = Kit::new().await;
    let dir = tempfile::tempdir().unwrap();
    let (work, home) = (dir.path().join("work"), dir.path().join("home"));
    std::fs::create_dir_all(work.join("src")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&work)
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "--quiet"]);
    std::fs::write(work.join("src/a.rs"), "x = 1\n").unwrap();
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "base"]);
    let bare = kit.ctx.repos.init("demo").await.unwrap();
    kit.ctx.repos.import("demo", &work).await.unwrap();
    git(&["checkout", "--quiet", "-b", "task/T-001"]);
    std::fs::create_dir_all(work.join("docs")).unwrap();
    std::fs::write(work.join("docs/outside.md"), "outside\n").unwrap();
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "outside"]);
    let head = git(&["rev-parse", "HEAD"]);
    git(&["push", "--quiet", bare.to_str().unwrap(), "HEAD:refs/heads/task/T-001"]);

    // The worker reports no changed files; the controller's own diff sees docs/outside.md.
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let link = CommitLink::with_sha(&[], &head);
    let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
    let r = tool.call(&kit.ctx, &builder_caller(&id), "c1", &finish_args()).await;
    assert!(r.is_error && r.content.contains("docs/outside.md"), "{}", r.content);
    assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
    assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn finish_asks_once_about_more_new_files_than_anybody_writes() {
    let kit = Kit::new().await;
    let git = testgit::TestGit::new(&kit).await;
    let main = git.rev("main").unwrap();
    let id = claimed_task(&kit, &["src/**", "db_test_x/**"], &[], LeaseMode::Serial).await;
    let left: Vec<(String, &str)> = (0..1001).map(|n| (format!("db_test_x/data/{}/{n}", n % 7), "x\n")).collect();
    let mut files: Vec<(&str, &str)> = left.iter().map(|(path, text)| (path.as_str(), *text)).collect();
    files.push(("src/new.rs", "y\n"));
    let head = git.commit_all_on(&main, &format!("task/{id}"), &files);
    let tool = FinishTool::new(CommitLink::with_sha(&[], &head) as Arc<dyn WorkerLink>);
    let r = tool.call(&kit.ctx, &builder_caller(&id), "c1", &finish_args()).await;
    assert!(r.is_error && r.content.contains("1002 new files, most of them in db_test_x (1001), src"), "{}", r.content);
    assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
    let r = tool.call(&kit.ctx, &builder_caller(&id), "c2", &finish_args()).await;
    assert!(!r.is_error, "it is asked once: {}", r.content);
}

#[tokio::test]
async fn finish_refuses_an_empty_branch_and_finalizes_an_already_merged_one() {
    let kit = Kit::new().await;
    let git = testgit::TestGit::new(&kit).await;
    let main = git.rev("main").unwrap();

    // An empty branch (at main) is refused for the model to fix: no gate entry, still running.
    let empty_id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    git.push(&main, &format!("task/{empty_id}"));
    let link = CommitLink::with_sha(&[], &main);
    let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
    let r = tool.call(&kit.ctx, &builder_caller(&empty_id), "c1", &finish_args()).await;
    assert!(r.is_error && r.content.contains("no changes were committed"), "{}", r.content);
    assert_eq!(kit.ctx.store.task(&empty_id).await.unwrap().unwrap().state, TaskState::Running);
    assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty());

    // Work main already contains is finalized books-only as merged; no gate entry is opened.
    let merged_id = claimed_task(&kit, &["lib/**"], &[], LeaseMode::Serial).await;
    // Main takes it in as a gate landing does, through a merge.
    let head = git.commit_on(&main, &format!("task/{merged_id}"), "lib/b.rs", "y = 2\n");
    let [_, _, advanced] = git.merge(&format!("task/{merged_id}"), "main", "gate/landing").unwrap();
    git.move_main(&advanced).await;
    let link = CommitLink::with_sha(&["lib/b.rs"], &head);
    let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
    let r = tool.call(&kit.ctx, &builder_caller(&merged_id), "c2", &finish_args()).await;
    assert!(!r.is_error && r.content.contains("already merged"), "{}", r.content);
    let task = kit.ctx.store.task(&merged_id).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty(), "no gate row for a no-op");
    assert!(git.rev(&format!("task/{merged_id}")).is_none(), "the already-merged task branch is deleted");
    let events: Vec<_> = kit
        .ctx
        .store
        .recent_events(20)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.title.contains("already merged"))
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
}

#[tokio::test]
async fn optimistic_finish_records_undeclared_files_which_are_no_fault() {
    let kit = Kit::new().await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Optimistic).await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.lease_policy = LeasePolicy::Optimistic;
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let link = CommitLink::new(&["docs/extra.md"]);
    *link.left_out.lock().unwrap() = vec!["core.17422".to_owned()];
    let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
    let r = tool.call(&ctx, &builder_caller(&id), "c1", &finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("docs/extra.md") && r.content.contains("outside"), "{}", r.content);
    assert!(r.content.contains("not committed: core.17422."), "{}", r.content);
    let task = ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(task.data.actual_files, ["docs/extra.md"]);
    let events: Vec<_> = ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == "lease").collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].level, Level::Info);
    assert!(events[0].title.contains("changed files outside its declared writes"), "{}", events[0].title);
    assert!(events[0].detail.contains("docs/extra.md"), "{}", events[0].detail);
}

#[tokio::test]
async fn an_agent_is_stopped_once_for_files_too_large_and_reminded_of_them_after() {
    let kit = Kit::new().await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let link = CommitLink::with_sha(&["src/a.rs"], &"a".repeat(40));
    let large = |names: &[&str]| {
        *link.too_big.lock().unwrap() = names.iter().map(|n| json!({"path": n, "bytes": 4_509_715_661_u64})).collect();
    };
    large(&[".bench/grype-db/6/vulnerability.db"]);
    let tool = FinishTool::new(link.clone() as Arc<dyn WorkerLink>);
    let (ctx, caller) = (&kit.ctx, builder_caller(&id));
    let r = tool.call(ctx, &caller, "c1", &finish_args()).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    for said in ["not finished", ".bench/grype-db/6/vulnerability.db (4.2 GB)", "may have 20 MB", "SHA-256", "sample"] {
        assert!(r.content.contains(said), "{said}: {}", r.content);
    }
    assert!(!r.content.contains("branch is empty"), "{}", r.content);
    assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);

    // Told of one, it is not told of another. What tries the work before `finish` stops it as well.
    large(&[".bench/grype-db/6/vulnerability.db", "trivy.db"]);
    let task = ctx.store.task(&id).await.unwrap().unwrap();
    let why = commit_work(link.as_ref(), ctx, &caller, "c2", &task, "").await.err().unwrap();
    assert!(why.contains("trivy.db (4.2 GB)"), "{why}");
    let done = commit_work(link.as_ref(), ctx, &caller, "c3", &task, "").await.ok().unwrap();
    assert!(done.note.contains("trivy.db (4.2 GB)") && done.sha == link.commit, "{}", done.note);

    // From then on they are named with whatever else is said.
    link.set(&["src/a.rs", "docs/other.md"]);
    let r = tool.call(ctx, &caller, "c4", &finish_args()).await;
    assert!(r.is_error && r.content.contains("file lease") && r.content.contains("trivy.db"), "{}", r.content);
    link.set(&["src/a.rs"]);
    let r = tool.call(ctx, &caller, "c5", &finish_args()).await;
    assert!(!r.is_error && r.content.contains("merge gate.") && r.content.contains("trivy.db"), "{}", r.content);
    assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Gate);
}
