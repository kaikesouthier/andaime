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

#[test]
fn largest_fitting_keeps_the_lowest_when_nothing_fits() {
    let mut fits = |n: usize| n <= 5;
    assert_eq!(largest_fitting(2, 9, &mut fits), 5);
    assert_eq!(largest_fitting(2, 2, &mut fits), 2);
    let mut none = |_: usize| false;
    assert_eq!(largest_fitting(3, 9, &mut none), 3);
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
async fn a_long_packet_keeps_the_request_flow_and_newest_tasks_within_budget() {
    let kit = Kit::new().await;
    let long = "x".repeat(160);
    let task = |i: usize| NewTask {
        key: format!("k{i}"),
        cluster: "core".into(),
        title: format!("Long task {i}: {}", "t".repeat(90)),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            files: (0..5).map(|f| format!("src/{long}/{i}-{f}.rs")).collect(),
            exclusive: (0..5).map(|f| format!("resource:{long}-{i}-{f}")).collect(),
            reads: (0..5).map(|f| format!("docs/{long}/{i}-{f}.md")).collect(),
            done_test: "pytest".into(),
            ..TaskData::default()
        },
    };
    let ids = kit.ctx.store.add_tasks(kit.ctx.run_id, (1..=200).map(task).collect()).await.unwrap().unwrap();
    assert_eq!(ids.len(), 200);

    // A 24 KB brief and long standards: both are fixed layers of the planner's request.
    let brief = format!("Brief start.\n\n{}Brief end.\n", "One requirement.\n".repeat(1_500));
    assert!(brief.chars().count() > 24_000, "{}", brief.chars().count());
    let brief = crate::brief::Brief { text: brief, ..crate::brief::Brief::default() };
    crate::brief::keep(&kit.ctx.store, "demo", brief).await.unwrap();
    let mut settings = (*kit.ctx.settings).clone();
    settings.standards = Some(andaime_agent::Playbook {
        name: "What every change of this project must meet".into(),
        text: "Keep it simple.\n".repeat(1_500),
    });
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let tools = read_tools(Arc::new(Reader::default()));
    let req = PlanRequest::fill("core", "the core cluster is idle", 4, 2, &FlowLimits::default(), 1_000_000);
    let shown = packet_for(&ctx, &tools, &req, &HashSet::new()).await.unwrap();
    let budget = budget(&ctx, &tools).unwrap();
    assert!(shown.len() <= budget && shown.chars().count() <= budget, "{} > {budget}:\n{shown}", shown.len());
    for kept in [
        "## Why you run now",
        "Structured plan request: Fill for cluster `core`",
        "## Flow now",
        "`core` (builder): idle",
        "## The owner's brief",
        "Brief start.",
        "## Open tasks",
        "Long task 200:",
        "T-199",
        "+4 more",
    ] {
        assert!(shown.contains(kept), "{kept} missing from:\n{shown}");
    }
    assert!(shown.contains("older open task(s) not listed"), "{shown}");
    assert!(!shown.contains("- T-001 ["), "the oldest task is not listed:\n{shown}");
}

#[tokio::test]
async fn a_long_request_reason_is_capped_before_its_structured_plan() {
    let kit = Kit::new().await;
    let tools = read_tools(Arc::new(Reader::default()));
    let req = PlanRequest::fill("core", "r".repeat(10_000), 2, 1, &FlowLimits::default(), 1_000_000);
    let shown = packet_for(&kit.ctx, &tools, &req, &HashSet::new()).await.unwrap();
    assert!(shown.contains("(the rest of the request is left out)"), "{shown}");
    assert!(shown.contains("Structured plan request: Fill for cluster `core`"), "{shown}");
    assert!(shown.contains("at most 2 task(s)"), "the whole structured request stays:\n{shown}");
    assert!(req.display_reason().chars().count() < 4_500, "{}", req.display_reason().chars().count());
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

/// The packet's flow counts only live workers that can host the gate: without `repo`, without
/// ready gate sandboxes, or excluded, a worker does not cap the gate's effective concurrency.
#[tokio::test]
async fn the_packet_flow_counts_only_workers_that_can_host_the_gate() {
    let mut kit = Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.gate_parallelism = 3;
    settings.gate_per_worker = 1;
    settings.sandbox = Some(crate::sandbox::SandboxPlan {
        image: crate::sandbox::DEFAULT_IMAGE.into(),
        cpus: 1.0,
        memory_mb: 1024,
        pids: 1024,
        profiles: crate::sandbox::NetProfile::built_in(),
        gate: crate::sandbox::GateSandbox::default(),
    });
    kit.ctx.settings = Arc::new(settings);
    let caps = |repo: bool, gate: bool| andaime_proto::Capabilities {
        tools: if repo { vec!["repo".to_owned()] } else { vec!["shell".to_owned()] },
        sandbox: andaime_proto::SandboxCaps { ready: true, gate, ..Default::default() },
        ..Default::default()
    };
    let _capable = kit.ctx.hub.attach("w-01", caps(true, true));
    let _no_repo = kit.ctx.hub.attach("w-02", caps(false, true));
    let _no_gate_sandbox = kit.ctx.hub.attach("w-03", caps(true, false));

    let flow = super::flow::snapshot(&kit.ctx, &[], &[], &HashSet::new()).await;
    assert_eq!((flow.gate.effective_cap, flow.gate.parallelism), (1, 3));
    let shown = super::flow::now(&kit.ctx, &[], &[], &HashSet::new()).await;
    assert!(shown.contains("Gate: queue") && shown.contains("gate WIP"), "{shown}");

    // With sandboxes off, the repo-tool worker without gate sandboxes counts too.
    let open = RunCtx {
        settings: Arc::new(crate::run::RunSettings { sandbox: None, ..(*kit.ctx.settings).clone() }),
        ..kit.ctx.clone()
    };
    let flow = super::flow::snapshot(&open, &[], &[], &HashSet::new()).await;
    assert_eq!(flow.gate.effective_cap, 2);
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

#[tokio::test]
async fn a_normal_packet_keeps_its_required_sections_and_fits_budget() {
    let kit = Kit::new().await;
    let tools = read_tools(Arc::new(Reader::default()));
    let shown = packet(&kit.ctx, &tools, "why", &HashSet::new()).await.unwrap();
    let max = budget(&kit.ctx, &tools).unwrap();
    assert!(shown.len() <= max && shown.chars().count() <= max, "{} > {max}:\n{shown}", shown.len());
    for section in [
        "## Goal",
        "A link shortener with tests.",
        "## The project's done-test",
        "## Clusters",
        "## Lease model",
        "## Repository",
        "## Why you run now",
        "## Flow now",
        "## Open tasks",
        "Add tasks with `add_tasks`",
    ] {
        assert!(shown.contains(section), "{section} missing from:\n{shown}");
    }
}

#[tokio::test]
async fn an_oversized_goal_keeps_its_beginning_with_a_note_and_fits_budget() {
    let kit = Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.goal = format!("GOAL-BEGIN {}\n\nGOAL-END", "a long requirement. ".repeat(10_000));
    assert!(settings.goal.chars().count() > GOAL_CHARS * 2);
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let tools = read_tools(Arc::new(Reader::default()));
    let shown = packet(&ctx, &tools, "why", &HashSet::new()).await.unwrap();
    let max = budget(&ctx, &tools).unwrap();
    assert!(shown.len() <= max && shown.chars().count() <= max, "{} > {max}:\n{shown}", shown.len());
    assert!(shown.contains("## Goal\n\nGOAL-BEGIN"), "{shown}");
    assert!(shown.contains("(The rest of the goal is left out.)"), "{shown}");
    assert!(!shown.contains("GOAL-END"), "the goal's end is left out:\n{shown}");
    assert!(
        shown.contains("## Clusters") && shown.contains("## Flow now") && shown.contains("## Open tasks"),
        "{shown}"
    );
}

#[tokio::test]
async fn a_long_request_and_long_goal_together_stay_within_budget() {
    let kit = Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.goal = format!("Goal start.\n\n{}", "A long goal sentence. ".repeat(2_000));
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let tools = read_tools(Arc::new(Reader::default()));
    let req = PlanRequest::fill("core", "r".repeat(10_000), 2, 1, &FlowLimits::default(), 1_000_000);
    let shown = packet_for(&ctx, &tools, &req, &HashSet::new()).await.unwrap();
    let max = budget(&ctx, &tools).unwrap();
    assert!(shown.len() <= max && shown.chars().count() <= max, "{} > {max}:\n{shown}", shown.len());
    assert!(shown.contains("## Goal\n\nGoal start."), "{shown}");
    assert!(shown.contains("(The rest of the goal is left out.)"), "{shown}");
    assert!(shown.contains("(the rest of the request is left out)"), "{shown}");
    assert!(shown.contains("Structured plan request: Fill for cluster `core`"), "{shown}");
    assert!(shown.contains("at most 2 task(s)"), "{shown}");
}

fn with_standards(kit: &Kit, tools: &ReadTools, text: String) -> (RunCtx, usize) {
    let mut settings = (*kit.ctx.settings).clone();
    settings.standards = Some(andaime_agent::Playbook { name: "standards".into(), text });
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let fixed = fixed_bytes(&ctx, tools);
    (ctx, fixed)
}

/// The playbook overhead (system prompt framing around the standards text).
fn standards_overhead(kit: &Kit, tools: &ReadTools) -> usize {
    let base = fixed_bytes(&kit.ctx, tools);
    let (_, with) = with_standards(kit, tools, "x".repeat(100));
    with - base - 100
}

#[tokio::test]
async fn fixed_text_over_the_least_route_reach_is_a_clear_error() {
    let kit = Kit::new().await;
    let tools = read_tools(Arc::new(Reader::default()));
    let base = fixed_bytes(&kit.ctx, &tools);
    let overhead = standards_overhead(&kit, &tools);
    // Over the least reach: the fixed prompt alone no longer fits.
    let (over, fixed) = with_standards(&kit, &tools, "x".repeat(andaime_agent::Reach::LEAST));
    assert!(fixed > andaime_agent::Reach::LEAST, "{fixed}");
    let err = budget(&over, &tools).unwrap_err();
    assert!(matches!(err, PlanError::Packet(_)), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("least route reach") && text.contains("more than"), "{text}");
    let err = packet_for(&over, &tools, &PlanRequest::overseer("why"), &HashSet::new()).await.unwrap_err();
    assert!(matches!(err, PlanError::Packet(_)), "{err:?}");
    assert!(err.to_string().contains("least route reach"), "{err}");

    // Exactly the least reach: there is no room even for the turn room.
    let exact = andaime_agent::Reach::LEAST - base - overhead;
    let (exact, fixed) = with_standards(&kit, &tools, "x".repeat(exact));
    assert_eq!(fixed, andaime_agent::Reach::LEAST);
    let err = budget(&exact, &tools).unwrap_err();
    assert!(matches!(err, PlanError::Packet(_)), "{err:?}");
    assert!(err.to_string().contains("turn room"), "{err}");

    // Near the least reach: the fixed prompt leaves no room for the packet and its turn room.
    let near = andaime_agent::Reach::LEAST - base - overhead - 100;
    let (near, fixed) = with_standards(&kit, &tools, "x".repeat(near));
    assert!(fixed < andaime_agent::Reach::LEAST, "{fixed}");
    assert!(andaime_agent::Reach::LEAST - fixed <= TURN_ROOM, "{}", andaime_agent::Reach::LEAST - fixed);
    let err = budget(&near, &tools).unwrap_err();
    assert!(matches!(err, PlanError::Packet(_)), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("turn room"), "{text}");
    let err = packet_for(&near, &tools, &PlanRequest::overseer("why"), &HashSet::new()).await.unwrap_err();
    assert!(err.to_string().contains("turn room"), "{err}");
}

#[tokio::test]
async fn a_goal_is_trimmed_further_when_the_packet_is_over_budget() {
    let kit = Kit::new().await;
    let tools = read_tools(Arc::new(Reader::default()));
    let base = fixed_bytes(&kit.ctx, &tools);
    let overhead = standards_overhead(&kit, &tools);
    let wanted_budget = 6_000;
    let text_len = andaime_agent::Reach::LEAST - base - overhead - TURN_ROOM - wanted_budget;
    let mut settings = (*kit.ctx.settings).clone();
    settings.goal = format!("GOAL-BEGIN {}\n\nGOAL-END", "a long requirement. ".repeat(2_000));
    settings.standards = Some(andaime_agent::Playbook { name: "standards".into(), text: "x".repeat(text_len) });
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    assert_eq!(budget(&ctx, &tools).unwrap(), wanted_budget);
    let shown = packet(&ctx, &tools, "why", &HashSet::new()).await.unwrap();
    assert!(
        shown.len() <= wanted_budget && shown.chars().count() <= wanted_budget,
        "{} > {wanted_budget}:\n{shown}",
        shown.len()
    );
    assert!(shown.contains("## Goal\n\nGOAL-BEGIN"), "{shown}");
    assert!(shown.contains("(The rest of the goal is left out.)"), "{shown}");
    assert!(!shown.contains("GOAL-END"), "{shown}");
    assert!(
        shown.contains("## Clusters") && shown.contains("## Flow now") && shown.contains("## Open tasks"),
        "{shown}"
    );
}

#[tokio::test]
async fn a_budget_smaller_than_the_fixed_packet_sections_is_a_clear_error() {
    let kit = Kit::new().await;
    let tools = read_tools(Arc::new(Reader::default()));
    let base = fixed_bytes(&kit.ctx, &tools);
    let overhead = standards_overhead(&kit, &tools);
    // 200 bytes of packet budget: the whole turn room is kept, but even the trimmed packet is
    // larger than the budget, so the final render check must refuse it.
    let text_len = andaime_agent::Reach::LEAST - base - overhead - TURN_ROOM - 200;
    let (ctx, fixed) = with_standards(&kit, &tools, "x".repeat(text_len));
    assert_eq!(andaime_agent::Reach::LEAST - fixed, TURN_ROOM + 200);
    assert_eq!(budget(&ctx, &tools).unwrap(), 200);
    let err = packet_for(&ctx, &tools, &PlanRequest::overseer("why"), &HashSet::new()).await.unwrap_err();
    assert!(matches!(err, PlanError::Packet(_)), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("200-byte budget"), "{text}");
}
