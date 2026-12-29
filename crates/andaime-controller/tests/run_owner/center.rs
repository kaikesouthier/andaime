//! The owner pauses the center or the whole run.

use crate::provider::{call, finish, text, write};
use crate::rig::{PATIENCE, Rig, until, until_store};
use crate::tools::{NoControl, Reader};
use andaime_agent::ToolHost;
use andaime_controller::run::RunEvent;
use andaime_controller::run::overseer::{AgentControl, OVERSEER, Overseer, run_overseer};
use andaime_controller::run::plan::{PLANNER, REPLAN_QUEUE, ReadTools, run_plan_master};
use andaime_core::ToolSpec;
use andaime_store::{AgentState, TaskState};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;

#[tokio::test]
async fn pausing_the_center_holds_the_control_sessions() {
    let rig = Rig::start().await;
    let ctx = rig.ctx.clone();
    rig.script.push("planner", call("p1", "read", json!({"path": "README.md"})));
    let reader = Arc::new(Reader::default());
    let read =
        ToolSpec { name: "read".into(), description: "Read a file.".into(), parameters: json!({"type": "object"}) };
    let tools = ReadTools { specs: vec![read], host: Arc::clone(&reader) as Arc<dyn ToolHost>, workspace: None };
    let (replan, requests) = mpsc::channel(REPLAN_QUEUE);
    let control: Arc<dyn AgentControl> = Arc::new(NoControl);
    let phases = vec!["discover".to_owned(), "build".to_owned()];
    let overseer = tokio::spawn(run_overseer(
        ctx.clone(),
        Overseer { control, replan: replan.clone(), phases, live: andaime_controller::run::LiveSessions::none() },
    ));
    // The run has no tasks: the plan master plans at once.
    let master =
        tokio::spawn(run_plan_master(ctx.clone(), tools, andaime_controller::run::LiveSessions::none(), requests));
    reader.reads.arrived().await;

    // The panel's center is the control agents' cluster.
    let mut events = ctx.events.subscribe();
    assert_eq!(rig.post("/api/clusters/center/pause", json!({"paused": true})).await, 200);
    for id in [PLANNER, OVERSEER] {
        let a = rig.agent(id).await;
        assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "The owner paused the cluster."));
    }

    // The plan master's turn ends with its read; then its session waits.
    reader.reads.let_one_through();
    until(&mut events, "the plan master to keep its read", || async {
        let a = rig.agent(PLANNER).await;
        let rows = ctx.store.agent_session(PLANNER, a.session).await.unwrap();
        rows.is_some_and(|r| r.messages.iter().any(|(_, m)| m.contains("A link shortener.")))
    })
    .await;
    // An escalation starts a review whose session waits too.
    ctx.emit(RunEvent::Escalation { agent: "builder-01".into(), reason: "stuck on the tests".into() });
    until(&mut events, "the overseer's review to begin", || async { rig.agent(OVERSEER).await.session == 1 }).await;
    assert_eq!(rig.script.seen("planner").len(), 1, "no plan turn while the center is paused");
    assert!(rig.script.seen("overseer").is_empty(), "no review turn while the center is paused");
    assert_eq!(rig.agent(PLANNER).await.state, AgentState::Paused);

    // Resumed, both carry on: the plan from its journal, the review from its start.
    rig.script.push("planner", call("p2", "finish", json!({"summary": "nothing to add"})));
    rig.script.push("overseer", call("o1", "finish_review", json!({"summary": "all well"})));
    assert_eq!(rig.post("/api/clusters/center/pause", json!({"paused": false})).await, 200);
    rig.script.asked("overseer", 1).await;
    rig.script.asked("planner", 2).await;
    let plan = rig.script.seen("planner");
    assert!(plan[1].messages.iter().any(|m| text(m).contains("A link shortener.")), "the read's result is kept");
    until(&mut events, "the plan to finish", || async {
        let a = rig.agent(PLANNER).await;
        ctx.store.agent_session(PLANNER, a.session).await.unwrap().is_some_and(|r| r.ended == "finished")
    })
    .await;

    drop(replan);
    let shutdown = ctx.shutdown.clone();
    rig.stop().await;
    assert!(shutdown.is_cancelled());
    tokio::time::timeout(PATIENCE, master).await.unwrap().unwrap();
    tokio::time::timeout(PATIENCE, overseer).await.unwrap().unwrap();
}

#[tokio::test]
async fn pausing_the_run_holds_a_running_session_before_its_next_model_call() {
    let rig = Rig::start().await;
    rig.script.push("builder", write("c1"));
    rig.script.push("builder", finish("c2"));
    let task = rig.add_task().await;
    assert_eq!(rig.dispatch().await, ["builder-01"]);
    assert_eq!(rig.link.writes.arrived().await, "builder-01.1.1.0");

    // Pause the run while the write is in flight.
    assert_eq!(rig.post("/api/run/pause", json!({"paused": true})).await, 200);
    rig.link.writes.let_one_through();
    // The write's result is stored at the turn boundary; the session then holds before its
    // next model call.
    until_store("the write result to be stored", || async {
        rig.ctx
            .store
            .agent_session("builder-01", 1)
            .await
            .unwrap()
            .is_some_and(|s| s.messages.iter().any(|(_, m)| m.contains("write done")))
    })
    .await;
    assert_eq!(rig.script.seen("builder").len(), 1, "no model call while the run is paused");
    assert!(rig.supervisor.running().contains("builder-01"), "the session is held, not ended");
    assert_eq!(rig.task(&task).await.state, TaskState::Running);

    // Resuming the run lets the session carry on from its journal and finish.
    let mut events = rig.ctx.events.subscribe();
    assert_eq!(rig.post("/api/run/pause", json!({"paused": false})).await, 200);
    until(&mut events, "the task to reach the gate", || async { rig.task(&task).await.state == TaskState::Gate }).await;
    let seen = rig.script.seen("builder");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].messages.iter().filter(|m| text(m) == "write done").count(), 1, "the write's result is kept");
    rig.stop().await;
}

#[tokio::test]
async fn a_paused_run_holds_the_control_loops_and_unpausing_continues_them() {
    let rig = Rig::start().await;
    let ctx = rig.ctx.clone();
    assert_eq!(rig.post("/api/run/pause", json!({"paused": true})).await, 200);
    rig.script.push("planner", call("p1", "finish", json!({"summary": "nothing to add"})));
    rig.script.push("overseer", call("o1", "finish_review", json!({"summary": "all well"})));
    let reader = Arc::new(Reader::default());
    let tools = ReadTools { specs: vec![], host: Arc::clone(&reader) as Arc<dyn ToolHost>, workspace: None };
    let (replan, requests) = mpsc::channel(REPLAN_QUEUE);
    let control: Arc<dyn AgentControl> = Arc::new(NoControl);
    let phases = vec!["discover".to_owned(), "build".to_owned()];
    let overseer = tokio::spawn(run_overseer(
        ctx.clone(),
        Overseer { control, replan: replan.clone(), phases, live: andaime_controller::run::LiveSessions::none() },
    ));
    // The run has no tasks, so the plan master would plan at once; the run is paused.
    let master =
        tokio::spawn(run_plan_master(ctx.clone(), tools, andaime_controller::run::LiveSessions::none(), requests));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(rig.script.seen("planner").is_empty(), "the plan master called no model while paused");
    ctx.emit(RunEvent::Escalation { agent: "builder-01".into(), reason: "stuck on the tests".into() });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(rig.script.seen("overseer").is_empty(), "the overseer called no model while paused");
    assert_eq!(rig.agent(PLANNER).await.state, AgentState::Idle, "no plan session started while paused");

    // Unpaused, both run and finish normally.
    assert_eq!(rig.post("/api/run/pause", json!({"paused": false})).await, 200);
    rig.script.asked("planner", 1).await;
    rig.script.asked("overseer", 1).await;
    // Both sessions record their end in the store; no event may follow the last one.
    until_store("the plan and the review to finish", || async {
        let ended = async |agent: &str| {
            let Some(a) = ctx.store.agent(agent).await.unwrap() else { return false };
            a.session > 0
                && ctx.store.agent_session(agent, a.session).await.unwrap().is_some_and(|r| r.ended == "finished")
        };
        ended(PLANNER).await && ended(OVERSEER).await
    })
    .await;
    drop(replan);
    let shutdown = ctx.shutdown.clone();
    rig.stop().await;
    assert!(shutdown.is_cancelled());
    tokio::time::timeout(PATIENCE, master).await.unwrap().unwrap();
    tokio::time::timeout(PATIENCE, overseer).await.unwrap().unwrap();
}
