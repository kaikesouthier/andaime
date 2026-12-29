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
