//! Which agents a run has after a restart, and those the owner made.

use crate::rig::{
    FakeLink, Script, TestModels, add_task, autoscale_fast, caps, cluster, ctx_on, settings, settings_pool, until,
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
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An idle researcher was lent to the builders. A restart in the middle of its work leaves it there,
/// with its sandbox and a builder's role: its session goes on with that role's tools. Once the task is
/// through, the next start has it back in its own cluster.
#[tokio::test]
async fn a_lent_agent_stays_with_its_task_over_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let models = TestModels::with(&Script::finishes(0));
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let start = async || {
        let clusters =
            vec![cluster("build", Role::Builder, 1, "direct"), cluster("research", Role::Researcher, 1, "direct")];
        let settings = settings_pool(clusters, None, PoolSettings::default());
        let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "research-01"]);
        supervisor.place().await.unwrap();
        let row = store.agent("research-01").await.unwrap().unwrap();
        (ctx, (row.cluster, row.role, row.task_id))
    };
    let builder = ("build".to_owned(), "builder".to_owned());
    let researcher = ("research".to_owned(), "researcher".to_owned());

    let (ctx, (cluster, role, _)) = start().await;
    assert_eq!((cluster, role), researcher);
    assert!(store.reassign_idle_agent("research-01", "build", "builder").await.unwrap());
    let task = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let data = store.task(&task).await.unwrap().unwrap().data;
    assert!(store.dispatch_task(&task, "research-01", "w-1", data).await.unwrap());

    let (_, (cluster, role, holds)) = start().await;
    assert_eq!(((cluster, role), holds.as_deref()), (builder, Some(task.as_str())));
    assert_eq!(link.removed(), [], "it goes on in the sandbox it has");

    store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
    store.set_agent_work("research-01", None, None).await.unwrap();
    let (_, (cluster, role, _)) = start().await;
    assert_eq!((cluster, role), researcher);
    assert_eq!(link.removed(), [("w-1".to_owned(), "research-01".to_owned())]);
}

#[tokio::test]
async fn autoscaling_keeps_extra_rows_across_a_restart_and_over_a_shrunken_cap() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let clusters = || vec![cluster("build", Role::Builder, 1, "direct")];
    let settings = settings_pool(clusters(), None, autoscale_fast(2, 2, 1));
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
    let first = balancer.pass_at(t0).await.unwrap();
    assert_eq!(first.scale.unwrap().created.len(), 1);
    let second = balancer.pass_at(t0 + Duration::from_secs(1)).await.unwrap();
    assert_eq!(second.scale.unwrap().created.len(), 1);
    for id in &tasks {
        store.set_task_state(id, TaskState::Paused, None).await.unwrap();
    }
    let retire_one = balancer.pass_at(t0 + Duration::from_secs(2)).await.unwrap();
    assert_eq!(retire_one.scale.unwrap().retired.len(), 1);
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired());
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().state, AgentState::Idle);
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3);

    // Simulated restart on the same store with a shrunken cap: rows survive, no new row is created,
    // and the active extra's sandbox is not removed by ensure_agents.
    let removed_before = link.removed().len();
    let settings2 = settings_pool(clusters(), None, autoscale_fast(1, 2, 1));
    let ctx2 = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings2).await;
    let supervisor2 = Supervisor::new(ctx2.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor2.ensure_agents().await.unwrap(), ["builder-01"]);
    assert_eq!(link.removed().len(), removed_before, "ensure_agents keeps active and retired extras' sandboxes");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "no row deleted or created");
    let retired = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (retired.origin, retired.state, retired.paused_reason.as_str()),
        (AgentOrigin::Extra, AgentState::Stopped, POOL_RETIRED_REASON)
    );
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().origin, AgentOrigin::Extra);
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().origin, AgentOrigin::Configured);

    supervisor2.place().await.unwrap();
    let live_extra = store.agent("builder-03").await.unwrap().unwrap();
    assert!(live_extra.worker_id.is_some(), "active extras are re-placed after a restart");
    assert_eq!(
        store.agent("builder-02").await.unwrap().unwrap().worker_id,
        None,
        "retired extras stay stopped and unplaced"
    );

    let balancer2 = PoolBalancer::new(ctx2.clone(), supervisor2.clone(), Duration::from_secs(30));
    let down = balancer2.pass_at(t0 + Duration::from_secs(3)).await.unwrap();
    let scale = down.scale.as_ref().expect("a due scale evaluation");
    assert_eq!(scale.retired.len(), 1, "{scale:?}");
    assert_eq!(scale.retired[0].agent, "builder-03");
    assert!(store.agent("builder-03").await.unwrap().unwrap().is_retired());
    assert!(store.agent("builder-02").await.unwrap().unwrap().is_retired(), "the retired extra stays retired");
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3, "rows are never deleted");
    let snapshot = balancer2.snapshot().await.unwrap();
    assert_eq!((snapshot.active_agents(), snapshot.configured_total()), (1, 1));
    let none = balancer2.pass_at(t0 + Duration::from_secs(4)).await.unwrap();
    assert!(none.scale.unwrap().retired.is_empty());
    assert_eq!(store.agents(ctx.run_id).await.unwrap().len(), 3);
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    ctx2.shutdown.cancel();
    supervisor2.stop_all().await;
}

#[tokio::test]
async fn api_created_agents_are_owner_origin_and_get_placed_by_a_dispatch_pass() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(2);
    let models = TestModels::with(&script);
    let settings = settings(vec![cluster("build", Role::Builder, 1, "direct")], None);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings).await;
    let link = FakeLink::new(&[("w-1", caps(true, true)), ("w-2", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();

    let id = store.create_owner_agent(ctx.run_id, "build", "builder", "builder").await.unwrap();
    assert_eq!(id, "builder-02");
    let row = store.agent(&id).await.unwrap().unwrap();
    assert_eq!((row.origin, row.worker_id, row.state), (AgentOrigin::Owner, None, AgentState::Idle));
    assert!(!store.retire_extra_agent(&id).await.unwrap(), "the pool never retires owner rows");

    let t1 = add_task(&ctx, "build", "Build A", &["src/a/**"]).await;
    let t2 = add_task(&ctx, "build", "Build B", &["src/b/**"]).await;
    let mut events = ctx.events.subscribe();
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let given = dispatcher.pass().await.unwrap();
    assert_eq!(given.len(), 2, "{given:?}");
    assert!(given.iter().any(|p| p.agent == id), "the dispatch pass placed and used the owner agent: {given:?}");
    let placed = store.agent(&id).await.unwrap().unwrap();
    assert!(placed.worker_id.is_some(), "the dispatch pass placed the owner agent");

    let snapshot =
        PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).snapshot().await.unwrap();
    assert_eq!((snapshot.extras, snapshot.retired_extras, snapshot.owner_agents), (0, 0, 1));

    until(&mut events, || async {
        let rows = store.tasks(ctx.run_id).await.unwrap();
        [&t1, &t2].iter().all(|id| rows.iter().any(|t| &t.id == *id && t.state == TaskState::Gate))
    })
    .await;
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn ensure_agents_keeps_owner_rows_in_configured_clusters_and_removes_unconfigured_ones() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::finishes(0);
    let models = TestModels::with(&script);
    let build_clusters = || vec![cluster("build", Role::Builder, 1, "direct")];
    let settings1 = settings(build_clusters(), None);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings1).await;
    let link = FakeLink::new(&[("w-1", caps(true, true))]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let owner = store.create_owner_agent(ctx.run_id, "build", "builder", "builder").await.unwrap();
    assert_eq!(owner, "builder-02");
    store.set_agent_work(&owner, None, Some("w-1")).await.unwrap();
    let before = link.removed().len();

    // A restart with the cluster still configured leaves the owner row and its sandbox alone.
    let ctx2 =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings(build_clusters(), None))
            .await;
    let supervisor2 = Supervisor::new(ctx2.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor2.ensure_agents().await.unwrap();
    assert_eq!(link.removed().len(), before, "an owner row in a configured cluster keeps its sandbox");
    let kept = store.agent(&owner).await.unwrap().unwrap();
    assert_eq!((kept.origin, kept.run_id, kept.worker_id.as_deref()), (AgentOrigin::Owner, ctx.run_id, Some("w-1")));

    // With its cluster removed from the configuration, the sandbox goes but the owner row stays.
    let ctx3 =
        ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, settings(Vec::new(), None)).await;
    let supervisor3 = Supervisor::new(ctx3.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    supervisor3.ensure_agents().await.unwrap();
    assert!(
        link.removed().contains(&("w-1".to_owned(), owner.clone())),
        "an owner row of a removed cluster loses its sandbox: {:?}",
        link.removed()
    );
    let kept = store.agent(&owner).await.unwrap().unwrap();
    assert_eq!(kept.origin, AgentOrigin::Owner, "a removed cluster's owner row is neither deleted nor retired");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
    ctx2.shutdown.cancel();
    supervisor2.stop_all().await;
    ctx3.shutdown.cancel();
    supervisor3.stop_all().await;
}
