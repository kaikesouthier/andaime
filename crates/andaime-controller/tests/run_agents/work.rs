//! An agent does its task, and what its tools refuse it.

use crate::rig::{FakeLink, Script, TestModels, add_task, ask, call, ctx_on, finish, first_text, until};
use andaime_agent::{PathRules, Role};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{AgentHost, Place, WorkerLink};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Caller, Models, RunEvent};
use andaime_core::UsageRole;
use andaime_store::{AgentState, NewNote, Store, TaskState};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn an_agent_writes_finishes_and_its_task_reaches_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![
        call("c1", "write", json!({"path": "src/links.py", "content": "LINKS = {}\n"})),
        finish("c2"),
    ]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>).await;
    let link = FakeLink::new(&["w-ctl", "w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01"]);
    store
        .add_note(NewNote {
            run_id: ctx.run_id,
            agent_id: "research-01".into(),
            task_id: None,
            title: "Links storage".into(),
            body: "Keep links in src/links.json.".into(),
        })
        .await
        .unwrap();

    // The dispatcher places the agent, then wakes on the new plan.
    let mut events = ctx.events.subscribe();
    let running = tokio::spawn(Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone()).run());
    until(&mut events, || async {
        store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref() == Some("w-1")
    })
    .await;
    let task = add_task(&ctx).await;
    ctx.emit(RunEvent::Plan);

    until(&mut events, || async {
        let a = store.agent("builder-01").await.unwrap().unwrap();
        let t = store.task(&task).await.unwrap().unwrap();
        t.state == TaskState::Gate && a.task_id.is_none() && a.state == AgentState::Idle
    })
    .await;
    ctx.shutdown.cancel();
    running.await.unwrap();

    assert_eq!(
        link.ids(),
        ["builder-01.T-001.c1.checkout", "builder-01.T-001.c1.pwd", "builder-01.1.1.0", "builder-01.1.3.0.commit"],
        "checkout, the workspace's path, the write, the commit"
    );
    let execs = link.execs.lock().unwrap().clone();
    assert_eq!(execs[0].input["branch"], "task/T-001");
    assert_eq!(execs[0].input["dir"], "agents/builder-01/T-001");
    assert_eq!(execs[2].cwd.as_deref(), Some("agents/builder-01/T-001"));
    assert_eq!((execs[2].worker_id.as_str(), execs[2].tool.as_str()), ("w-1", "write"));
    assert_eq!(execs[3].input["action"], "commit");

    let seen = script.seen.lock().unwrap().clone();
    let packet = first_text(&seen[0]);
    assert!(packet.contains("Store short links") && packet.contains("Links storage"), "{packet}");
    assert!(packet.contains("/work/agents/builder-01/T-001"), "the workspace's absolute path: {packet}");
    assert!(seen[0].tools.iter().any(|t| t.name == "write") && seen[0].tools.iter().any(|t| t.name == "finish"));

    let t = store.task(&task).await.unwrap().unwrap();
    assert_eq!(t.owner.as_deref(), Some("builder-01"));
    assert_eq!(t.data.tests.map(|c| c.passed), Some(4));
    assert_eq!(t.data.base_sha, "c0ffee", "the checkout head is recorded as base_sha");
    let gate = store.gate_next(ctx.run_id).await.unwrap().unwrap();
    assert_eq!(gate.task_id, task);
    let rows = store.agent_session("builder-01", 1).await.unwrap().unwrap();
    assert_eq!(rows.ended, "finished");
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().turns, 2);
    let roles: Vec<UsageRole> = models.usage.lock().unwrap().iter().map(|(role, ..)| *role).collect();
    assert_eq!(roles, [UsageRole::Worker; 2], "usage goes to the models, as a worker's");
}

#[tokio::test]
async fn the_host_refuses_paths_outside_the_workspace_and_the_lease_without_an_exec() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store, Arc::new(TestModels::default())).await;
    let link = FakeLink::new(&["w-1"]);
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let host = |workspace: Option<&str>| {
        let rules = PathRules::new(workspace.map(str::to_owned), &["src/**".to_owned()]).unwrap();
        let place = Place::new("w-1", "builder-01", "T-001");
        AgentHost::new(ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, place, rules, caller.clone(), &[])
    };

    let ws = "/work/agents/builder-01/T-001";
    let known = host(Some(ws));
    let r = ask(&known, 0, "write", json!({"path": "/home/user/linkshort/src/a.py", "content": "x"})).await;
    assert!(r.is_error && r.content.contains(ws), "{}", r.content);
    let r = ask(&known, 1, "edit", json!({"path": "README.md", "old": "a", "new": "b"})).await;
    assert!(r.is_error && r.content.contains("lease"), "{}", r.content);
    let unknown = host(None);
    let r = ask(&unknown, 2, "read", json!({"path": "/etc/passwd"})).await;
    assert!(r.is_error && r.content.contains("agents/builder-01/T-001"), "{}", r.content);
    let r = ask(&unknown, 3, "list", json!({"path": "../builder-02"})).await;
    assert!(r.is_error, "{}", r.content);
    assert!(link.ids().is_empty(), "nothing was sent");

    let r = ask(&known, 4, "read", json!({"path": "src/a.py"})).await;
    assert_eq!((r.is_error, r.content.as_str()), (false, "read done"));
    let r = ask(&known, 5, "nope", json!({})).await;
    assert!(r.is_error);
    let execs = link.execs.lock().unwrap().clone();
    assert_eq!(execs.len(), 1);
    assert_eq!(
        (execs[0].id.as_deref(), execs[0].cwd.as_deref(), execs[0].requested_by.as_str()),
        (Some("builder-01.1.1.4"), Some("agents/builder-01/T-001"), "builder-01")
    );
}
