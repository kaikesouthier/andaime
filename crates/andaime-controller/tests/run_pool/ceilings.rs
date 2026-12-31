//! What keeps a pool from growing: the providers, the workers and what other projects use of them.

use crate::rig::{
    FakeLink, Script, TestModels, add_task, autoscale, autoscale_fast, caps, cluster, ctx_on, healthy, pool_events,
    settings_pool, up_reason,
};
use andaime_agent::Role;
use andaime_controller::hub::Hub;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::pool::PoolBalancer;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Capacity, Models, SpendState};
use andaime_store::{GateState, Store};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test]
async fn autoscaling_respects_provider_cap_warn_and_queue_backpressure() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let t0 = Instant::now();
    let cases = [
        (Capacity { available: false, spend: SpendState::Capped, ..healthy(4) }, "provider_capped"),
        (Capacity { spend: SpendState::Warn, ..healthy(4) }, "provider_warn"),
        (Capacity { waiting: 4, ..healthy(4) }, "provider_queue"),
        (Capacity { longest_wait_ms: 60_001, ..healthy(4) }, "provider_queue"),
        (Capacity { available: false, ..healthy(4) }, "no_worker_model"),
    ];
    let before_events = pool_events(&store).await.len();
    for (i, (capacity, reason)) in cases.into_iter().enumerate() {
        models.set_capacity(Some(capacity));
        let at = t0 + Duration::from_secs((i as u64 + 1) * 30);
        let outcome = balancer.pass_at(at).await.unwrap();
        let scale = outcome.scale.as_ref().expect("a due scale evaluation");
        assert!(scale.created.is_empty(), "{reason}: {scale:?}");
        assert_eq!(up_reason(scale, "build"), Some(reason));
        assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 1, "{reason}: no row created");
        assert_eq!(pool_events(&store).await.len(), before_events, "{reason}: no event on a held pass");
    }
    // Healthy capacity: the next due pass creates the extra.
    models.set_capacity(Some(healthy(4)));
    let at = t0 + Duration::from_secs(6 * 30);
    let outcome = balancer.pass_at(at).await.unwrap();
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-02");
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_accounts_for_another_runs_worker_and_provider_load() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    // Another run's agent fills w-2's only worker slot.
    let other_run = store.current_run("other").await.unwrap().id;
    let other = store.create_owner_agent(other_run, "build", "builder", "builder").await.unwrap();
    assert_eq!(other, "builder-02");
    store.set_agent_work(&other, None, Some("w-2")).await.unwrap();
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    models.set_capacity(Some(healthy(100)));

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let t0 = Instant::now();
    let held = balancer.pass_at(t0).await.unwrap();
    let scale = held.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("no_worker_headroom"), "another run's agent occupies w-2");

    // Freeing w-2 lets the next due pass create the next global id, skipping the other run's builder-02.
    assert!(store.unplace_agent(&other).await.unwrap());
    let created = balancer.pass_at(t0 + Duration::from_secs(30)).await.unwrap();
    let scale = created.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03", "ids stay unique across runs");
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().run_id, ctx.run_id);

    // Another owner row in the other run brings all runs to the provider ceiling (2 streams x 2 agents).
    let second_other = store.create_owner_agent(other_run, "build", "builder", "builder").await.unwrap();
    assert_eq!(second_other, "builder-04");
    models.set_capacity(Some(healthy(2)));
    add_task(&ctx, "build", "Build C", &["src/c/**"]).await;
    let capped = balancer.pass_at(t0 + Duration::from_secs(60)).await.unwrap();
    let scale = capped.scale.as_ref().expect("a due scale evaluation");
    assert!(scale.created.is_empty(), "{scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("provider_streams"), "cross-run active agents reach the ceiling");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 2, "no row created past the provider ceiling");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn projects_growing_at_once_stay_under_one_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    // Two agents per stream: ten in all, of which the three projects have three from the start.
    models.set_capacity(Some(healthy(5)));
    let workers: Vec<String> = (1..=20).map(|n| format!("w-{n}")).collect();
    let link = FakeLink::new(&workers.iter().map(|w| (w.as_str(), caps(true, true))).collect::<Vec<_>>());
    let link = link as Arc<dyn WorkerLink>;
    let mut shared: Option<Arc<Hub>> = None;
    let mut pools = Vec::new();
    for project in ["one", "two", "three"] {
        let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale_fast(8, 8, 2));
        let mut ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        ctx.hub = Arc::clone(shared.get_or_insert_with(|| Arc::clone(&ctx.hub)));
        ctx.run_id = store.current_run(project).await.unwrap().id;
        ctx.names = andaime_controller::run::names::Names::new(format!("{project}_"));
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
        ctx.hub.attach_supervisor(supervisor.clone());
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        for n in 0..8 {
            add_task(&ctx, "build", &format!("Build {n}"), &[&format!("src/{n}/**")]).await;
        }
        let balancer =
            PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
        pools.push((ctx, supervisor, Arc::new(balancer)));
    }
    let runs: Vec<i64> = pools.iter().map(|(ctx, ..)| ctx.run_id).collect();
    for round in 0..4 {
        let passes: Vec<_> = pools
            .iter()
            .map(|(_, _, balancer)| {
                let balancer = Arc::clone(balancer);
                tokio::spawn(async move { balancer.pass().await.unwrap() })
            })
            .collect();
        for pass in passes {
            pass.await.unwrap();
        }
        let agents = store.active_worker_agents(&runs).await.unwrap();
        assert!(agents <= 10, "{agents} agents after round {round}");
    }
    assert_eq!(store.active_worker_agents(&runs).await.unwrap(), 10, "the whole room is used");
    for (ctx, supervisor, _) in pools {
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn projects_scaling_at_once_do_not_share_a_worker_slot_twice() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    // Only worker room binds: the provider has streams to spare.
    models.set_capacity(Some(healthy(100)));
    // Three one-slot workers: each project's configured agent takes one, leaving one
    // shared free slot for both projects' due scale passes at once.
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link = link as Arc<dyn WorkerLink>;
    let mut shared: Option<Arc<Hub>> = None;
    let mut pools = Vec::new();
    for project in ["one", "two"] {
        let settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
        let mut ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        ctx.hub = Arc::clone(shared.get_or_insert_with(|| Arc::clone(&ctx.hub)));
        ctx.run_id = store.current_run(project).await.unwrap().id;
        ctx.names = andaime_controller::run::names::Names::new(format!("{project}_"));
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
        ctx.hub.attach_supervisor(supervisor.clone());
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();
        for n in 0..2 {
            add_task(&ctx, "build", &format!("Build {n}"), &[&format!("src/{n}/**")]).await;
        }
        let balancer =
            PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
        pools.push((ctx, supervisor, Arc::new(balancer)));
    }
    let runs: Vec<i64> = pools.iter().map(|(ctx, ..)| ctx.run_id).collect();
    let one = {
        let balancer = Arc::clone(&pools[0].2);
        tokio::spawn(async move { balancer.pass_at(Instant::now()).await })
    };
    let two = {
        let balancer = Arc::clone(&pools[1].2);
        tokio::spawn(async move { balancer.pass_at(Instant::now()).await })
    };
    let (one, two) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(one, two) })
        .await
        .expect("two runs scaling at once must not deadlock");
    let one = one.unwrap().unwrap();
    let two = two.unwrap().unwrap();
    let created = one.scale.as_ref().map_or(0, |s| s.created.len()) + two.scale.as_ref().map_or(0, |s| s.created.len());
    assert_eq!(created, 1, "one shared free slot yields at most one extra: {:?} / {:?}", one.scale, two.scale);

    let mut extras = Vec::new();
    for run in &runs {
        for agent in store.agents(*run).await.unwrap() {
            if agent.origin == andaime_store::AgentOrigin::Extra {
                extras.push(agent);
            }
        }
    }
    assert_eq!(extras.len(), 1, "one extra row in all: {extras:?}");
    assert!(extras[0].worker_id.is_some(), "the extra is placed: {:?}", extras[0]);
    assert_eq!(store.active_worker_agents(&runs).await.unwrap(), 3, "two configured agents and one extra");
    let on = store.agents_on_workers(Some(&runs)).await.unwrap();
    assert_eq!(on.values().map(|a| a.agents).sum::<u32>(), 3, "{on:?}");
    assert!(on.values().all(|a| a.agents <= 1), "no worker slot is used twice: {on:?}");
    for (ctx, supervisor, _) in pools {
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
    }
}

#[tokio::test]
async fn autoscaling_is_not_blocked_by_gate_backpressure_within_batched_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let mut settings = settings_pool(vec![cluster("build", Role::Builder, 1, "direct")], None, autoscale(2, 2, 1));
    settings.gate_parallelism = 8;
    settings.gate_batch_size = 6;
    settings.gate_per_worker = 1;
    settings.flow.gate_queue_limit = 0;
    settings.flow.gate_wip_limit = 0;
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[
        ("w-1", caps(true, true)),
        ("w-2", caps(true, true)),
        ("w-3", caps(true, true)),
        ("w-4", caps(true, true)),
        ("w-5", caps(true, true)),
        ("w-6", caps(true, true)),
        ("w-7", caps(true, true)),
        ("w-8", caps(true, true)),
    ]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    // A healthy batched gate: 40 members checking (held until their batches land) and 3 queued.
    let mut gates = Vec::new();
    for n in 0..43 {
        let id = add_task(&ctx, "build", &format!("Gate {n}"), &[&format!("src/g{n}/**")]).await;
        gates.push(store.gate_enter(ctx.run_id, &id).await.unwrap());
    }
    for id in gates.iter().take(40) {
        store.gate_update(*id, GateState::Checking, &[], "", None).await.unwrap();
    }
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let outcome = balancer.pass_at(Instant::now()).await.unwrap();
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "the batched gate has room, so autoscale adds the extra: {scale:?}");
    assert_eq!(up_reason(scale, "build"), Some("shortage"), "not gate_backpressure within batched capacity");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn autoscaling_does_not_double_spend_a_shared_worker_slot_across_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let settings = settings_pool(
        vec![cluster("build", Role::Builder, 1, "direct"), cluster("site", Role::Builder, 1, "direct")],
        None,
        autoscale(2, 2, 1),
    );
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    // Three one-slot workers and two configured agents leave exactly one shared free slot.
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true)), ("w-3", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 2);
    add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    add_task(&ctx, "site", "Site A", &["site/a/**"]).await;
    add_task(&ctx, "site", "Site B", &["site/b/**"]).await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    let outcome = balancer.pass_at(Instant::now()).await.unwrap();
    let scale = outcome.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.created.len(), 1, "both clusters share one free slot, so only one addition: {scale:?}");
    assert_eq!(scale.created[0].agent, "builder-03");
    assert_eq!(up_reason(scale, "build"), Some("shortage"));
    assert_eq!(up_reason(scale, "site"), Some("no_worker_headroom"));
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "one extra row, not two");

    // The returned snapshot and the event report the post-action counts, not the pre-action view.
    assert_eq!((outcome.snapshot.active_agents(), outcome.snapshot.extras), (3, 1));
    let build = outcome.snapshot.clusters.iter().find(|c| c.cluster == "build").unwrap();
    assert_eq!((build.agents, build.extras), (2, 1));
    let events = pool_events(&store).await;
    let (_, detail) = events.iter().find(|(title, _)| title.starts_with("Pool scaled up:")).expect("a scale event");
    assert!(detail.contains("builder-03") && detail.contains("3 active agents"), "{detail}");
    assert!(detail.contains("1 active, 0 retired"), "{detail}");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}
