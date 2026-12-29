//! The pool: which planner takes which request, and what happens when one is held or breaks.

use super::request::request_key;
use super::session::PLAN_KIND;
use super::*;
use crate::run::journal::encode_packet;
use crate::run::testkit::{Kit, call_answer, text};
use crate::run::{Caller, LiveSessions, RunCtx, RunEvent, SpendState};
use andaime_agent::{Ended, HostCall, Priority, Role, system_prompt};
use andaime_core::UsageRole;
use andaime_store::{AgentState, LeasePolicy, NewAgent, TaskData, TaskState};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc;

const PATIENCE: Duration = Duration::from_secs(30);

pub(super) fn caller() -> Caller {
    Caller { agent: PLANNER.into(), session: 1, role: Role::Planner, task: None }
}

pub(super) fn task(key: &str, deps: &[&str]) -> Value {
    json!({
        "key": key, "title": format!("Task {key}"), "description": "Do it.", "kind": "build", "cluster": "core",
        "deps": deps, "done_test": "python3 -m unittest tests.test_a", "files": ["src/a.py"]
    })
}

/// Answers the read-only worker tools.
#[derive(Default)]
pub(super) struct Reader {
    calls: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl ToolHost for Reader {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        self.calls.lock().unwrap().push(format!("{} {}", call.name, call.args));
        HostResult::ok("# Demo\nA link shortener.")
    }
}

pub(super) fn read_tools(reader: Arc<Reader>) -> ReadTools {
    let spec =
        ToolSpec { name: "read".into(), description: "Read a file.".into(), parameters: json!({"type": "object"}) };
    ReadTools { specs: vec![spec], host: reader, workspace: Some("/work/demo/master-plan".into()) }
}

#[tokio::test]
async fn a_plan_reads_adds_tasks_fixes_a_refusal_and_finishes() {
    let kit = Kit::new().await;
    let reader = Arc::new(Reader::default());
    kit.script.push(call_answer(&[("c1", "read", json!({"path": "README.md"}))]));
    kit.script.push(call_answer(&[("c2", "add_tasks", json!({"tasks": [task("a", &["ghost"])]}))]));
    kit.script.push(call_answer(&[("c3", "add_tasks", json!({"tasks": [task("a", &[]), task("b", &["a"])]}))]));
    kit.script.push(call_answer(&[("c4", "finish", json!({"summary": "two tasks"}))]));
    let mut events = kit.ctx.events.subscribe();

    let ended = plan(&kit.ctx, &read_tools(Arc::clone(&reader)), "The run starts.").await.unwrap();
    assert_eq!(ended, Ended::Finished);
    assert_eq!(*reader.calls.lock().unwrap(), [r#"read {"path":"README.md"}"#]);
    let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    assert_eq!(tasks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Task a", "Task b"]);

    let seen = kit.script.seen();
    assert_eq!(seen.len(), 4);
    let packet = text(&seen[0].messages[0]);
    assert!(packet.contains("The run starts.") && packet.contains("A link shortener with tests."), "{packet}");
    assert!(packet.contains("- `core`: 2 agents, role Builder"), "{packet}");
    assert_eq!(seen[0].system, system_prompt(Role::Planner, None));
    let names: Vec<&str> = seen[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["read", "add_tasks", "amend_task", "retire_task", "narrow_lease", "release_lease", "finish"]);
    let refusal = text(seen[2].messages.last().unwrap());
    assert!(refusal.contains("Error: nothing was added") && refusal.contains("ghost"), "{refusal}");

    let mut got = Vec::new();
    while let Ok(e) = events.try_recv() {
        got.push(e);
    }
    assert!(got.contains(&RunEvent::Plan));
    let agent = kit.ctx.store.agent(PLANNER).await.unwrap().unwrap();
    assert_eq!(agent.state, AgentState::Idle);
    let rows = kit.ctx.store.agent_session(PLANNER, agent.session).await.unwrap().unwrap();
    assert_eq!(rows.ended, "finished");
    let roles: Vec<UsageRole> = kit.models.used.lock().unwrap().iter().map(|(role, ..)| *role).collect();
    assert_eq!(roles, [UsageRole::Plan; 4], "every request counts, as the plan master's");
}

#[tokio::test]
async fn masters_go_behind_the_workers_when_the_paid_provider_is_capped() {
    let kit = Kit::new().await;
    assert_eq!(control_priority(kit.ctx.models.as_ref()), Priority::Control);
    kit.models.set_spend(SpendState::Warn);
    assert_eq!(control_priority(kit.ctx.models.as_ref()), Priority::Control);
    kit.models.set_spend(SpendState::Capped);
    assert_eq!(control_priority(kit.ctx.models.as_ref()), Priority::Improve);
}

#[tokio::test]
async fn the_plan_master_plans_an_empty_run_then_on_request() {
    let kit = Kit::new().await;
    kit.script.push(call_answer(&[("c1", "add_tasks", json!({"tasks": [task("a", &[])]}))]));
    kit.script.push(call_answer(&[("c2", "finish", json!({"summary": "one"}))]));
    kit.script.push(call_answer(&[("c3", "finish", json!({"summary": "nothing to add"}))]));
    let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
    let master = tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
    assert!(kit.script.next_request().await.contains("The run starts"));
    kit.script.next_request().await;
    tx.send(PlanRequest::overseer("Split T-001 into two.").into()).await.unwrap();
    assert!(kit.script.next_request().await.contains("Split T-001 into two."));
    drop(tx);
    master.await.unwrap();
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
}

/// A read tool that holds every call until the test opens permits.
struct GatedReader {
    entered: mpsc::UnboundedSender<()>,
    entered_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<()>>,
    open: tokio::sync::Semaphore,
}

impl GatedReader {
    fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self { entered: tx, entered_rx: tokio::sync::Mutex::new(rx), open: tokio::sync::Semaphore::new(0) })
    }

    async fn entered(&self) {
        tokio::time::timeout(PATIENCE, async { self.entered_rx.lock().await.recv().await })
            .await
            .expect("a planner never called read")
            .expect("the read channel closed");
    }
}

#[async_trait]
impl ToolHost for GatedReader {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        let _ = self.entered.send(());
        let permit = tokio::select! {
            p = self.open.acquire() => p.ok(),
            () = call.cancel.cancelled() => None,
        };
        match permit {
            Some(permit) => {
                permit.forget();
                HostResult::ok("# Demo\nA link shortener.")
            }
            None => HostResult::error("cancelled"),
        }
    }
}

fn gated_tools(reader: Arc<GatedReader>) -> ReadTools {
    let spec =
        ToolSpec { name: "read".into(), description: "Read a file.".into(), parameters: json!({"type": "object"}) };
    ReadTools { specs: vec![spec], host: reader, workspace: Some("/work/demo/master-plan".into()) }
}

#[tokio::test]
async fn two_replan_requests_run_concurrently_on_two_different_planners() {
    let kit = Kit::new().await;
    let reader = GatedReader::new();
    // The initial plan, the first re-plan and the queued re-plan each start with a read that
    // waits at the gate.
    for id in ["i1", "r1", "r2"] {
        kit.script.push(call_answer(&[(id, "read", json!({"path": "README.md"}))]));
    }
    let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
    let master =
        tokio::spawn(run_plan_master(kit.ctx.clone(), gated_tools(Arc::clone(&reader)), LiveSessions::none(), rx));
    reader.entered().await;
    for (cluster, reason) in [("core", "Add tasks for the first request."), ("study", "And for the second.")] {
        let req = PlanRequest { cluster: Some(cluster.into()), ..PlanRequest::overseer(reason) };
        tx.send(req.into()).await.unwrap();
    }
    reader.entered().await;
    // The default planner pool is bounded to 2 concurrent sessions: the initial plan and one
    // re-plan run, the second request waits and no third planner row is created.
    for id in ["master-plan", "master-plan-2"] {
        let agent = kit.ctx.store.agent(id).await.unwrap().unwrap_or_else(|| panic!("{id} was not created"));
        assert!(agent.session >= 1, "{id} ran no session");
        let rows = kit.ctx.store.agent_session(id, agent.session).await.unwrap().unwrap();
        assert_eq!(rows.ended, "", "{id} should still be running");
    }
    assert!(kit.ctx.store.agent("master-plan-3").await.unwrap().is_none(), "the pool is bounded to two planners");
    for id in ["f1", "f2", "f3"] {
        kit.script.push(call_answer(&[(id, "finish", json!({"summary": "done"}))]));
    }
    // Let the initial plan's read finish; it ends and the queued re-plan starts on the freed
    // planner slot (master-plan), while master-plan-2 still holds the first re-plan.
    reader.open.add_permits(1);
    reader.entered().await;
    assert_eq!(kit.ctx.store.agent("master-plan-2").await.unwrap().unwrap().session, 1);
    reader.open.add_permits(2);
    tokio::time::timeout(PATIENCE, async {
        loop {
            let mut done = true;
            for id in ["master-plan", "master-plan-2"] {
                let agent = kit.ctx.store.agent(id).await.unwrap().unwrap();
                let rows = kit.ctx.store.agent_session(id, agent.session).await.unwrap().unwrap();
                if rows.ended != "finished" {
                    done = false;
                }
            }
            if done {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all plans finish");
    drop(tx);
    tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
}

/// A planner whose session panicked stayed busy until the controller was restarted.
#[tokio::test]
async fn a_session_that_panics_gives_back_its_planner_and_its_task() {
    let kit = Kit::new().await;
    let id = kit.add_task("Parse the config").await;
    let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
    let master = tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
    // The script has no answer: the session panics.
    tx.send(PlanRequest::reissue(&[&id], "mend it").into()).await.unwrap();
    kit.script.next_request().await;
    let store = &kit.ctx.store;
    tokio::time::timeout(PATIENCE, async {
        while !store.recent_events(20).await.unwrap().iter().any(|e| e.title == "The plan master could not run") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the broken session is recorded");
    let agent = store.agent(PLANNER).await.unwrap().unwrap();
    assert_eq!((agent.state, agent.session), (AgentState::Idle, 1));
    assert_eq!(store.agent_session(PLANNER, 1).await.unwrap().unwrap().ended, "failed");
    assert!(!store.task(&id).await.unwrap().unwrap().data.repair_pending, "the task goes on");

    kit.script.push(call_answer(&[("f", "finish", json!({"summary": "done"}))]));
    tx.send(PlanRequest::overseer("Add what is missing.").into()).await.unwrap();
    assert!(kit.script.next_request().await.contains("Add what is missing."));
    drop(tx);
    tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
    assert_eq!(store.agent(PLANNER).await.unwrap().unwrap().session, 2, "the same planner took the next plan");
}

#[tokio::test]
async fn a_task_is_held_only_while_a_planner_repairs_it() {
    let kit = Kit::new().await;
    let store = &kit.ctx.store;
    let (ready, taken, gone) = (kit.add_task("Ready").await, kit.add_task("Taken").await, kit.add_task("Gone").await);
    kit.add_agent("builder-01").await;
    let reader = GatedReader::new();
    kit.script.push(call_answer(&[("r", "read", json!({"path": "README.md"}))]));
    let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
    let master =
        tokio::spawn(run_plan_master(kit.ctx.clone(), gated_tools(Arc::clone(&reader)), LiveSessions::none(), rx));
    let held = async |id: &str| store.task(id).await.unwrap().unwrap().data.repair_pending;
    // An agent took the second task up while the request waited: it is let be.
    assert!(store.claim_task(&taken, "builder-01", TaskData::default()).await.unwrap());
    tx.send(PlanRequest::reissue(&[&ready, &taken], "mend them").into()).await.unwrap();
    reader.entered().await;
    assert!(held(&ready).await && !held(&taken).await);
    let packet = text(&kit.script.seen()[0].messages[0]);
    assert!(packet.contains(&format!("Reissue/repair {ready}.")), "{packet}");
    assert!(packet.contains(&format!("Leave these as they are, whatever is said of them above: {taken} is running")));
    kit.script.push(call_answer(&[("f", "finish", json!({"summary": "done"}))]));
    reader.open.add_permits(1);
    // Nothing is left to repair in this one: no session starts.
    store.set_task_state(&gone, TaskState::Merged, None).await.unwrap();
    tx.send(PlanRequest::split(&gone, "halve it").into()).await.unwrap();
    drop(tx);
    tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
    assert!(!held(&ready).await, "released with the end of the plan");
    assert_eq!(kit.script.requests(), 2);
    let t = store.task(&taken).await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    let events = store.recent_events(20).await.unwrap();
    assert_eq!(events.iter().filter(|e| e.title == "A repair was not needed any more").count(), 2);
}

#[tokio::test]
async fn an_owner_hold_on_the_base_planner_holds_the_whole_pool() {
    let kit = Kit::new().await;
    let agent = NewAgent {
        id: PLANNER.into(),
        run_id: kit.ctx.run_id,
        cluster: CONTROL_CLUSTER.into(),
        role: "planner".into(),
    };
    kit.ctx.store.upsert_agent(agent).await.unwrap();
    kit.ctx.store.set_agent_hold(PLANNER, AgentState::Paused, "The owner paused the cluster.").await.unwrap();
    let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
    let master = tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
    // An empty run would plan at once and a request would bring up an extra planner; neither
    // may bypass the hold on `master-plan`.
    tx.send(PlanRequest::overseer("Add tasks for a held pool.").into()).await.unwrap();
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(kit.script.requests(), 0, "no model call while the base planner is held");
    assert!(kit.ctx.store.agent("master-plan-2").await.unwrap().is_none(), "no extra planner bypasses the hold");
    assert_eq!(kit.ctx.store.agent(PLANNER).await.unwrap().unwrap().session, 0, "no plan session started");
    kit.ctx.shutdown.cancel();
    tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
}

#[tokio::test]
async fn a_stopped_plan_resumes_once_the_owner_lets_it_go_on() {
    let kit = Kit::new().await;
    let agent = NewAgent {
        id: PLANNER.into(),
        run_id: kit.ctx.run_id,
        cluster: CONTROL_CLUSTER.into(),
        role: "planner".into(),
    };
    kit.ctx.store.upsert_agent(agent).await.unwrap();
    let packet = encode_packet("The run starts: plan the whole goal.").unwrap();
    let session = kit.ctx.store.start_agent_session(PLANNER, PLAN_KIND, None, &packet).await.unwrap();
    // A shutdown cut the previous controller's plan short: the session ended `stopped`.
    kit.ctx.store.end_agent_session(PLANNER, session, "stopped").await.unwrap();
    kit.ctx.store.set_agent_hold(PLANNER, AgentState::Paused, "The owner paused the cluster.").await.unwrap();
    kit.script.push(call_answer(&[("c1", "finish", json!({"summary": "resumed"}))]));
    let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
    let master = tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(kit.script.requests(), 0, "no turn while the planner is held");
    // The owner releases the hold: the stopped plan session resumes from its journal.
    kit.ctx.store.set_agent_hold(PLANNER, AgentState::Idle, "").await.unwrap();
    kit.ctx.emit(RunEvent::Agent { id: PLANNER.into() });
    let request = tokio::time::timeout(PATIENCE, kit.script.next_request()).await.expect("the resumed plan runs");
    assert!(request.contains("The run starts"), "{request}");
    tokio::time::timeout(PATIENCE, async {
        loop {
            let agent = kit.ctx.store.agent(PLANNER).await.unwrap().unwrap();
            let rows = kit.ctx.store.agent_session(PLANNER, agent.session).await.unwrap().unwrap();
            if rows.ended == "finished" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the resumed plan finishes");
    assert_eq!(
        kit.ctx.store.agent(PLANNER).await.unwrap().unwrap().session,
        session,
        "the stopped session itself resumed, not a new one"
    );
    drop(tx);
    tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
}

pub(super) fn research(key: &str, title: &str, description: &str) -> Value {
    json!({
        "key": key, "title": title, "description": description, "kind": "research", "cluster": "study"
    })
}

pub(super) fn with_policy(ctx: &RunCtx, policy: LeasePolicy) -> RunCtx {
    let mut settings = (*ctx.settings).clone();
    settings.lease_policy = policy;
    RunCtx { settings: Arc::new(settings), ..ctx.clone() }
}

pub(super) fn caller_of(agent: &str, session: u32) -> Caller {
    Caller { agent: agent.into(), session, role: Role::Planner, task: None }
}

pub(super) async fn with_request(kit: &Kit, agent: &str, session: u32, req: &PlanRequest) {
    kit.ctx.store.set_meta(&request_key(agent, session), &req.encode()).await.unwrap();
}

/// A task with a distinct done_test/files pair so batches do not trip the duplicate rule.
pub(super) fn distinct_task(key: &str, deps: &[&str]) -> Value {
    let mut t = task(key, deps);
    t["done_test"] = json!(format!("python3 -m unittest tests.test_{key}"));
    t["files"] = json!([format!("src/{key}.py")]);
    t
}
