//! What the overseer calls happens, and is known to the next review.

use super::acts::TOLD_OFTEN;
use super::testkit::{NEXT, answer};
use super::*;
use crate::run::RunEvent;
use crate::run::overseer::tests::PATIENCE;
use crate::run::overseer::{OVERSEER, review_packet, run_overseer};
use crate::run::plan::testkit::Kit;
use crate::run::plan::{PlanKind, Queued};
use andaime_agent::Role;
use andaime_store::{AgentState, Level, TaskState};
use serde_json::json;
use std::collections::VecDeque;

/// A review starts without the last one's memory: one agent was told the same a dozen times in
/// a night, though its done-test asked for the opposite.
#[tokio::test]
async fn a_review_knows_what_the_last_ones_did_and_when_words_do_not_help() {
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let (overseer, _replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
    let (message, finish) = (by("message_agent"), by("finish_review"));
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let packet =
        || async { review_packet(&kit.ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap() };
    assert!(!packet().await.contains("## What you did"), "nothing yet");

    let args = json!({"agent": "builder-01", "text": "Delete the stray page\nand go on."});
    for n in 0..=TOLD_OFTEN {
        let r = message.call(&kit.ctx, &caller, "x", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(r.content.contains("reissue_task"), n == TOLD_OFTEN, "message {n}: {}", r.content);
    }
    finish.call(&kit.ctx, &caller, "x", &json!({"summary": "All is well."})).await;
    let digest = packet().await;
    let told = "ago: wrote to builder-01: Delete the stray page and go on.";
    assert_eq!(digest.matches(told).count(), TOLD_OFTEN + 1, "{digest}");
    assert!(digest.contains("ago, your review: All is well."), "{digest}");
}

#[tokio::test]
async fn the_overseer_tools_act_through_the_control_and_the_store() {
    let kit = Kit::new().await;
    kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let call = |name: &str, args: Value| {
        let (tool, ctx, caller) = (by(name), kit.ctx.clone(), caller.clone());
        async move { tool.call(&ctx, &caller, "x", &args).await }
    };

    let r = call("pause_agent", json!({"agent": "builder-01", "reason": "loops"})).await;
    assert!(!r.is_error, "{}", r.content);
    let r = call("message_agent", json!({"agent": "builder-01", "text": "read the test first"})).await;
    assert!(!r.is_error);
    assert!(call("pause_agent", json!({"agent": "ghost", "reason": "x"})).await.is_error);
    // What it handed in is with the machine: a pause would throw that away.
    let doing = async |doing: &str| {
        kit.ctx.store.set_agent_activity("builder-01", AgentState::Tool, doing).await.unwrap();
    };
    doing("finish: the auditor reads it").await;
    let r = call("pause_agent", json!({"agent": "builder-01", "reason": "stale"})).await;
    assert!(r.is_error && r.content.contains("Its answer comes by itself"), "{}", r.content);
    doing("shell: make").await;
    // Workers are paused for how they work, never to save spend: budgets and caps carry that.
    let r = call("pause_agent", json!({"agent": "builder-01", "reason": "Throttling spend near the $5 cap"})).await;
    assert!(r.is_error && r.content.contains("never to save spend"), "{}", r.content);
    assert_eq!(
        kit.control.calls(),
        ["pause builder-01 overseer: loops", "message builder-01 [overseer] read the test first"]
    );

    assert!(call("set_priority", json!({"task": "T-001", "priority": "urgent"})).await.is_error);
    assert!(!call("set_priority", json!({"task": "T-001", "priority": "path"})).await.is_error);
    assert_eq!(kit.ctx.store.task("T-001").await.unwrap().unwrap().priority, "path");

    assert!(call("set_phase", json!({"phase": "party"})).await.is_error);
    assert!(!call("set_phase", json!({"phase": "build"})).await.is_error);
    assert_eq!(kit.ctx.store.current_run("demo").await.unwrap().phase, "build");

    let split = call("split_task", json!({"task": "T-001", "instructions": "parser and loader"}));
    let (r, req) = tokio::join!(split, answer(&mut replans, NEXT));
    assert!(!r.is_error, "{}", r.content);
    let split_task = kit.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!(split_task.state, TaskState::Ready);
    assert!(!split_task.data.repair_pending, "agents may take it until its planner starts");
    assert!(req.reason.contains("parser and loader"));
    assert_eq!(req.kind, PlanKind::Split { target: "T-001".into() });
    assert!(req.is_repair());

    let r = call("retire_task", json!({"task": "T-001", "reason": "main does it already"})).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(kit.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Replaced);

    let flag = json!({"matter": "security", "title": "Needs a key", "detail": "no API key"});
    assert!(!call("flag_owner", flag).await.is_error);
    let flagged = kit.ctx.store.notable_events(10).await.unwrap();
    assert!(flagged.iter().any(|e| e.kind == "owner" && e.level == Level::Warn && e.title == "Needs a key"));
    assert_eq!(flagged[0].subject, "security", "a flag carries its matter");
    let question = json!({"matter": "scope", "title": "Decide whether to let M1 continue"});
    let r = call("flag_owner", question).await;
    assert!(r.is_error && r.content.contains("ask_owner"), "a flag asks nothing: {}", r.content);
    let machine = json!({"matter": "scope", "title": "builder-03 keeps failing its shell"});
    assert!(call("flag_owner", machine).await.is_error, "the machine's own work never reaches the owner");

    let r = call("finish_review", json!({"summary": "fine"})).await;
    assert!(r.end && !r.is_error);
}

/// The tools called every request queued, whatever the plan master did with it.
#[tokio::test]
async fn the_overseer_hears_what_became_of_its_plan_requests() {
    let kit = Kit::new().await;
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "replan").unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let args = json!({"instructions": "add X", "cluster": "core"});
    for (queued, refused, says) in [
        (NEXT, false, "Queued: a re-plan of `core` is next."),
        (Queued::Waiting { behind: 2 }, false, "waits behind 2 other"),
        (Queued::Joined, false, "was waiting already, and has your instructions now"),
        (Queued::NoRoom, true, "not queued"),
        (Queued::Running, true, "not queued: a planner works on"),
        (Queued::Full, true, "not queued: as many plans wait as may"),
    ] {
        let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, queued));
        assert!(r.is_error == refused && r.content.contains(says), "{queued:?}: {}", r.content);
        assert_eq!((&req.kind, req.cluster.as_deref()), (&PlanKind::OverseerReplan, Some("core")));
    }
    let r = tool.call(&kit.ctx, &caller, "x", &json!({"instructions": "add X", "cluster": "party"})).await;
    assert!(r.is_error && r.content.contains("the clusters are core, study"), "{}", r.content);
}

/// Rule 4 of a run's end: without a done-test the overseer ends the run, never while a task
/// is open, and once it is done the overseer reviews and re-plans no more.
/// A project with outcomes is done when they work, and asks for its work itself.
#[tokio::test]
async fn outcomes_end_the_run_and_a_replan_adds_one_task() {
    let kit = Kit::new().await;
    let (overseer, mut replans) = kit.overseer();
    let data = andaime_store::OutcomeData { says: "A link is made short".into(), ..Default::default() };
    kit.ctx.store.put_outcome("demo", "A", 1, data).await.unwrap();
    let settings = RunSettings { done_test: None, ..(*kit.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let packet = review_packet(&ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap();
    assert!(packet.contains("A link is made short") && !packet.contains("call `finish_run`"), "{packet}");

    let tools = tools(&overseer, &ctx.settings);
    let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let id = kit.add_task("Parse the config").await;
    ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
    let r = by("finish_run").call(&ctx, &caller, "x", &json!({"summary": "Done."})).await;
    assert!(r.is_error && r.content.contains("not tried on it: A."), "{}", r.content);
    assert!(!ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap().is_done());

    let args = json!({"instructions": "The lint job is broken"});
    let replan = by("replan");
    let (r, asked) = tokio::join!(replan.call(&ctx, &caller, "x", &args), answer(&mut replans, NEXT));
    assert!(!r.is_error, "{}", r.content);
    assert_eq!((asked.max_tasks, asked.kind), (1, PlanKind::OverseerReplan));
}

#[tokio::test]
async fn finish_run_ends_a_run_without_a_done_test_only_when_no_task_is_open() {
    let kit = Kit::new().await;
    let (overseer, _replans) = kit.overseer();
    let names = |s: &RunSettings| tools(&overseer, s).iter().map(|t| t.spec().name).collect::<Vec<_>>();
    assert!(!names(&kit.ctx.settings).contains(&"finish_run".to_owned()), "a done-test ends this project's run");
    let settings =
        RunSettings { done_test: None, flow: crate::run::FlowSettings::default(), ..(*kit.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    assert_eq!(names(&ctx.settings).last().map(String::as_str), Some("finish_run"));
    let digest = review_packet(&ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap();
    assert!(digest.contains("call `finish_run`"), "{digest}");

    let id = kit.add_task("Parse the config").await;
    let tools = tools(&overseer, &ctx.settings);
    let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let args = json!({"summary": "A link shortener with its tests."});
    let r = by("finish_run").call(&ctx, &caller, "x", &args).await;
    assert!(r.is_error && !r.end && r.content.contains("1 task(s) are still open (T-001)"), "{}", r.content);
    assert!(!ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap().is_done());
    assert!(!ctx.shutdown.is_cancelled());

    ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
    let mut events = ctx.events.subscribe();
    let r = by("finish_run").call(&ctx, &caller, "x", &args).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let run = ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap();
    assert!(run.is_done());
    assert_eq!(run.done_summary.as_deref(), Some("A link shortener with its tests."));
    assert_eq!(run.done_commit, None, "the repository has no commit");
    assert_eq!(events.try_recv().unwrap(), RunEvent::Run);
    assert!(ctx.shutdown.is_cancelled(), "the run's own stop fires: its loops end");
    let ends: Vec<_> =
        ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.title == "Run done").collect();
    assert_eq!(ends.len(), 1);
    assert_eq!((ends[0].level, ends[0].kind.as_str()), (Level::Info, "run"));
    let again = by("finish_run").call(&ctx, &caller, "x", &args).await;
    assert!(!again.is_error && again.end, "a repeat after a restart ends nothing twice");
    assert_eq!(ctx.store.recent_events(20).await.unwrap().iter().filter(|e| e.title == "Run done").count(), 1);

    let r = by("replan").call(&ctx, &caller, "x", &json!({"instructions": "more"})).await;
    assert!(r.is_error && r.content.contains("the run is done"), "{}", r.content);

    // The overseer's loop, started on the done run (as by a restart), reviews nothing.
    let live = RunCtx { shutdown: tokio_util::sync::CancellationToken::new(), ..ctx.clone() };
    let task = tokio::spawn(run_overseer(live.clone(), overseer));
    live.emit(RunEvent::Escalation { agent: "gate".into(), reason: "look".into() });
    tokio::time::timeout(PATIENCE, task).await.expect("the overseer stops on a done run").unwrap();
    assert_eq!(kit.script.requests(), 0, "no provider call after the run is done");
}
