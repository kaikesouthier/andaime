//! A cluster that is short of agents gets more of them.

use crate::rig::{
    FakeLink, Script, TestModels, add_task, add_task_kind, autoscale, autoscale_fast, caps, cluster, ctx_on, healthy,
    pool_events, sandbox_plan, settings_pool, until, up_reason,
};
use andaime_agent::Role;
use andaime_controller::run::Models;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::pool::PoolBalancer;
use andaime_controller::run::scale::PoolSettings;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_proto::{EgressProfile, Network};
use andaime_store::{AgentOrigin, AgentState, Store, TaskState};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test]
async fn autoscaling_creates_extra_agents_places_them_and_dispatches_shortage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(3);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01"]);
    supervisor.place().await.unwrap();
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-1"));
    let t1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let t2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let t3 = add_task(&ctx, "build", "Build C", &["src/c/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap();
    let scale = first.scale.as_ref().expect("a scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!((scale.created[0].agent.as_str(), scale.created[0].cluster.as_str()), ("builder-02", "build"));
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    let extra = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((extra.origin, extra.state), (AgentOrigin::Extra, AgentState::Idle));
    assert!(extra.worker_id.is_some(), "created extra is placed on a worker");
    let events = pool_events(&store).await;
    assert!(
        events.iter().any(|(title, _)| title.starts_with("Pool scaled up:") && title.contains("builder-02")),
        "{events:?}"
    );

    // Inside the scale cooldown no evaluation runs.
    let cooling = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert!(cooling.scale.is_none(), "{:?}", cooling.scale);

    // The next due pass creates the second extra, up to pool_max_extra_per_cluster.
    let second = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    let scale = second.scale.as_ref().expect("a second scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    let placed = store.agent("builder-03").await.unwrap().unwrap();
    assert_eq!(placed.origin, AgentOrigin::Extra);
    assert!(placed.worker_id.is_some(), "the second extra is placed on a worker");

    let all = store.agents(ctx.run_id).await.unwrap();
    assert_eq!(all.len(), 3, "configured floor + two extras");
    let snapshot = balancer.snapshot().await.unwrap();
    assert_eq!((snapshot.total_agents(), snapshot.active_agents(), snapshot.configured_total()), (3, 3, 1));
    let base = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((base.origin, base.state), (AgentOrigin::Configured, AgentState::Idle));

    // All three tasks are dispatched (one per agent) and finish through the gate.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 3, "{given:?}");
    until(&mut events, || async {
        let tasks = store.tasks(ctx.run_id).await.unwrap();
        [&t1, &t2, &t3].iter().all(|id| tasks.iter().any(|t| &t.id == *id && t.state == TaskState::Gate))
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_needs_an_online_fitting_worker_with_headroom() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings =
        settings_pool(vec![cluster("build", Role::Builder, 1, "builders")], Some(sandbox_plan()), autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-plain", caps(true, false))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id, None, "no worker fits the sandbox");
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let before_events = pool_events(&store).await.len();
    let held = balancer.pass_at(t0).await.unwrap();
    let scale = held.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("no_worker_headroom"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 1);
    assert_eq!(pool_events(&store).await.len(), before_events);

    // A worker that can run the builders' allowlisted sandbox comes: the next due pass creates and places the extra.
    link.set(&[("w-plain", caps(true, false)), ("w-good", caps(true, true))]);
    let created = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    let scale = created.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-02");
    let extra = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((extra.origin, extra.worker_id.as_deref()), (AgentOrigin::Extra, Some("w-good")));

    // Its session carries the cluster's sandbox on the fitting worker.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        rows.iter().filter(|t| t.cluster == "build").all(|t| t.state == TaskState::Gate)
    })
    .await;
    let expected = ctx.settings.agent_sandbox("builder-02", "build").unwrap().unwrap();
    assert_eq!(expected.network, Network::Proxy);
    assert_eq!(expected.egress, Some(EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] }));
    let extra_execs: Vec<_> = link.execs().into_iter().filter(|(e, _)| e.requested_by == "builder-02").collect();
    assert!(!extra_execs.is_empty());
    for (exec, sandbox) in extra_execs {
        assert_eq!(exec.worker_id, "w-good");
        assert_eq!(sandbox, Some(expected.clone()), "{} ran without the builders' sandbox", exec.tool);
    }
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_skips_a_paused_run_and_a_cluster_paused_by_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(3, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    store.set_run_paused(ctx.run_id, true).await.unwrap();
    let paused = balancer.pass_at(t0).await.unwrap();
    assert!(paused.scale.is_none(), "a paused run neither scales up nor down: {:?}", paused.scale);
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 1);
    assert!(pool_events(&store).await.is_empty());

    store.set_run_paused(ctx.run_id, false).await.unwrap();
    let resumed = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(resumed.scale.unwrap().created.len(), 1, "unpausing evaluates at once");
    assert_eq!(store.agent("builder-02").await.unwrap().unwrap().origin, AgentOrigin::Extra);

    // The owner pauses the whole cluster: no scale-up while the hold stands.
    for id in ["builder-01", "builder-02"] {
        store.set_agent_hold(id, AgentState::Paused, "The owner paused the cluster.").await.unwrap();
    }
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    let held = balancer.pass_at(t0 + Duration::from_secs(31)).await.unwrap();
    let scale = held.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("cluster_paused"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 2);

    for id in ["builder-01", "builder-02"] {
        store.set_agent_hold(id, AgentState::Idle, "").await.unwrap();
    }
    let again = balancer.pass_at(t0 + Duration::from_secs(61)).await.unwrap();
    let scale = again.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forty_light_tasks_get_their_agents_at_once_and_only_those_that_were_added_go_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    models.set_capacity(Some(healthy(100)));
    let pool = PoolSettings { scale_down_after: Duration::from_secs(300), ..autoscale_fast(126, 126, 32) };
    let clusters = vec![
        cluster("build", Role::Builder, 1, "direct"),
        cluster("study", Role::Researcher, 1, "direct"),
        cluster("plan", Role::Researcher, 0, "direct"),
    ];
    let ctx =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings_pool(clusters, None, pool))
            .await;
    let workers: Vec<String> = (1..=12).map(|n| format!("w-{n}")).collect();
    let link = FakeLink::new(&workers.iter().map(|w| (w.as_str(), caps(true, true))).collect::<Vec<_>>());
    let link = link as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));

    // Agents of another project that wait for work are on every worker, and four of these the owner made.
    let other = store.current_run("other").await.unwrap().id;
    for worker in &workers {
        let id = store.create_owner_agent(other, "build", "builder", "builder").await.unwrap();
        store.set_agent_work(&id, None, Some(worker)).await.unwrap();
    }
    supervisor.ensure_agents().await.unwrap();
    for _ in 0..4 {
        store.create_owner_agent(ctx.run_id, "study", "researcher", "researcher").await.unwrap();
    }
    supervisor.place().await.unwrap();
    let mut tasks = Vec::new();
    for n in 0..40 {
        let file = format!("docs/research/{n}.md");
        tasks.push(add_task_kind(&ctx, "study", &format!("Find out {n}"), "research", &[&file]).await);
    }

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(5)).with_rebalance(false);
    let of = async |origin: AgentOrigin| {
        let agents = store.agents(ctx.run_id).await.unwrap();
        agents.into_iter().filter(|a| a.origin == origin && !a.is_retired()).collect::<Vec<_>>()
    };
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap().scale.unwrap();
    assert_eq!((first.created.len(), up_reason(&first, "study")), (32, Some("shortage")), "{first:?}");
    let second = balancer.pass_at(t0 + Duration::from_secs(5)).await.unwrap().scale.unwrap();
    assert_eq!(second.created.len(), 3, "one agent for each of the forty: {second:?}");
    let added = of(AgentOrigin::Extra).await;
    assert_eq!(added.len(), 35);
    assert!(added.iter().all(|a| a.worker_id.is_some()), "each has a worker");

    // The work is done. They stay for a quiet while, and then only they go.
    for id in &tasks {
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    let q0 = t0 + Duration::from_secs(60);
    for (after, stay) in [(0, 35), (299, 35), (300, 3), (305, 0), (900, 0)] {
        balancer.pass_at(q0 + Duration::from_secs(after)).await.unwrap();
        assert_eq!(of(AgentOrigin::Extra).await.len(), stay, "after {after} seconds");
    }
    assert_eq!((of(AgentOrigin::Owner).await.len(), of(AgentOrigin::Configured).await.len()), (4, 2));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}
