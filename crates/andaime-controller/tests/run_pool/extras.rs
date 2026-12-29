//! Agents that were added go again when nothing waits for them, and come back before new ones are made.

use crate::rig::{
    FakeLink, Script, TestModels, add_task, add_task_kind, autoscale, autoscale_fast, caps, cluster, ctx_on,
    down_reason, pool_events, settings_pool, until,
};
use andaime_agent::Role;
use andaime_controller::run::Models;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::pool::PoolBalancer;
use andaime_controller::run::scale::PoolSettings;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_store::{AgentOrigin, AgentState, POOL_RETIRED_REASON, Store, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test]
async fn autoscaling_hysteresis_retires_only_idle_extras_and_never_configured() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    // scale_every is zero so the fake-time test is not held by the wall-clock updated_at cooldown;
    // scale_down_after still enforces the 180 s quiet hysteresis.
    let pool =
        PoolSettings { scale_every: Duration::ZERO, scale_down_after: Duration::from_secs(180), ..autoscale(2, 2, 1) };
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, pool);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
        add_task(&ctx, "build", "Build C", &["src/c/**"]).await,
    ];

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let up1 = balancer.pass_at(t0).await.unwrap();
    assert_eq!(up1.scale.unwrap().created.len(), 1);
    let up2 = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(up2.scale.unwrap().created.len(), 1);
    assert!(store.agent("builder-02").await.unwrap().unwrap().worker_id.is_some());
    assert!(store.agent("builder-03").await.unwrap().unwrap().worker_id.is_some());

    for id in &tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    // One extra is held by the owner: it is not idle and never retires.
    store.set_agent_hold("builder-03", AgentState::Paused, "The owner paused the agent.").await.unwrap();

    let q0 = t0 + Duration::from_secs(60);
    let start = balancer.pass_at(q0).await.unwrap();
    let scale = start.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.retired.is_empty(), "{scale:?}");
    assert_eq!(down_reason(scale, "build"), Some("quiet_hysteresis"));

    let early = balancer.pass_at(q0 + Duration::from_secs(30)).await.unwrap();
    let scale = early.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.retired.is_empty(), "{scale:?}");
    assert_eq!(down_reason(scale, "build"), Some("quiet_hysteresis"));

    let old_worker = store.agent("builder-02").await.unwrap().unwrap().worker_id.expect("placed before retirement");
    let due = balancer.pass_at(q0 + Duration::from_secs(180)).await.unwrap();
    let scale = due.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.retired.len(), 1, "{scale:?}");
    assert_eq!((scale.retired[0].agent.as_str(), scale.retired[0].cluster.as_str()), ("builder-02", "build"));
    let retired = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (retired.state, retired.paused_reason.as_str(), retired.worker_id.as_deref(), retired.origin),
        (AgentState::Stopped, POOL_RETIRED_REASON, None, AgentOrigin::Extra)
    );
    assert!(
        link.removed().contains(&(old_worker.clone(), "builder-02".to_owned())),
        "old sandbox ({old_worker}) removed: {:?}",
        link.removed()
    );
    let base = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((base.origin, base.state), (AgentOrigin::Configured, AgentState::Idle));
    assert!(base.worker_id.is_some());
    let held = store.agent("builder-03").await.unwrap().unwrap();
    assert_eq!(held.state, AgentState::Paused);
    assert!(held.worker_id.is_some());

    let events = pool_events(&store).await;
    assert!(
        events.iter().any(|(title, detail)| {
            title.starts_with("Pool scaled down:") && detail.contains("builder-02") && detail.contains("headroom")
        }),
        "{events:?}"
    );

    // No held extra retires while it stays paused.
    let still_held = balancer.pass_at(q0 + Duration::from_secs(210)).await.unwrap();
    assert!(still_held.scale.unwrap().retired.is_empty());

    // Once resumed idle, the remaining extra retires after a full quiet period on a due pass.
    store.set_agent_hold("builder-03", AgentState::Idle, "").await.unwrap();
    let resumed = balancer.pass_at(q0 + Duration::from_secs(240)).await.unwrap();
    assert!(resumed.scale.unwrap().retired.is_empty(), "the quiet clock restarted when the held extra resumed");
    let last = balancer.pass_at(q0 + Duration::from_secs(420)).await.unwrap();
    let scale = last.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.retired.len(), 1, "{scale:?}");
    assert_eq!(scale.retired[0].agent, "builder-03");
    assert!(store.agent("builder-03").await.unwrap().unwrap().is_retired());
    let snapshot = balancer.snapshot().await.unwrap();
    assert_eq!(snapshot.active_agents(), snapshot.configured_total());
    assert_eq!((snapshot.active_agents(), snapshot.configured_total(), snapshot.retired_extras), (1, 1, 2));
    let none = balancer.pass_at(q0 + Duration::from_secs(450)).await.unwrap();
    assert!(none.scale.unwrap().retired.is_empty());
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "rows are never deleted");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_reactivates_a_retired_extra_before_creating_a_new_row() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("build", Role::Builder, 1, "direct"), cluster("research", Role::Researcher, 1, "direct")],
        None,
        autoscale_fast(4, 4, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
        ("w-5", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let build_tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
    ];
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let t0 = Instant::now();
    let up = balancer.pass_at(t0).await.unwrap();
    assert_eq!(up.scale.unwrap().created.len(), 1);
    store.set_agent_data("builder-02", "workspaces", &json!({"T-001": "/w/agents/builder-02/T-001"})).await.unwrap();
    for id in &build_tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    let down = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(down.scale.unwrap().retired.len(), 1, "builder-02 retires");
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired());

    // New work arrives much later: the retired extra is re-activated before any new row is created.
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    add_task(&ctx, "build", "Build D", &["src/d/**"]).await;
    let rows_before = store.agents(ctx.run_id).await.unwrap().len();
    let up = balancer.pass_at(t0 + Duration::from_secs(3600)).await.unwrap();
    let scale = up.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.reactivated.len(), 1, "{scale:?}");
    assert_eq!((scale.reactivated[0].agent.as_str(), scale.reactivated[0].cluster.as_str()), ("builder-02", "build"));
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), rows_before, "no new row");
    let revived = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (revived.origin, revived.state, revived.cluster.as_str()),
        (AgentOrigin::Extra, AgentState::Idle, "build")
    );
    assert!(revived.worker_id.is_some(), "placed after re-activation");
    assert!(revived.data.get("workspaces").is_none(), "stale checkouts cleared");
    let events = pool_events(&store).await;
    assert!(
        events
            .iter()
            .any(|(title, detail)| title.starts_with("Pool scaled up:") && detail.contains("re-activated builder-02")),
        "{events:?}"
    );

    // A demand for research creates a new research id, skipping ids held by this and another run.
    let other_run = store.current_run("other").await.unwrap().id;
    let other = store.create_owner_agent(other_run, "research", "researcher", "research").await.unwrap();
    assert_eq!(other, "research-02");
    add_task_kind(&ctx, "research", "Research A", "research", &[]).await;
    add_task_kind(&ctx, "research", "Research B", "research", &[]).await;
    let research = balancer.pass_at(t0 + Duration::from_secs(3660)).await.unwrap();
    let scale = research.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!((scale.created[0].agent.as_str(), scale.created[0].cluster.as_str()), ("research-03", "research"));
    let created = store.agent("research-03").await.unwrap().unwrap();
    assert_eq!((created.origin, created.run_id), (AgentOrigin::Extra, ctx.run_id));
    let untouched = store.agent("research-02").await.unwrap().unwrap();
    assert_eq!((untouched.origin, untouched.run_id), (AgentOrigin::Owner, other_run));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_reactivates_a_retired_extra_across_clusters_with_the_target_role() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("build", Role::Builder, 1, "direct"), cluster("research", Role::Researcher, 1, "direct")],
        None,
        autoscale_fast(3, 3, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let build_tasks = [
        add_task(&ctx, "build", "Build A", &["src/a/**"]).await,
        add_task(&ctx, "build", "Build B", &["src/b/**"]).await,
    ];
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let t0 = Instant::now();
    let up = balancer.pass_at(t0).await.unwrap();
    assert_eq!(up.scale.unwrap().created.len(), 1);
    store.set_agent_data("builder-02", "workspaces", &json!({"T-001": "/w/agents/builder-02/T-001"})).await.unwrap();
    for id in &build_tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    let down = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(down.scale.unwrap().retired.len(), 1);
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired());

    // Research work arrives: the retired builder extra is re-homed with the researcher role.
    let r1 = add_task_kind(&ctx, "research", "Research A", "research", &[]).await;
    let r2 = add_task_kind(&ctx, "research", "Research B", "research", &[]).await;
    let up = balancer.pass_at(t0 + Duration::from_secs(2)).await.unwrap();
    let scale = up.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.reactivated.len(), 1, "{scale:?}");
    assert_eq!(
        (scale.reactivated[0].agent.as_str(), scale.reactivated[0].cluster.as_str()),
        ("builder-02", "research")
    );
    assert!(scale.created.is_empty(), "{scale:?}");
    let revived = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (revived.origin, revived.state, revived.cluster.as_str(), revived.role.as_str()),
        (AgentOrigin::Extra, AgentState::Idle, "research", "researcher")
    );
    assert!(revived.worker_id.is_some(), "placed on a worker");
    assert!(revived.data.get("workspaces").is_none(), "workspaces cleared on re-homing");

    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    assert!(given.iter().any(|p| p.agent == "builder-02"), "{given:?}");
    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        [&r1, &r2].iter().all(|id| rows.iter().any(|t| &t.id == *id && t.state == TaskState::Merged))
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

/// The owner lowers a cluster's number: the agents beyond it get no new work. An idle one retires
/// at the start, one with a task in the gate once the task is through. Raised again, they are back.
#[tokio::test]
async fn agents_beyond_a_lowered_number_finish_what_they_hold_and_retire() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let with = async |agents: u32| {
        let settings =
            settings_pool(vec![cluster("build", Role::Builder, agents, "direct")], None, PoolSettings::default());
        let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        (ctx, supervisor)
    };
    let row = async |id: &str| store.agent(id).await.unwrap().unwrap();

    let (ctx, _) = with(3).await;
    let task = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    store.set_task_state(&task, TaskState::Gate, Some(Some("builder-03"))).await.unwrap();

    let (ctx, supervisor) = with(1).await;
    assert_eq!(row("builder-01").await.origin, AgentOrigin::Configured);
    assert!(row("builder-02").await.is_retired(), "idle: it goes at once");
    assert_eq!(link.removed(), [("w-1".to_owned(), "builder-02".to_owned())]);
    let holder = row("builder-03").await;
    assert_eq!(
        (holder.origin, holder.state),
        (AgentOrigin::Extra, AgentState::Idle),
        "the gate may send its task back"
    );

    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    dispatcher.pass().await.unwrap();
    assert!(!row("builder-03").await.is_retired());
    store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
    dispatcher.pass().await.unwrap();
    assert!(row("builder-03").await.is_retired(), "its task is through");

    with(3).await;
    for id in ["builder-02", "builder-03"] {
        let back = row(id).await;
        assert_eq!((back.origin, back.state), (AgentOrigin::Configured, AgentState::Idle), "{id}");
        assert!(back.worker_id.is_some(), "{id} has a worker again");
    }
}
