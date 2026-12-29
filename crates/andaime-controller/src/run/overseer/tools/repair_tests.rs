//! Work that goes on is left alone, and nothing is given out again for ever.

use super::*;
use crate::run::Caller;
use crate::run::overseer::OVERSEER;
use crate::run::overseer::tools::testkit::{NEXT, answer};
use crate::run::overseer::tools::tools;
use crate::run::plan::PlanKind;
use crate::run::plan::testkit::Kit;
use andaime_agent::Role;
use andaime_store::AgentState;
use serde_json::json;
use std::sync::Arc;

/// A task left running under an agent that was paused or failed cannot be split while it
/// reads as running: splitting takes it off its agent and holds it for the re-plan.
#[tokio::test]
async fn split_task_takes_a_running_task_off_its_agent() {
    let kit = Kit::new().await;
    let id = kit.add_task("Big task").await;
    kit.add_agent("builder-01").await;
    let data = kit.ctx.store.task(&id).await.unwrap().unwrap().data;
    assert!(kit.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
    kit.ctx.store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
    kit.ctx.store.set_agent_hold("builder-01", AgentState::Paused, "watchdogs: stuck").await.unwrap();
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "split_task").unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let args = json!({"task": id, "instructions": "smaller pieces"});
    let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(kit.control.calls(), ["release builder-01 T-001"]);
    let t = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Ready, None), "the split holds the task off dispatch, not paused");
    assert!(t.data.repair_pending);
    assert!(req.reason.contains("smaller pieces"));
    assert_eq!(req.kind, PlanKind::Split { target: id.clone() });
    // A task in the merge gate still cannot be split.
    kit.ctx.store.set_task_state(&id, TaskState::Gate, None).await.unwrap();
    let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "again"})).await;
    assert!(r.is_error && r.content.contains("merge gate"), "{}", r.content);
}

/// The machine itself gives the test of an outcome to the next writer.
#[tokio::test]
async fn a_task_that_writes_a_test_is_never_split_or_reissued() {
    let kit = Kit::new().await;
    let task = andaime_store::NewTask {
        key: "test".into(),
        cluster: "study".into(),
        title: "Write the test of A2".into(),
        kind: "research".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: andaime_store::TaskData { outcome: Some("A2".into()), ..Default::default() },
    };
    let id = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    let (overseer, _replans) = kit.overseer();
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    for tool in tools(&overseer, &kit.ctx.settings) {
        if ["split_task", "reissue_task"].contains(&tool.spec().name.as_str()) {
            let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "smaller"})).await;
            assert!(r.is_error && r.content.contains("writes the test of A2"), "{}", r.content);
        }
    }
    assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Ready);
}

/// A running task with open helper children cannot be split; once the helper closes, the
/// split request is accepted.
#[tokio::test]
async fn split_task_refuses_a_parent_with_open_helpers() {
    let kit = Kit::new().await;
    let id = kit.add_task("Parent").await;
    let child = kit
        .ctx
        .store
        .add_tasks(
            kit.ctx.run_id,
            vec![andaime_store::NewTask {
                key: String::new(),
                cluster: "core".into(),
                title: "Helper".into(),
                kind: "research".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: andaime_store::TaskData { parent: Some(id.clone()), spawn_depth: 1, ..Default::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "split_task").unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "smaller pieces"})).await;
    assert!(r.is_error && r.content.contains(&child) && r.content.contains("open helper tasks"), "{}", r.content);
    assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Ready, "nothing changed");
    kit.ctx.store.set_task_state(&child, TaskState::Merged, None).await.unwrap();
    let args = json!({"task": id, "instructions": "smaller pieces"});
    let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Ready);
    assert!(req.reason.contains("smaller pieces"));
}

/// The overseer took running tasks off agents that were getting on: 85 sessions a day ended
/// so, with their work lost.
#[tokio::test]
async fn a_task_whose_agent_makes_progress_is_neither_split_nor_reissued() {
    let kit = Kit::new().await;
    let id = kit.add_task("Big task").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    let data = store.task(&id).await.unwrap().unwrap().data;
    assert!(store.claim_task(&id, "builder-01", data).await.unwrap());
    store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    store.start_agent_session("builder-01", "task", Some(&id), "packet").await.unwrap();
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    for name in ["split_task", "reissue_task"] {
        let tool = tools.iter().find(|t| t.spec().name == name).unwrap();
        let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "do less"})).await;
        assert!(r.is_error && r.content.contains("builder-01 makes progress"), "{name}: {}", r.content);
        assert!(r.content.contains("`message_agent`"), "{name}: {}", r.content);
    }
    assert!(kit.control.calls().is_empty() && replans.try_recv().is_err());
    let t = store.task(&id).await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    assert!(!t.data.repair_pending);
}

#[tokio::test]
async fn the_third_reissue_of_a_task_is_refused() {
    let kit = Kit::new().await;
    let id = kit.add_task("Wrong packet").await;
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let args = json!({"task": id, "instructions": "mend it"});
    // One that was not queued does not count.
    for queued in [NEXT, Queued::Full, Queued::Joined] {
        let tool = by("reissue_task");
        tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, queued));
    }
    let r = by("reissue_task").call(&kit.ctx, &caller, "x", &args).await;
    assert!(r.is_error && r.content.contains("Retire it"), "{}", r.content);
    assert!(replans.try_recv().is_err(), "nothing was sent");
    let tool = by("split_task");
    let (r, _) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
    assert!(!r.is_error, "it may still be split: {}", r.content);
}

/// `reissue_task` queues a structured Reissue request (not a plain replan) and leaves a ready
/// task to the agents until its planner starts. Only a stuck running one is taken off its
/// agent and held at once, and let go again if the request cannot be sent.
#[tokio::test]
async fn reissue_task_queues_structured_reissue_without_pausing_and_releases_on_send_failure() {
    let kit = Kit::new().await;
    let id = kit.add_task("Stuck task").await;
    let (overseer, mut replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "reissue_task").unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let args = json!({"task": id, "instructions": "fix the packet"});
    let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
    assert!(!r.is_error, "{}", r.content);
    let t = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(t.state, TaskState::Ready, "a reissued ready task is not paused");
    assert!(!t.data.repair_pending, "nor held while its request waits");
    assert!(req.reason.contains("fix the packet"));
    assert_eq!(req.kind, PlanKind::Reissue { targets: vec![id.clone()] });
    // Drop the receiver: the request cannot be sent, so the hold of a stuck task is released.
    drop(replans);
    kit.add_agent("builder-01").await;
    assert!(kit.ctx.store.claim_task(&id, "builder-01", t.data).await.unwrap());
    kit.ctx.store.set_agent_hold("builder-01", AgentState::Paused, "watchdogs: stuck").await.unwrap();
    let r = tool.call(&kit.ctx, &caller, "y", &args).await;
    assert!(r.is_error && r.content.contains("plan master is not running"), "{}", r.content);
    assert_eq!(kit.control.calls(), ["release builder-01 T-001"]);
    let t = kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(t.state, TaskState::Ready);
    assert!(!t.data.repair_pending, "a failed queue attempt does not leave the task held");
}
