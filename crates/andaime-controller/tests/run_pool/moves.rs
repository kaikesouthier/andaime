//! Idle agents move from a cluster without work to one with work.

use crate::rig::{
    FakeLink, Script, TestModels, add_task, add_task_kind, autoscale, caps, cluster, cluster_of, ctx_on, pool_events,
    sandbox_plan, settings, settings_pool, until,
};
use andaime_agent::Role;
use andaime_controller::run::Models;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::pool::{POOL_EVENT_KIND, PoolBalancer};
use andaime_controller::run::scale::PoolSettings;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_proto::{EgressProfile, Network};
use andaime_store::{AgentState, Level, Store, TaskState};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test]
async fn rebalancing_moves_idle_agents_the_total_stays_fixed_and_the_new_cluster_gets_its_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    let ids = supervisor.ensure_agents().await.unwrap();
    assert_eq!(ids.len(), 3, "the configured total");
    supervisor.place().await.unwrap();
    let t1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let t2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let outcome = balancer.pass().await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "one idle researcher moves to build: {:?}", outcome.moves);
    let moved = &outcome.moves[0];
    assert_eq!((moved.from.as_str(), moved.to.as_str()), ("research", "build"));
    assert_eq!(cluster_of(&store, &moved.agent).await, ("build".to_owned(), "builder".to_owned()));
    assert_eq!(cluster_of(&store, "research-02").await.0, "research");
    let all = store.agents(ctx.run_id).await.unwrap();
    assert_eq!(all.len(), 3, "no extra agents were created");
    assert_eq!(outcome.snapshot.total_agents(), 3);
    let events = store.recent_events(20).await.unwrap();
    let pool_event = events.iter().find(|e| e.kind == POOL_EVENT_KIND).expect("a pool event");
    assert_eq!(pool_event.level, Level::Info);
    assert!(pool_event.title.starts_with("Pool rebalanced:"), "{}", pool_event.title);
    assert!(pool_event.detail.contains(&moved.agent), "{}", pool_event.detail);

    // Both build tasks are dispatched, one to the builder and one to the moved researcher.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "both build tasks got agents: {given:?}");
    let given_agents: Vec<&str> = given.iter().map(|p| p.agent.as_str()).collect();
    assert!(given_agents.contains(&"builder-01") && given_agents.contains(&moved.agent.as_str()), "{given_agents:?}");
    until(&mut events, || async {
        let a = store.task(&t1).await.unwrap().unwrap().state == TaskState::Gate;
        let b = store.task(&t2).await.unwrap().unwrap().state == TaskState::Gate;
        a && b
    })
    .await;
    assert_eq!(store.task(&t1).await.unwrap().unwrap().data.actual_files, ["src/a/a.py"]);
    assert_eq!(store.task(&t2).await.unwrap().unwrap().data.actual_files, ["src/b/b.py"]);
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

/// Seen live: all researchers had gone to build, whoever was through there got the next task of that cluster at once,
/// and the mend of a test waited for a researcher.
#[tokio::test]
async fn work_in_a_cluster_that_has_nobody_gets_one_of_those_who_are_through() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(4);
    let models = TestModels::with(&script);
    let clusters =
        vec![cluster("research", Role::Researcher, 1, "direct"), cluster("build", Role::Builder, 1, "direct")];
    let pool = PoolSettings { moves: true, ..PoolSettings::default() };
    let ctx =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings_pool(clusters, None, pool))
            .await;
    let link_dyn = FakeLink::new(&[("w-1", caps(true, true))]) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    assert!(store.reassign_idle_agent("research-01", "build", "builder").await.unwrap());
    store.set_agent_hold("builder-01", AgentState::Paused, "away").await.unwrap();
    for (title, files) in [("Build A", "src/a/**"), ("Build B", "src/b/**")] {
        add_task(&ctx, "build", title, &[files]).await;
    }
    let study = add_task_kind(&ctx, "research", "Look it up", "research", &["docs/**"]).await;
    let dispatcher = Dispatcher::new(ctx.clone(), link_dyn, supervisor.clone());
    assert_eq!(dispatcher.pass().await.unwrap()[0].task, "T-001", "what is older goes first");
    assert_eq!(cluster_of(&store, "research-01").await.0, "build");
    supervisor.stop_all().await;

    // It is through, and the work of the empty cluster has become the most important.
    let agents = || async { store.agent("research-01").await.unwrap().unwrap() };
    store.release_task("T-001", "research-01").await.unwrap();
    store.set_agent_work("research-01", None, None).await.unwrap();
    store.set_agent_activity("research-01", AgentState::Idle, "").await.unwrap();
    store.set_task_priority(&study, "path").await.unwrap();
    assert!(dispatcher.pass().await.unwrap().is_empty(), "it goes over first");
    assert_eq!((agents().await.cluster.as_str(), agents().await.role.as_str()), ("research", "researcher"));
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(
        given.iter().map(|p| (p.task.as_str(), p.agent.as_str())).collect::<Vec<_>>(),
        [(study.as_str(), "research-01")]
    );
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn rebalancing_never_moves_paused_stopped_or_task_pinned_agents() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let settings = settings(
        vec![cluster("research", Role::Researcher, 3, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::new(TestModels::default()), settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    store.set_agent_hold("research-01", AgentState::Paused, "owner").await.unwrap();
    store.set_agent_work("research-02", Some("T-pinned"), Some("w-1")).await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let outcome = balancer.pass().await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "only research-03 is free to move: {:?}", outcome.moves);
    assert_eq!(outcome.moves[0].agent, "research-03");
    assert_eq!(outcome.moves[0].to, "build");
    assert_eq!(cluster_of(&store, "research-01").await.0, "research");
    assert_eq!(store.agent("research-01").await.unwrap().unwrap().state, AgentState::Paused);
    let pinned = store.agent("research-02").await.unwrap().unwrap();
    assert_eq!((pinned.cluster.as_str(), pinned.task_id.as_deref()), ("research", Some("T-pinned")));
    assert_eq!(cluster_of(&store, "research-03").await.0, "build");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 4, "total unchanged");

    // More build work arrives, but no research agent is free: no further moves.
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    let again = balancer.pass_at(Instant::now() + Duration::from_secs(60)).await.unwrap();
    assert!(again.moves.is_empty(), "{:?}", again.moves);
}

#[tokio::test]
async fn rebalancing_respects_worker_sandbox_capability_and_places_the_next_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings(
        vec![cluster("research", Role::Researcher, 1, "research"), cluster("build", Role::Builder, 1, "builders")],
        Some(sandbox_plan()),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-plain", caps(true, false))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    // w-plain has no egress proxy, so it cannot run the builders' allowlisted sandbox: no move.
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let none = balancer.pass().await.unwrap();
    assert!(none.moves.is_empty(), "no worker can take the target cluster's sandbox: {:?}", none.moves);
    assert_eq!(store.agent("research-01").await.unwrap().unwrap().cluster, "research");

    // A worker that can run the builders' sandbox comes: the researcher moves and is placed there.
    link.set(&[("w-plain", caps(true, false)), ("w-good", caps(true, true))]);
    supervisor.place().await.unwrap();
    let old_worker = store.agent("research-01").await.unwrap().unwrap().worker_id.expect("placed before the move");
    let outcome = balancer.pass_at(Instant::now() + Duration::from_secs(40)).await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "{:?}", outcome.moves);
    let a = store.agent("research-01").await.unwrap().unwrap();
    assert_eq!((a.cluster.as_str(), a.role.as_str(), a.worker_id.as_deref()), ("build", "builder", Some("w-good")));
    assert!(link.removed().contains(&(old_worker, "research-01".to_owned())), "{:?}", link.removed());

    // Its next session carries the target cluster's sandbox, on the fitting worker.
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        rows.iter().filter(|t| t.cluster == "build").all(|t| t.state == TaskState::Gate)
    })
    .await;
    let expected = ctx.settings.agent_sandbox("research-01", "build").unwrap().unwrap();
    assert_eq!(
        expected.network,
        Network::Proxy,
        "the target cluster's allowlist profile, not the researcher's offline one"
    );
    assert_eq!(expected.egress, Some(EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] }));
    let moved_execs: Vec<_> = link.execs().into_iter().filter(|(e, _)| e.requested_by == "research-01").collect();
    assert!(!moved_execs.is_empty());
    for (exec, sandbox) in moved_execs {
        assert_eq!(exec.worker_id, "w-good");
        assert_eq!(sandbox, Some(expected.clone()), "{} ran without the target cluster's sandbox", exec.tool);
    }
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn rebalancing_cools_down_so_work_does_not_thrash_the_pool() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let settings = settings(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::new(TestModels::default()), settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), Vec::new());
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let b1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let b2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let first = balancer.pass_at(t0).await.unwrap();
    assert_eq!(first.moves.len(), 1, "{:?}", first.moves);
    assert_eq!(first.moves[0].to, "build");

    // Work flips: build has no ready tasks now, research has two. Inside the cooldown nothing moves.
    store.set_task_state(&b1, TaskState::Paused, None).await.unwrap();
    store.set_task_state(&b2, TaskState::Paused, None).await.unwrap();
    add_task(&ctx, "research", "Research A", &[]).await;
    add_task(&ctx, "research", "Research B", &[]).await;
    let cooling = balancer.pass_at(t0 + Duration::from_secs(5)).await.unwrap();
    assert!(cooling.moves.is_empty(), "inside the cooldown no agent moves back: {:?}", cooling.moves);
    assert_eq!(store.agents(ctx.run_id).await.unwrap().iter().filter(|a| a.cluster == "build").count(), 2);

    // After the cooldown the excess capacity moves back, still within the same total.
    let after = balancer.pass_at(t0 + Duration::from_secs(31)).await.unwrap();
    assert_eq!(after.moves.len(), 1, "{:?}", after.moves);
    assert_eq!(after.moves[0].to, "research");
    let moved = store.agent(&after.moves[0].agent).await.unwrap().unwrap();
    assert_eq!((moved.cluster.as_str(), moved.role.as_str()), ("research", "researcher"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "total stays the configured budget");
}

#[tokio::test]
async fn rebalancing_moves_before_scaling_and_scales_only_the_residual() {
    // Three build tasks: one move (the only free researcher) plus one created extra.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
        autoscale(2, 2, 1),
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
    store.set_agent_hold("research-02", AgentState::Paused, "owner").await.unwrap();
    for (title, files) in [("A", "src/a/**"), ("B", "src/b/**"), ("C", "src/c/**")] {
        add_task(&ctx, "build", &format!("Build {title}"), &[files]).await;
    }
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(60));
    let t0 = Instant::now();
    let outcome = balancer.pass_at(t0).await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "{:?}", outcome.moves);
    assert_eq!((outcome.moves[0].agent.as_str(), outcome.moves[0].to.as_str()), ("research-01", "build"));
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "the residual shortage gets one extra: {scale:?}");
    assert_eq!(scale.created[0].agent, "builder-02");
    let events = pool_events(&store).await;
    assert!(events.iter().any(|(title, _)| title.starts_with("Pool rebalanced:")), "{events:?}");
    assert!(events.iter().any(|(title, _)| title.starts_with("Pool scaled up:")), "{events:?}");

    // Two more build tasks: still inside the move cooldown no move happens, but scaling evaluates.
    add_task(&ctx, "build", "Build D", &["src/d/**"]).await;
    add_task(&ctx, "build", "Build E", &["src/e/**"]).await;
    let cooling = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    assert!(cooling.moves.is_empty(), "inside rebalance_every_secs no move: {:?}", cooling.moves);
    let scale = cooling.scale.as_ref().expect("scale still evaluates on pool_scale_every_secs");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;

    // Two build tasks: one move and no extra.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("research", Role::Researcher, 2, "direct"), cluster("build", Role::Builder, 1, "direct")],
        None,
        autoscale(2, 2, 1),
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
    store.set_agent_hold("research-02", AgentState::Paused, "owner").await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(60));
    let outcome = balancer.pass_at(Instant::now()).await.unwrap();
    assert_eq!(outcome.moves.len(), 1, "{:?}", outcome.moves);
    let scale = outcome.scale.as_ref().expect("a scale evaluation");
    assert!(scale.created.is_empty(), "the move covers both tasks: {scale:?}");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "no extra row created");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}
