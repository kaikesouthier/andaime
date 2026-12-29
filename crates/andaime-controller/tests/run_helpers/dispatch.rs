//! Where a helper works, and that nothing changes without them.

use crate::rig::{FakeLink, Script, TestModels, build_task, ctx_on, finish, research_helper, wait_until};
use andaime_controller::run::Models;
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::pool::PoolBalancer;
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_store::{AgentState, NewTask, Store, TaskData, TaskState};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn a_research_helper_is_dispatched_in_the_parent_cluster_and_merges_without_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let script = Script::new(vec![finish("h1"), finish("p1")]);
    let models = TestModels::with(&script);
    let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, true).await;
    let link = FakeLink::new(&["w-1"]);
    let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
    assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "builder-02", "research-01"]);
    supervisor.place().await.unwrap();

    let parent = store.add_tasks(ctx.run_id, vec![build_task("Parent")]).await.unwrap().unwrap().remove(0);
    let data = store.task(&parent).await.unwrap().unwrap().data;
    assert!(store.claim_task(&parent, "builder-01", data).await.unwrap());
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    let helper = store
        .add_helper_task(
            ctx.run_id,
            &parent,
            "builder-01",
            research_helper("Research limits", &parent),
            ctx.settings.helpers,
            "exec:spawn",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(helper, "T-002");

    // While ready, the helper counts as runnable demand in the parent's cluster.
    let pool = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30));
    let snapshot = pool.snapshot().await.unwrap();
    let build = snapshot.clusters.iter().find(|c| c.cluster == "build").unwrap();
    assert_eq!(build.ready, 1, "{build:?}");
    assert!(build.runnable >= 1, "{build:?}");

    // A dispatcher pass gives the research helper to the other build agent.
    let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&link_dyn), supervisor.clone());
    let picks = dispatcher.pass().await.unwrap();
    assert_eq!(picks.len(), 1, "{picks:?}");
    assert_eq!((picks[0].task.as_str(), picks[0].agent.as_str()), (helper.as_str(), "builder-02"));
    wait_until("the helper to merge", || async {
        store.task(&helper).await.unwrap().unwrap().state == TaskState::Merged
            && store.agent("builder-02").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    assert!(link.commit_execs().is_empty(), "a research helper never commits: {:?}", link.ids());

    // The parent then finishes its own work, commits, and enters the gate.
    store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
    store.set_agent_work("builder-01", Some(&parent), None).await.unwrap();
    supervisor.start("builder-01", &parent).await.unwrap();
    wait_until("the parent to enter the gate", || async {
        store.task(&parent).await.unwrap().unwrap().state == TaskState::Gate
            && store.agent("builder-01").await.unwrap().unwrap().task_id.is_none()
    })
    .await;
    let commits = link.commit_execs();
    assert_eq!(commits.len(), 1, "only the parent commits: {:?}", link.ids());
    assert_eq!(commits[0].input["dir"], "agents/builder-01/T-001");
    let records = store.tasks(ctx.run_id).await.unwrap();
    let helper_row = records.iter().find(|t| t.id == helper).unwrap();
    assert_eq!((helper_row.data.parent.as_deref(), helper_row.data.spawn_depth), (Some(parent.as_str()), 1));

    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

#[tokio::test]
async fn defaults_off_change_nothing_in_the_tool_specs() {
    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let script = Script::new(vec![finish("b1"), finish("r1")]);
        let models = TestModels::with(&script);
        let ctx = ctx_on(dir.path(), store.clone(), Arc::clone(&models) as Arc<dyn Models>, enabled).await;
        let link = FakeLink::new(&["w-1"]);
        let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        supervisor.ensure_agents().await.unwrap();
        supervisor.place().await.unwrap();

        // A builder task finishes as before.
        let build = store.add_tasks(ctx.run_id, vec![build_task("Build it")]).await.unwrap().unwrap().remove(0);
        let data = store.task(&build).await.unwrap().unwrap().data;
        assert!(store.dispatch_task(&build, "builder-01", "w-1", data).await.unwrap());
        supervisor.start("builder-01", &build).await.unwrap();
        wait_until("the builder task to enter the gate", || async {
            store.task(&build).await.unwrap().unwrap().state == TaskState::Gate
        })
        .await;

        // A researcher task finishes as before.
        let study = store
            .add_tasks(
                ctx.run_id,
                vec![NewTask {
                    key: "r".into(),
                    cluster: "study".into(),
                    title: "Survey".into(),
                    kind: "research".into(),
                    priority: "normal".into(),
                    deps: Vec::new(),
                    data: TaskData {
                        description: "Read and report.".into(),
                        created_by: "master-plan".into(),
                        ..TaskData::default()
                    },
                }],
            )
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        let data = store.task(&study).await.unwrap().unwrap().data;
        assert!(store.dispatch_task(&study, "research-01", "w-1", data).await.unwrap());
        supervisor.start("research-01", &study).await.unwrap();
        wait_until("the research task to merge", || async {
            store.task(&study).await.unwrap().unwrap().state == TaskState::Merged
        })
        .await;

        let seen = script.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        for (i, role) in ["builder", "researcher"].into_iter().enumerate() {
            let names: Vec<&str> = seen[i].tools.iter().map(|t| t.name.as_str()).collect();
            assert!(names.contains(&"finish"), "{role}: {names:?}");
            assert_eq!(names.contains(&"spawn_helper"), enabled, "{role} with helpers enabled={enabled}: {names:?}");
        }
        ctx.shutdown.cancel();
        supervisor.stop_all().await;
    }
}
