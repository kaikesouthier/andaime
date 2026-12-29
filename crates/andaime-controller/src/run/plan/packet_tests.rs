//! What a planner reads, and that it begins the same each time.

use super::*;
use crate::run::ControllerTool;
use crate::run::flow::FlowLimits;
use crate::run::lease_tools::NarrowLease;
use crate::run::plan::tests::{Reader, caller, read_tools, with_policy};
use crate::run::testkit::Kit;
use andaime_store::{LeaseMode, NewTask, TaskData};
use serde_json::json;
use std::sync::Arc;

#[test]
fn quoted_text_cannot_end_its_quote_or_start_a_line() {
    assert_eq!(quote("Parse the config", 120), "\"Parse the config\"");
    assert_eq!(quote(" a \"b\" \\ c\nd\r\te ", 120), r#""a \"b\" \\ c\nd\r\te""#);
    assert_eq!(quote("x\u{1b}[2J\u{2028}y\u{202e}z", 120), r#""x\u{001b}[2J\u{2028}y\u{202e}z""#);
    assert_eq!(quote("abcdef", 3), "\"abc…\"");
    assert_eq!(quote("Ação", 120), "\"Ação\"", "letters stay as they are");
}

#[tokio::test]
async fn planner_packet_shows_leases_actual_files_blockers_and_updates_after_narrow() {
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let holder = NewTask {
        key: "holder".into(),
        cluster: "core".into(),
        title: "Holder".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { done_test: "pytest".into(), files: vec!["docs/research/**".into()], ..TaskData::default() },
    };
    let ready = NewTask {
        key: "narrow".into(),
        cluster: "core".into(),
        title: "Narrow".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: vec!["docs/research/topic-a.md".into()],
            reads: vec!["docs/spec.md".into()],
            exclusive: vec!["resource:db".into()],
            actual_files: vec!["docs/research/topic-a.md".into(), "docs/extra.md".into()],
            base_sha: "1a2b3c4d5e6f".into(),
            lease_rev: 2,
            ..TaskData::default()
        },
    };
    let ids = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![holder, ready]).await.unwrap().unwrap();
    let holder_row = kit.ctx.store.task(&ids[0]).await.unwrap().unwrap();
    assert!(kit.ctx.store.claim_task(&ids[0], "builder-01", holder_row.data).await.unwrap());

    let tools = read_tools(Arc::new(Reader::default()));
    let shown = packet(&kit.ctx, &tools, "why", &HashSet::new()).await.unwrap();
    assert!(shown.contains("## Lease model"), "{shown}");
    assert!(shown.contains("The run policy is `legacy`"), "{shown}");
    assert!(shown.contains("; lease serial"), "{shown}");
    assert!(shown.contains("writes \"docs/research/**\""), "{shown}");
    assert!(shown.contains("writes \"docs/research/topic-a.md\""), "{shown}");
    assert!(shown.contains("exclusive \"resource:db\""), "{shown}");
    assert!(shown.contains("reads \"docs/spec.md\""), "{shown}");
    assert!(shown.contains("changed \"docs/research/topic-a.md\", \"docs/extra.md\""), "{shown}");
    assert!(shown.contains("undeclared \"docs/extra.md\""), "{shown}");
    assert!(shown.contains("base 1a2b3c4"), "{shown}");
    assert!(shown.contains("lease_rev 2"), "{shown}");
    assert!(shown.contains("; blocked by T-001 on \"docs/research/**\""), "{shown}");

    let before = crate::run::dispatch::analyze_blockers(
        &kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap(),
        &kit.ctx.store.agents(kit.ctx.run_id).await.unwrap(),
        &["w-1".to_owned()].into(),
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
    );
    assert_eq!(before.lease_blocked, 1, "{}", before.compact());

    // Narrowing the holder unblocks the ready task and updates the next packet.
    let r = NarrowLease
        .call(
            &kit.ctx,
            &caller(),
            "n1",
            &json!({"task": "T-001", "lease_rev": 0, "files": ["docs/research/topic-b.md"]}),
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    let after = crate::run::dispatch::analyze_blockers(
        &kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap(),
        &kit.ctx.store.agents(kit.ctx.run_id).await.unwrap(),
        &["w-1".to_owned()].into(),
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
    );
    assert_eq!(after.lease_blocked, 0, "{}", after.compact());
    let shown = packet(&kit.ctx, &tools, "why", &HashSet::new()).await.unwrap();
    assert!(!shown.contains("blocked by T-001"), "{shown}");
    assert!(shown.contains("writes \"docs/research/topic-b.md\""), "{shown}");

    // Under the optimistic policy an overlapping writer is reported as merge risk, not blocked.
    let optimistic = with_policy(&kit.ctx, LeasePolicy::Optimistic);
    let mut rows = kit.ctx.store.tasks(optimistic.run_id).await.unwrap();
    for t in &mut rows {
        t.data.lease_mode = LeaseMode::Optimistic;
        if t.id == "T-001" {
            t.data.files = vec!["docs/**".into()];
        } else {
            t.data.files = vec!["docs/a.md".into()];
        }
        kit.ctx.store.set_task_data(&t.id, &t.data).await.unwrap();
    }
    let shown = packet(&optimistic, &tools, "why", &HashSet::new()).await.unwrap();
    assert!(shown.contains("optimistic"), "{shown}");
    assert!(shown.contains("; merge risk with T-001 on \"docs/**\""), "{shown}");
    assert!(shown.contains("write intent"), "{shown}");
}

#[tokio::test]
async fn the_plan_master_gets_the_whole_brief_and_not_its_beginning_alone() {
    let kit = Kit::new().await;
    let text = format!("# Tables\n\n{}\nNever take a version from NVD.\n", "One product per folder.\n".repeat(90));
    let mut settings = (*kit.ctx.settings).clone();
    settings.goal = crate::brief::goal(&text);
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let tools = read_tools(Arc::new(Reader::default()));
    let keep = async |text: String| {
        let brief = crate::brief::Brief { text, ..crate::brief::Brief::default() };
        crate::brief::keep(&ctx.store, &ctx.settings.project, brief).await.unwrap();
        packet(&ctx, &tools, "why", &HashSet::new()).await.unwrap()
    };
    let shown = keep(text.clone()).await;
    assert!(shown.contains("Never take a version from NVD.") && !shown.contains("begins so"), "{shown}");
    assert!(!shown.contains("## Goal"), "it is where the brief begins");
    let long = keep(format!("{text}{}The end.\n", "And more of it.\n".repeat(3_000))).await;
    assert!(long.contains("Read the rest in BRIEF.md.") && !long.contains("The end."));
    assert!(keep("Another brief.\n".into()).await.contains("## Goal"), "the owner wrote a goal of their own");
}

#[tokio::test]
async fn packet_shows_flow_summary_budget_and_open_tasks() {
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let closed = kit.add_task("Closed task").await;
    kit.ctx.store.set_task_state(&closed, TaskState::Merged, None).await.unwrap();
    let gated = kit.add_task("Gated task").await;
    kit.ctx.store.set_task_state(&gated, TaskState::Gate, None).await.unwrap();
    let _ready = kit.add_task("Ready task").await;
    let tools = read_tools(Arc::new(Reader::default()));
    let limits = FlowLimits::default();
    let req = PlanRequest::fill("core", "the core cluster is idle", 4, 2, &limits, 1_000_000);
    let shown = packet_for(&kit.ctx, &tools, &req, &HashSet::new()).await.unwrap();
    assert!(shown.contains("## Flow now"), "{shown}");
    assert!(shown.contains("Gate: queue") && shown.contains("gate WIP"), "{shown}");
    assert!(shown.contains("`core` (builder): idle"), "{shown}");
    assert!(shown.contains("gate 1"), "{shown}");
    assert!(shown.contains("Structured plan request: Fill for cluster `core`"), "{shown}");
    assert!(shown.contains("at most 4 task(s)") && shown.contains("at most 2 of them"), "{shown}");
    assert!(shown.contains("Gated task") && shown.contains("Ready task"), "open tasks listed:\n{shown}");
    assert!(shown.contains("## Merged so far\n\n- T-001 (core) \"Closed task\"\n"), "{shown}");
    let open = shown.split("## Open tasks").nth(1).unwrap();
    assert!(!open.contains("Closed task"), "a merged task is no open one:\n{shown}");
    assert!(open.contains("1 task(s) are merged and 0 replaced so far."), "{shown}");
}

/// Each plan read the repository again to learn what it holds, and the packet began with the
/// reason, which is new every time, so no part of it came from the provider's cache.
#[tokio::test]
async fn the_packet_starts_the_same_and_lists_what_is_merged() {
    let kit = Kit::new().await;
    let done = |i: usize| {
        let (cluster, file) = if i == 7 { ("study", "notes/a.md") } else { ("core", "src/a.py") };
        let file = if i == 9 { "billing/ledger.py" } else { file };
        NewTask {
            key: format!("k{i}"),
            cluster: cluster.into(),
            title: format!("Piece {i}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: vec![file.into()], ..TaskData::default() },
        }
    };
    let store = &kit.ctx.store;
    let ids = store.add_tasks(kit.ctx.run_id, (1..=130).map(done).collect()).await.unwrap().unwrap();
    for id in &ids {
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    let ledger = NewTask { data: TaskData { files: vec!["billing/**".into()], ..TaskData::default() }, ..done(131) };
    let ledger = store.add_tasks(kit.ctx.run_id, vec![ledger]).await.unwrap().unwrap().remove(0);
    let tools = read_tools(Arc::new(Reader::default()));
    let shown = async |req: PlanRequest| packet_for(&kit.ctx, &tools, &req, &HashSet::new()).await.unwrap();
    let study = shown(PlanRequest { cluster: Some("study".into()), ..PlanRequest::overseer("more notes") }).await;
    let repair = shown(PlanRequest::reissue(&[&ledger], "mend it")).await;

    let head = |p: &str| p.split("\nMerged before those").next().unwrap().to_owned();
    assert_eq!(head(&study), head(&repair), "what does not depend on the request comes first");
    let first = head(&study);
    assert!(first.contains("(core) \"Piece 61\"") && first.contains("(core) \"Piece 130\""), "{first}");
    assert!(!first.contains("\"Piece 60\""), "only the last ones: {first}");
    assert!(study.contains("(study) \"Piece 7\"") && !study.contains("\"Piece 9\""), "its cluster: {study}");
    assert!(repair.contains("(core) \"Piece 9\"") && !repair.contains("\"Piece 7\""), "its files: {repair}");

    store.set_task_state(&ledger, TaskState::Merged, None).await.unwrap();
    let next = shown(PlanRequest::overseer("again")).await;
    assert!(next.starts_with(&first), "a merge adds a line to the end of the list");
}
