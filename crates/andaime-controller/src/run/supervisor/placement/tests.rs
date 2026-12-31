//! Agents that rest are spread, and stay where their work is.

use super::testkit::{beside, evac_world};
use super::*;
use std::sync::Arc;

#[tokio::test]
async fn an_idle_agent_stays_where_its_open_work_is() {
    let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2"], false).await;
    let run_id = store.current_run("demo").await.unwrap().id;
    // Three more agents crowd w-1, so an idle one there moves to the empty w-2.
    for id in ["builder-02", "builder-03", "builder-04"] {
        let agent = andaime_store::NewAgent { id: id.into(), run_id, cluster: "build".into(), role: "builder".into() };
        store.ensure_configured_agent(agent).await.unwrap();
        store.set_agent_work(id, Some("T-900"), Some("w-1")).await.unwrap();
    }
    let data =
        andaime_store::TaskData { branch: "task/T-001".into(), worker: Some("w-1".into()), ..Default::default() };
    store.set_task_state("T-001", TaskState::Ready, None).await.unwrap();
    store.set_agent_work("builder-01", None, Some("w-1")).await.unwrap();
    assert!(store.dispatch_task("T-001", "builder-01", "w-1", data).await.unwrap());
    store.set_agent_work("builder-01", None, Some("w-1")).await.unwrap();

    let worker = || async { store.agent("builder-01").await.unwrap().unwrap().worker_id.unwrap() };
    for state in [TaskState::Gate, TaskState::SentBack] {
        store.set_task_state("T-001", state, None).await.unwrap();
        sup.place().await.unwrap();
        assert_eq!(worker().await, "w-1", "its checkout of {state} work is there");
    }
    store.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    sup.place().await.unwrap();
    assert_eq!(worker().await, "w-2", "with nothing left there it moves");
}

#[tokio::test]
async fn idle_agents_of_two_runs_do_not_all_go_to_the_same_empty_worker() {
    let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
    let second = beside(&first, &link).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    for (run, prefix) in [(&first, ""), (&second, "shop_")] {
        hub.attach_supervisor(run.clone());
        for n in 1..=4 {
            let id = format!("{prefix}builder-{n:02}");
            let run_id = run.run_id();
            let agent =
                andaime_store::NewAgent { id: id.clone(), run_id, cluster: "build".into(), role: "builder".into() };
            store.ensure_configured_agent(agent).await.unwrap();
            store.set_agent_work(&id, None, Some("w-1")).await.unwrap();
        }
    }
    let (one, two) = tokio::join!(first.place(), second.place());
    assert_eq!(one.unwrap().len() + two.unwrap().len(), 4, "half of the eight move to the empty worker");
    let on = store.agents_on_workers(None).await.unwrap();
    assert_eq!((on["w-1"].agents, on["w-2"].agents), (4, 4));
}

/// A worker reporting nearly full memory or too much load is passed over by placement; with no
/// healthy alternative, a pressured one still takes an agent, light or not.
#[tokio::test]
async fn pressure_sends_an_idle_agent_to_a_healthy_worker_without_excluding_a_pressured_one() {
    use andaime_proto::{Capabilities, Load};
    use andaime_store::Store;
    let caps = || Capabilities { cpus: 8, memory_mb: 28_000, slots: 4, ..Capabilities::default() };
    let add_agent = async |store: &Store, run_id: i64, id: &str, cluster: &str, role: &str, on: Option<&str>| {
        store
            .ensure_configured_agent(andaime_store::NewAgent {
                id: id.into(),
                run_id,
                cluster: cluster.into(),
                role: role.into(),
            })
            .await
            .unwrap();
        store.set_agent_work(id, None, on).await.unwrap();
    };

    let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2"], false).await;
    let run_id = store.current_run("demo").await.unwrap().id;
    add_agent(&store, run_id, "builder-02", "build", "builder", Some("w-1")).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let _pressured =
        hub.attach_with_load("w-1", caps(), Load { load_avg_1m: 1.0, memory_used_mb: 24_000, ..Load::default() });
    let _healthy =
        hub.attach_with_load("w-2", caps(), Load { load_avg_1m: 1.0, memory_used_mb: 8_000, ..Load::default() });
    sup.place().await.unwrap();
    assert_eq!(store.agent("builder-02").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-1"), "a task stays");

    let (_dir, sup, _link, store) = evac_world(&["w-1"], false).await;
    let run_id = store.current_run("demo").await.unwrap().id;
    add_agent(&store, run_id, "research-01", "research", "researcher", None).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let _pressured =
        hub.attach_with_load("w-1", caps(), Load { load_avg_1m: 1.0, memory_used_mb: 24_000, ..Load::default() });
    sup.place().await.unwrap();
    assert_eq!(
        store.agent("research-01").await.unwrap().unwrap().worker_id.as_deref(),
        Some("w-1"),
        "light work still places on a pressured worker"
    );
}

/// A worker whose disk is nearly full takes no new agent while another can; with every worker
/// short of disk the agent waits, and it is placed as soon as one has room again.
#[tokio::test]
async fn short_of_disk_workers_take_no_new_agent_until_their_disk_has_room() {
    use andaime_proto::{Capabilities, Load};
    use andaime_store::Store;
    let caps = || Capabilities { cpus: 8, memory_mb: 28_000, slots: 4, ..Capabilities::default() };
    let short = Load { disk_free_mb: 1024, disk_total_mb: 200 * 1024, ..Load::default() };
    let healthy = Load { disk_free_mb: 120 * 1024, disk_total_mb: 200 * 1024, ..Load::default() };
    let add_agent = async |store: &Store, run_id: i64, id: &str| {
        store
            .ensure_configured_agent(andaime_store::NewAgent {
                id: id.into(),
                run_id,
                cluster: "build".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
    };
    let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2"], false).await;
    let run_id = store.current_run("demo").await.unwrap().id;
    add_agent(&store, run_id, "builder-02").await;
    add_agent(&store, run_id, "builder-03").await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let _w1 = hub.attach_with_load("w-1", caps(), short.clone());
    let _w2 = hub.attach_with_load("w-2", caps(), healthy.clone());
    sup.place().await.unwrap();
    assert_eq!(store.agent("builder-02").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));
    assert_eq!(store.agent("builder-03").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));

    // Now every worker is short of disk: an unplaced agent waits instead of being placed on one.
    let _w2 = hub.attach_with_load("w-2", caps(), short.clone());
    add_agent(&store, run_id, "builder-04").await;
    sup.place().await.unwrap();
    assert_eq!(store.agent("builder-04").await.unwrap().unwrap().worker_id, None, "it waits for room on a disk");
    assert_eq!(
        store.agent("builder-02").await.unwrap().unwrap().worker_id.as_deref(),
        Some("w-2"),
        "an idle agent stays put while every disk is short"
    );

    // w-1 has room again: the waiting agent is placed there and idle agents leave the full w-2.
    let _w1 = hub.attach_with_load("w-1", caps(), healthy);
    sup.place().await.unwrap();
    for id in ["builder-02", "builder-03", "builder-04"] {
        assert_eq!(store.agent(id).await.unwrap().unwrap().worker_id.as_deref(), Some("w-1"), "{id}");
    }
}
