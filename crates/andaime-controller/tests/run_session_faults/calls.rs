//! What a session may write, and a call that was not run.

use crate::link::FakeLink;
use crate::rig::{Script, add_task, call, ctx_on, finish, models, settings, wait_for};
use andaime_agent::{HostCall, PathRules, Role, ToolHost};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::{AgentHost, HubLink, Place, WorkerLink};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Caller, RunSettings};
use andaime_store::{EnrollOutcome, Enrollment, NewToken, Store, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// When the worker never said where the checkout is (`pwd` failed, timed out or was
/// cancelled), the file lease still holds: a write outside it never reaches the worker.
#[tokio::test]
async fn the_lease_is_enforced_even_when_the_workspace_path_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let ctx = ctx_on(dir.path(), store, models(&Script::new(Vec::new())), settings(1, 50)).await;
    let link = FakeLink::new(&["w-1"]);
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let rules = PathRules::new(None, &["src/**".to_owned()]).unwrap();
    let place = Place::new("w-1", "builder-01", "T-001");
    let host = AgentHost::new(ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, place, rules, caller, &[]);

    let cancel = CancellationToken::new();
    let args = json!({"path": "README.md", "content": "owned"});
    let r =
        host.call(HostCall { exec_id: "builder-01.1.1.0".into(), name: "write", args: &args, cancel: &cancel }).await;
    assert!(
        r.is_error && link.ids().is_empty(),
        "a write outside the lease `src/**` reached the worker (result: {:?}, execs: {:?})",
        r.content,
        link.ids()
    );
}

/// What a task declares binds its agent's writes under a serial lease only. Under an optimistic
/// one `finish` takes the file and the gate settles overlaps, so refusing the write first left an
/// agent unable to do what its task needed.
#[tokio::test]
async fn a_write_beyond_the_declared_files_is_refused_only_under_a_serial_lease() {
    for (policy, reaches) in
        [(andaime_store::LeasePolicy::Legacy, false), (andaime_store::LeasePolicy::Optimistic, true)]
    {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let write = call("c1", "write", json!({"path": "README.md", "content": "How to run it"}));
        let script = Script::new(vec![write, finish("c2")]);
        let of_run = RunSettings { lease_policy: policy, ..settings(1, 50) };
        let ctx = ctx_on(dir.path(), store.clone(), models(&script), of_run).await;
        let link = FakeLink::new(&["w-1"]);
        let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        let task = add_task(&ctx).await;
        let mut data = store.task(&task).await.unwrap().unwrap().data;
        data.files = vec!["src/**".into()];
        data.lease_mode = andaime_store::LeaseMode::Optimistic;
        store.set_task_data(&task, &data).await.unwrap();
        let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
        assert_eq!(dispatcher.pass().await.unwrap().len(), 1);
        wait_for(&ctx, "the agent to finish", || async {
            store.task(&task).await.unwrap().unwrap().state == TaskState::Gate
        })
        .await;
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
        let wrote = link.execs.lock().unwrap().iter().any(|e| e.tool == "write");
        assert_eq!(wrote, reaches, "{policy:?}: {:?}", link.ids());
    }
}

/// A worker call that gets no answer in time is given up: one still queued for its offline
/// worker is withdrawn, so it never runs later, and the agent is told it did not run.
#[tokio::test(start_paused = true)]
async fn a_call_reported_as_not_run_does_not_run_later() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    // An enrolled worker that is offline right now.
    let new = NewToken { id: "t1", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(600) };
    store.create_token(new).await.unwrap();
    let req = Enrollment { token_id: "t1".into(), secret: "s".into(), name: "vm".into(), capabilities: json!({}) };
    let EnrollOutcome::Enrolled { worker_id, .. } =
        store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap()
    else {
        panic!("not enrolled")
    };
    let ctx = ctx_on(dir.path(), store.clone(), models(&Script::new(Vec::new())), settings(1, 50)).await;
    let link: Arc<dyn WorkerLink> = Arc::new(HubLink::new(Arc::clone(&ctx.hub)));
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
    let rules = PathRules::new(Some("/work/agents/builder-01/T-001".into()), &["src/**".to_owned()]).unwrap();
    let host = AgentHost::new(ctx.clone(), link, Place::new(&worker_id, "builder-01", "T-001"), rules, caller, &[]);

    let cancel = CancellationToken::new();
    let args = json!({"path": "src/links.py", "content": "OLD"});
    let r =
        host.call(HostCall { exec_id: "builder-01.1.1.0".into(), name: "write", args: &args, cancel: &cancel }).await;
    assert!(r.is_error && r.content.contains("did not run"), "{}", r.content);
    let row = store.exec("builder-01.1.1.0").await.unwrap().unwrap();
    assert!(
        !row.is_open(),
        "the agent was told the write did not run, yet it is still {:?} and goes to the worker when it reconnects",
        row.state
    );
}
