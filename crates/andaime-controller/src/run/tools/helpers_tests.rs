//! One helper for one call, and no `finish` while it works.

use super::*;
use crate::run::RunEvent;
use crate::run::host::WorkerLink;
use crate::run::plan::testkit::Kit;
use crate::run::tools::finish::FinishTool;
use crate::run::tools::testkit::{CommitLink, builder_caller, claimed_task, finish_args};
use andaime_store::{HelperLimits, LeaseMode, NewAgent, NewTask, TaskData, TaskState};
use std::sync::Arc;

fn with_helpers(ctx: &RunCtx) -> RunCtx {
    let mut settings = (*ctx.settings).clone();
    settings.helpers = HelperLimits { enabled: true, ..HelperLimits::default() };
    RunCtx { settings: Arc::new(settings), ..ctx.clone() }
}

async fn add_helper_agent(kit: &Kit) {
    kit.ctx
        .store
        .upsert_agent(NewAgent {
            id: "builder-02".into(),
            run_id: kit.ctx.run_id,
            cluster: "core".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
}

fn helper_args(title: &str, files: &[&str]) -> Value {
    json!({
        "title": title,
        "description": "Find out what to report.",
        "kind": "research",
        "files": files,
    })
}

#[tokio::test]
async fn spawn_helper_is_offered_to_worker_roles_only_when_enabled() {
    let kit = Kit::new().await;
    add_helper_agent(&kit).await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let caller = builder_caller(&id);
    let args = helper_args("Check the API limits", &[]);

    // Off by default: the tool refuses.
    let r = SpawnHelper.call(&kit.ctx, &caller, "h0", &args).await;
    assert!(r.is_error && r.content.contains("helper tasks are off"), "{}", r.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);

    let ctx = with_helpers(&kit.ctx);
    let planner =
        Caller { agent: "master-plan".into(), session: 1, role: andaime_agent::Role::Planner, task: Some(id.clone()) };
    let r = SpawnHelper.call(&ctx, &planner, "h1", &args).await;
    assert!(r.is_error && r.content.contains("only builder and researcher"), "{}", r.content);
    let no_task = Caller { task: None, ..caller.clone() };
    let r = SpawnHelper.call(&ctx, &no_task, "h2", &args).await;
    assert!(r.is_error && r.content.contains("no task to delegate from"), "{}", r.content);
    let other = Caller { agent: "builder-02".into(), ..caller.clone() };
    let r = SpawnHelper.call(&ctx, &other, "h3", &args).await;
    assert!(r.is_error && r.content.contains("not running under you"), "{}", r.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn spawn_helper_adds_exactly_one_helper_and_replays_after_a_restart() {
    let kit = Kit::new().await;
    add_helper_agent(&kit).await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let ctx = with_helpers(&kit.ctx);
    let caller = builder_caller(&id);
    let args = helper_args("Check the API limits", &[]);
    let mut events = ctx.events.subscribe();
    let r = SpawnHelper.call(&ctx, &caller, "builder-01.1.3.1", &args).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("Helper T-002 started"), "{}", r.content);
    let mut got = Vec::new();
    while let Ok(e) = events.try_recv() {
        got.push(e);
    }
    assert!(got.contains(&RunEvent::Task { id: "T-002".into() }), "{got:?}");
    assert!(got.contains(&RunEvent::Plan), "{got:?}");

    let tasks = ctx.store.tasks(ctx.run_id).await.unwrap();
    assert_eq!(tasks.len(), 2);
    let helper = &tasks[1];
    assert_eq!(helper.id, "T-002");
    assert_eq!(helper.state, TaskState::Ready);
    assert_eq!(helper.kind, "research");
    assert_eq!(helper.priority, tasks[0].priority);
    assert_eq!(helper.data.parent.as_deref(), Some(id.as_str()));
    assert_eq!(helper.data.spawn_depth, 1);
    assert_eq!(helper.data.created_by, "builder-01");
    assert!(helper.deps.is_empty());
    let recorded = ctx.store.recent_events(20).await.unwrap();
    assert!(
        recorded.iter().any(|e| e.subject == id && e.title == format!("{id} delegated helper T-002")),
        "{recorded:?}"
    );

    // A repeat after a restart answers the same and adds nothing.
    let again = SpawnHelper.call(&ctx, &caller, "builder-01.1.3.1", &args).await;
    assert_eq!(again, r);
    assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 2);

    // The store itself is replay-safe too (a crash between marker and reply).
    let direct = NewTask {
        key: String::new(),
        cluster: "core".into(),
        title: "Another".into(),
        kind: "research".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { description: "d".into(), created_by: "builder-01".into(), ..TaskData::default() },
    };
    let replay = kit
        .ctx
        .store
        .add_helper_task(kit.ctx.run_id, &id, "builder-01", direct, ctx.settings.helpers, "exec:builder-01.1.3.1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay, "T-002");
    assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 2);

    // Fields the tool does not accept are parse errors.
    for (i, (field, value)) in
        [("deps", json!([])), ("replaces", json!("T-001")), ("cluster", json!("core")), ("priority", json!("path"))]
            .into_iter()
            .enumerate()
    {
        let mut bad = args.clone();
        bad[field] = value;
        let r = SpawnHelper.call(&ctx, &caller, &format!("extra{i}"), &bad).await;
        assert!(r.is_error && r.content.contains("do not fit spawn_helper"), "{field}: {}", r.content);
    }
    // A model-supplied done_test (host command) is refused, even for a research helper.
    let mut cmd = args.clone();
    cmd["done_test"] = json!("rm -rf /");
    let r = SpawnHelper.call(&ctx, &caller, "cmd", &cmd).await;
    assert!(r.is_error && r.content.contains("does not take a `done_test`"), "{}", r.content);
    assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn spawn_helper_refuses_overlap_caps_and_bad_text_with_actionable_errors() {
    let kit = Kit::new().await;
    add_helper_agent(&kit).await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let ctx = with_helpers(&kit.ctx);
    let caller = builder_caller(&id);

    let overlap = SpawnHelper.call(&ctx, &caller, "o1", &helper_args("Overlap", &["src/a.py"])).await;
    assert!(
        overlap.is_error && overlap.content.contains("overlap") && overlap.content.contains("T-001"),
        "{}",
        overlap.content
    );
    let mut long = helper_args("Bad", &[]);
    long["title"] = json!("x".repeat(121));
    let mut invalid_glob = helper_args("Bad", &[]);
    invalid_glob["files"] = json!(["src/["]);
    let mut empty_title = helper_args("", &[]);
    empty_title["description"] = json!("Find it.");
    let mut empty_desc = helper_args("No desc", &[]);
    empty_desc["description"] = json!("   ");
    let mut build_kind = helper_args("Build", &[]);
    build_kind["kind"] = json!("build");
    let mut done_test = helper_args("Cmd", &[]);
    done_test["done_test"] = json!("touch /tmp/x");
    for (n, (args, want)) in [
        (long, "`title` has 121 characters"),
        (invalid_glob, "is not a valid glob"),
        (empty_title, "`title` is empty"),
        (empty_desc, "`description` is empty"),
        (build_kind, "only research helpers"),
        (done_test, "does not take a `done_test`"),
    ]
    .into_iter()
    .enumerate()
    {
        let r = SpawnHelper.call(&ctx, &caller, &format!("bad{n}"), &args).await;
        assert!(r.is_error && r.content.contains(want), "missing {want:?}: {}", r.content);
    }
    assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 1, "nothing added on refusals");

    // Open cap: two open helpers allowed by default, the third refused naming the key.
    let a = SpawnHelper.call(&ctx, &caller, "ok1", &helper_args("H1", &[])).await;
    assert!(!a.is_error, "{}", a.content);
    let b = SpawnHelper.call(&ctx, &caller, "ok2", &helper_args("H2", &[])).await;
    assert!(!b.is_error, "{}", b.content);
    let c = SpawnHelper.call(&ctx, &caller, "cap", &helper_args("H3", &[])).await;
    assert!(c.is_error && c.content.contains("max_open_children_per_task"), "{}", c.content);
    assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 3);
}

#[tokio::test]
async fn finish_refuses_while_a_helper_is_open_and_accepts_after_it_merges() {
    let kit = Kit::new().await;
    add_helper_agent(&kit).await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let ctx = with_helpers(&kit.ctx);
    let helper = NewTask {
        key: String::new(),
        cluster: "core".into(),
        title: "Helper".into(),
        kind: "research".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { description: "Find it".into(), created_by: "builder-01".into(), ..TaskData::default() },
    };
    let child = ctx
        .store
        .add_helper_task(ctx.run_id, &id, "builder-01", helper, ctx.settings.helpers, "exec:setup")
        .await
        .unwrap()
        .unwrap();
    let link = CommitLink::new(&[]);
    let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
    let caller = builder_caller(&id);
    let r = tool.call(&ctx, &caller, "c1", &finish_args()).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    assert!(
        r.content.contains(&format!("{child} (ready)")) && r.content.contains("helper tasks are open"),
        "{}",
        r.content
    );
    assert!(link.execs().is_empty(), "no commit exec while the barrier holds");
    assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
    assert!(ctx.store.gate_rows(ctx.run_id, 10).await.unwrap().is_empty());
    assert!(
        ctx.store.recent_events(20).await.unwrap().iter().any(|e| e.title.contains("finish refused")),
        "barrier refusal recorded"
    );

    ctx.store.set_task_state(&child, TaskState::Merged, None).await.unwrap();
    let r = tool.call(&ctx, &caller, "c2", &finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Gate);
    assert_eq!(link.execs().len(), 1);
    assert_eq!(link.execs()[0].id.as_deref(), Some("c2.commit"));
    assert_eq!(ctx.store.gate_rows(ctx.run_id, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_repeated_finish_after_a_restart_still_sees_the_barrier() {
    let kit = Kit::new().await;
    add_helper_agent(&kit).await;
    let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
    let ctx = with_helpers(&kit.ctx);
    let helper = NewTask {
        key: String::new(),
        cluster: "core".into(),
        title: "Helper".into(),
        kind: "research".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { description: "Find it".into(), created_by: "builder-01".into(), ..TaskData::default() },
    };
    let child = ctx
        .store
        .add_helper_task(ctx.run_id, &id, "builder-01", helper, ctx.settings.helpers, "exec:setup")
        .await
        .unwrap()
        .unwrap();
    let link = CommitLink::new(&[]);
    let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
    let caller = builder_caller(&id);
    let first = tool.call(&ctx, &caller, "c1", &finish_args()).await;
    assert!(first.is_error && !first.end, "{}", first.content);
    let second = tool.call(&ctx, &caller, "c1", &finish_args()).await;
    assert!(
        second.is_error && !second.end && second.content.contains(&format!("{child} (ready)")),
        "{}",
        second.content
    );
    assert!(link.execs().is_empty());
    assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
    ctx.store.set_task_state(&child, TaskState::Merged, None).await.unwrap();
    let third = tool.call(&ctx, &caller, "c1", &finish_args()).await;
    assert!(!third.is_error && third.end, "{}", third.content);
    assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Gate);
    assert_eq!(link.execs().len(), 1);
    assert_eq!(link.execs()[0].id.as_deref(), Some("c1.commit"));
}
