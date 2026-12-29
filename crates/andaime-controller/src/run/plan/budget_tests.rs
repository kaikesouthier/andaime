//! What a request allows its planner to add, and what the run has room for.

use super::*;
use crate::run::flow::FlowLimits;
use crate::run::names::PLANNER;
use crate::run::plan::amend::AmendTask;
use crate::run::plan::request::PlanRequest;
use crate::run::plan::tests::{caller, caller_of, distinct_task, task, with_policy, with_request};
use crate::run::testkit::Kit;
use andaime_store::{LeasePolicy, NewTask, TaskState};
use std::sync::Arc;

#[tokio::test]
async fn fill_request_defaults_to_improve_enforces_budget_and_refuses_replaces_and_unblock() {
    let limits = FlowLimits::default();
    let now = 1_000_000;
    // Fill with max 2 tasks, max 1 non-improve: omitted priorities default to improve.
    let kit = Kit::new().await;
    let req = PlanRequest::fill("core", "the core cluster is idle", 2, 1, &limits, now);
    with_request(&kit, PLANNER, 1, &req).await;
    let c = caller_of(PLANNER, 1);
    let r =
        AddTasks.call(&kit.ctx, &c, "f.1", &json!({"tasks": [distinct_task("a", &[]), distinct_task("b", &[])]})).await;
    assert!(!r.is_error, "{}", r.content);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    assert_eq!(tasks.iter().map(|t| t.priority.as_str()).collect::<Vec<_>>(), ["improve", "improve"]);
    let r = AddTasks.call(&kit.ctx, &c, "f.2", &json!({"tasks": [distinct_task("c", &[])]})).await;
    assert!(r.is_error && r.content.contains("at most 2 task(s) in this session"), "{}", r.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 2, "nothing past the quota was added");
    let r = AddTasks.call(&kit.ctx, &c, "f.3", &json!({"replaces": "T-001", "tasks": [distinct_task("d", &[])]})).await;
    assert!(r.is_error && r.content.contains("only allowed for a Split or Reissue request"), "{}", r.content);

    // Non-improve quota: 1 path/normal per Fill, defaulting to improve.
    let kit = Kit::new().await;
    let req = PlanRequest::fill("core", "fill", 4, 1, &limits, now);
    with_request(&kit, PLANNER, 1, &req).await;
    let c = caller_of(PLANNER, 1);
    let mut p = distinct_task("p", &[]);
    p["priority"] = json!("path");
    let mut n = distinct_task("n", &[]);
    n["priority"] = json!("normal");
    let r = AddTasks.call(&kit.ctx, &c, "q.1", &json!({"tasks": [p, n]})).await;
    assert!(r.is_error && r.content.contains("at most 1 non-improve"), "{}", r.content);
    assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty(), "the whole batch was refused");
    let mut p = distinct_task("p", &[]);
    p["priority"] = json!("path");
    let imp = distinct_task("imp", &[]);
    let r = AddTasks.call(&kit.ctx, &c, "q.2", &json!({"tasks": [p, imp]})).await;
    assert!(!r.is_error, "{}", r.content);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    assert_eq!(tasks.iter().map(|t| t.priority.as_str()).collect::<Vec<_>>(), ["path", "improve"]);

    // Unblock refuses every add_tasks call.
    let kit = Kit::new().await;
    let req = PlanRequest::unblock("core", "narrow T-001", &limits, now);
    with_request(&kit, PLANNER, 1, &req).await;
    let r = AddTasks.call(&kit.ctx, &caller_of(PLANNER, 1), "u.1", &json!({"tasks": [distinct_task("a", &[])]})).await;
    assert!(
        r.is_error && r.content.contains("Unblock request") && r.content.contains("`add_tasks` is not allowed"),
        "{}",
        r.content
    );
    assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty());
}

#[tokio::test]
async fn split_request_allows_only_its_target() {
    let kit = Kit::new().await;
    let big = kit.add_task("Big task").await;
    let req = PlanRequest::split(&big, "split it");
    with_request(&kit, PLANNER, 1, &req).await;
    let c = caller_of(PLANNER, 1);
    let other = kit.add_task("Other task").await;
    let pieces = json!({"replaces": other, "tasks": [distinct_task("a", &[])]});
    let r = AddTasks.call(&kit.ctx, &c, "s.1", &pieces).await;
    assert!(r.is_error && r.content.contains(&format!("`replaces` must be `{big}`")), "{}", r.content);
    let missing = json!({"tasks": [distinct_task("a", &[])]});
    let r = AddTasks.call(&kit.ctx, &c, "s.2", &missing).await;
    assert!(r.is_error && r.content.contains(&format!("pass `replaces` = \"{big}\"")), "{}", r.content);
    let ok = json!({"replaces": big, "tasks": [task("a", &[]), task("b", &["a"])]});
    let r = AddTasks.call(&kit.ctx, &c, "s.3", &ok).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(kit.ctx.store.task(&big).await.unwrap().unwrap().state, TaskState::Replaced);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 4, "big, other and two pieces");
}

#[tokio::test]
async fn store_admission_enforces_gate_wip_cluster_wip_and_born_blocked_atomically() {
    let c = caller();
    // Gate WIP cap = wip_limit (3) + ready_headroom (1) = 4 ready build tasks.
    let of_three = |mut kit: Kit| {
        let mut settings = (*kit.ctx.settings).clone();
        settings.flow.gate_wip_limit = 3;
        kit.ctx.settings = Arc::new(settings);
        kit
    };
    let kit = of_three(Kit::new().await);
    let batch = |n: usize, prefix: &str| -> Value {
        let tasks: Vec<Value> = (0..n).map(|i| distinct_task(&format!("{prefix}{i}"), &[])).collect();
        json!({"tasks": tasks})
    };
    let r = AddTasks.call(&kit.ctx, &c, "g.1", &batch(4, "a")).await;
    assert!(!r.is_error, "{}", r.content);
    let r = AddTasks.call(&kit.ctx, &c, "g.2", &batch(1, "z")).await;
    assert!(
        r.is_error && r.content.contains("gate WIP is full") && r.content.contains("the cap is 4 and 0 slot(s) remain"),
        "{}",
        r.content
    );
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 4, "the refused batch added nothing");

    // Per-cluster WIP cap: 1 configured agent * 2 = 2 tasks.
    let kit = Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.clusters[0].agents = 1;
    let capped = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let r = AddTasks.call(&capped, &c, "c.1", &batch(2, "a")).await;
    assert!(!r.is_error, "{}", r.content);
    let r = AddTasks.call(&capped, &c, "c.2", &batch(1, "z")).await;
    assert!(
        r.is_error
            && r.content.contains("cluster `core` is at its WIP cap")
            && r.content.contains("the cap is 2 and 0 slot(s) remain"),
        "{}",
        r.content
    );
    assert_eq!(capped.store.tasks(capped.run_id).await.unwrap().len(), 2);

    // Born-blocked rule: a ready task whose hard lease overlaps a Running holder is refused
    // with the holder's id/state/cluster/lease; declaring a dependency makes it wait.
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let holder = kit.add_task("Holder").await;
    let row = kit.ctx.store.task(&holder).await.unwrap().unwrap();
    assert!(kit.ctx.store.claim_task(&holder, "builder-01", row.data).await.unwrap());
    assert_eq!(kit.ctx.store.task(&holder).await.unwrap().unwrap().state, TaskState::Running);
    let mut blocked = distinct_task("blocked", &[]);
    blocked["title"] = json!("Touches the same files");
    blocked["files"] = json!(["src/**"]);
    blocked["done_test"] = json!("python3 -m unittest tests.test_block");
    let r = AddTasks.call(&kit.ctx, &c, "b.1", &json!({"tasks": [blocked]})).await;
    assert!(
        r.is_error
            && r.content.contains(&format!("would start lease-blocked by {holder}"))
            && r.content.contains("running")
            && r.content.contains("cluster `core`")
            && r.content.contains("src/**")
            && r.content.contains("dependency"),
        "{}",
        r.content
    );
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
    let mut waiting = distinct_task("waiting", &[holder.as_str()]);
    waiting["title"] = json!("Touches the same files after");
    waiting["files"] = json!(["src/**"]);
    waiting["done_test"] = json!("python3 -m unittest tests.test_waiting");
    let r = AddTasks.call(&kit.ctx, &c, "b.2", &json!({"tasks": [waiting]})).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().last().unwrap().state, TaskState::Waiting);

    // Under optimistic leases, overlapping write intent is allowed (no hard scope).
    let optimistic = with_policy(&kit.ctx, LeasePolicy::Optimistic);
    let mut overlap = distinct_task("overlap", &[]);
    overlap["title"] = json!("Optimistic overlap");
    overlap["files"] = json!(["src/overlap.rs"]);
    overlap["done_test"] = json!("python3 -m unittest tests.test_overlap");
    let r = AddTasks.call(&optimistic, &c, "b.3", &json!({"tasks": [overlap]})).await;
    assert!(!r.is_error, "{}", r.content);

    // Two concurrent batches cannot both pass the same cap: SQLite serializes the transaction.
    let kit = of_three(Kit::new().await);
    let (a, b) = (caller_of(PLANNER, 1), caller_of(PLANNER, 2));
    let (pa, pb) = (batch(3, "p"), batch(3, "q"));
    let (first, second) =
        tokio::join!(AddTasks.call(&kit.ctx, &a, "x.1", &pa), AddTasks.call(&kit.ctx, &b, "x.2", &pb));
    let failures = [&first, &second].into_iter().filter(|r| r.is_error).count();
    assert_eq!(failures, 1, "one concurrent batch wins and the other is refused: {first:?} {second:?}");
    let refused = if first.is_error { first } else { second };
    assert!(refused.content.contains("gate WIP is full"), "{}", refused.content);
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 3, "only the winning batch was added");
}

#[tokio::test]
async fn a_paused_task_that_was_repaired_goes_on_unless_its_planner_says_otherwise() {
    let kit = Kit::new().await;
    let id = kit.add_task("Alpha").await;
    with_request(&kit, PLANNER, 1, &PlanRequest::reissue(&[id.as_str()], "what stopped it is mended")).await;
    let amended = async |state: TaskState, args: serde_json::Value| {
        kit.ctx.store.set_task_state(&id, state, None).await.unwrap();
        let r = AmendTask.call(&kit.ctx, &caller(), "a.1", &args).await;
        assert!(!r.is_error, "{}", r.content);
        (kit.ctx.store.task(&id).await.unwrap().unwrap().state, r.content)
    };

    let mended = json!({"task": id, "done_test": "python3 -m unittest tests.test_a", "files": ["src/a.py"]});
    let (state, said) = amended(TaskState::Paused, mended).await;
    assert_eq!(state, TaskState::Ready);
    assert!(said.contains("ready to dispatch"), "{said}");

    let stay = json!({"task": id, "description": "Wait for the owner.", "requeue": false});
    let (state, said) = amended(TaskState::Paused, stay).await;
    assert_eq!(state, TaskState::Paused);
    assert!(said.contains("nobody works on it until it is amended with `requeue`"), "{said}");

    // Work that was sent back goes to its agent as it is, with what it was told.
    let (state, _) = amended(TaskState::SentBack, json!({"task": id, "description": "Do this too."})).await;
    assert_eq!(state, TaskState::SentBack);
}

#[tokio::test]
async fn reissue_request_supports_multi_target_replace_and_amend_task_repairs_paused_packets() {
    let kit = Kit::new().await;
    let c = caller();
    let a = kit.add_task("Alpha").await;
    let b = kit.add_task("Beta").await;
    let g = kit.add_task("Gamma").await;
    let req = PlanRequest::reissue(&[a.as_str(), g.as_str()], "repair the paused work");
    with_request(&kit, PLANNER, 1, &req).await;

    // amend_task repairs a task in place, normalizing python and resetting a paused state.
    kit.ctx.store.set_task_state(&a, TaskState::Paused, None).await.unwrap();
    let amend = json!({
        "task": a, "done_test": "python -m unittest tests.test_a", "files": ["src/a.py"],
        "description": "Repaired work", "requeue": true
    });
    let r = AmendTask.call(&kit.ctx, &c, "a.1", &amend).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("normalized `done_test`"), "{}", r.content);
    let amended = kit.ctx.store.task(&a).await.unwrap().unwrap();
    assert_eq!(amended.state, TaskState::Ready);
    assert_eq!(amended.data.done_test, "python3 -m unittest tests.test_a");
    assert_eq!(amended.data.description, "Repaired work");
    assert_eq!(amended.data.lease_rev, 1, "a lease change bumps lease_rev");

    // amend_task is refused for a task outside the Reissue request or in a running state.
    let out = AmendTask.call(&kit.ctx, &c, "a.2", &json!({"task": b, "description": "nope"})).await;
    assert!(out.is_error && out.content.contains("cannot amend"), "{}", out.content);
    kit.ctx.store.set_task_state(&a, TaskState::Running, Some(Some("builder-01"))).await.unwrap();
    let running = AmendTask.call(&kit.ctx, &c, "a.3", &json!({"task": a, "description": "stale"})).await;
    assert!(
        running.is_error && running.content.contains("only ready, waiting, sent-back or paused"),
        "{}",
        running.content
    );
    kit.ctx.store.set_task_state(&a, TaskState::Ready, Some(None)).await.unwrap();

    // add_tasks with `replaces` as an array replaces both targets atomically and records lineage.
    kit.ctx.store.set_task_state(&g, TaskState::Paused, None).await.unwrap();
    let args = json!({
        "replaces": [a, g],
        "tasks": [
            {"key": "a2", "title": "Alpha repaired", "description": "do alpha", "kind": "build", "cluster": "core",
             "done_test": "python3 -m unittest tests.test_alpha", "files": ["src/alpha.py"]},
            {"key": "g2", "title": "Gamma repaired", "description": "do gamma", "kind": "build", "cluster": "core",
             "done_test": "python3 -m unittest tests.test_gamma", "files": ["src/gamma.py"]}
        ]
    });
    let r = AddTasks.call(&kit.ctx, &c, "a.5", &args).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains(&format!("They replace {a}, {g}")), "{}", r.content);
    for old in [&a, &g] {
        let row = kit.ctx.store.task(old).await.unwrap().unwrap();
        assert_eq!(row.state, TaskState::Replaced, "{old}");
        assert_eq!(row.data.replaced_by.len(), 2);
    }
    // A Reissue request cannot replace a task outside its target list.
    let req2 = PlanRequest::reissue(&[a.as_str()], "only alpha");
    with_request(&kit, PLANNER, 2, &req2).await;
    let c2 = caller_of(PLANNER, 2);
    let out = AddTasks
        .call(
            &kit.ctx,
            &c2,
            "a.6",
            &json!({"replaces": g, "tasks": [
                {"key": "x", "title": "X", "description": "d", "kind": "build", "cluster": "core",
                 "done_test": "python3 -m unittest tests.test_x", "files": ["src/x.py"]}
            ]}),
        )
        .await;
    assert!(out.is_error && out.content.contains("cannot include"), "{}", out.content);
}

#[tokio::test]
async fn planner_admission_admits_research_and_over_cap_repairs_while_gate_is_full() {
    let kit = Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.clusters[0].agents = 20;
    settings.flow.gate_wip_limit = 3;
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let c = caller();
    let batch = |n: usize, prefix: &str| -> Value {
        let tasks: Vec<Value> = (0..n).map(|i| distinct_task(&format!("{prefix}{i}"), &[])).collect();
        json!({"tasks": tasks})
    };
    // wip_limit 3 + ready_headroom 1 = 4; repair headroom max(2, 1) = 2.
    let r = AddTasks.call(&ctx, &c, "ad.1", &batch(4, "a")).await;
    assert!(!r.is_error, "{}", r.content);
    // The gate is full, but a research-only batch is admitted.
    let research = json!({"tasks": [{"key": "r", "title": "Research gap", "description": "read", "kind": "research",
        "cluster": "study"}]});
    let r = AddTasks.call(&ctx, &c, "ad.2", &research).await;
    assert!(!r.is_error, "{}", r.content);
    // Splitting a paused task 1->2 consumes repair headroom: 3 ready remain, 2 new pieces
    // free 1 -> after 5, above the normal cap 4 but within the repair cap 4 + 2 = 6.
    let paused = "T-001".to_owned();
    ctx.store.set_task_state(&paused, TaskState::Paused, None).await.unwrap();
    let split = json!({"replaces": paused, "tasks": [
        {"key": "s1", "title": "Split one", "description": "fix one", "kind": "build", "cluster": "core",
         "done_test": "python3 -m unittest tests.test_split1", "files": ["src/split1.py"]},
        {"key": "s2", "title": "Split two", "description": "fix two", "kind": "build", "cluster": "core",
         "done_test": "python3 -m unittest tests.test_split2", "files": ["src/split2.py"]}
    ]});
    let r = AddTasks.call(&ctx, &c, "ad.3", &split).await;
    assert!(!r.is_error, "repair-lane split: {}", r.content);
    assert_eq!(ctx.store.task(&paused).await.unwrap().unwrap().state, TaskState::Replaced);
    // An already over-cap graph refuses a normal add and a worsening split, but admits
    // research-only work and a net-zero replacement of a paused task.
    let raw: Vec<NewTask> = (0..5)
        .map(|i| NewTask {
            key: String::new(),
            cluster: "core".into(),
            title: format!("Raw {i}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                description: "raw".into(),
                done_test: format!("python3 -m unittest tests.test_raw{i}"),
                files: vec![format!("src/raw{i}.py")],
                ..TaskData::default()
            },
        })
        .collect();
    let raw_ids = ctx.store.add_tasks(ctx.run_id, raw).await.unwrap().unwrap();
    let raw_paused = raw_ids[0].clone();
    ctx.store.set_task_state(&raw_paused, TaskState::Paused, None).await.unwrap();
    let normal = AddTasks.call(&ctx, &c, "ad.4", &batch(1, "over")).await;
    assert!(normal.is_error && normal.content.contains("gate WIP is full"), "{}", normal.content);
    let research_again = json!({"tasks": [{"key": "r2", "title": "Research more", "description": "read", "kind": "research",
        "cluster": "study"}]});
    let r = AddTasks.call(&ctx, &c, "ad.5", &research_again).await;
    assert!(!r.is_error, "research over cap: {}", r.content);
    let replace = json!({"replaces": raw_paused, "tasks": [
        {"key": "rep", "title": "Replacement one", "description": "fix", "kind": "build", "cluster": "core",
         "done_test": "python3 -m unittest tests.test_rep", "files": ["src/rep.py"]}
    ]});
    let r = AddTasks.call(&ctx, &c, "ad.6", &replace).await;
    assert!(!r.is_error, "net-zero replacement over cap: {}", r.content);
    assert_eq!(ctx.store.task(&raw_paused).await.unwrap().unwrap().state, TaskState::Replaced);
}
