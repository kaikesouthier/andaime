//! The agents of a worker, whichever run they are of.

use super::*;
use crate::agents::NewAgent;
use crate::agents::testkit::with_agent;

#[tokio::test]
async fn a_workers_agents_come_with_when_their_session_started() {
    let (_d, s, run) = with_agent().await;
    s.upsert_agent(NewAgent { id: "builder-02".into(), run_id: run, cluster: "build".into(), role: "builder".into() })
        .await
        .unwrap();
    s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
    s.set_agent_work("builder-02", None, Some("w-02")).await.unwrap();
    s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    let on = s.agents_on_worker(run, "w-02").await.unwrap();
    let got: Vec<(&str, bool)> = on.iter().map(|(a, at)| (a.id.as_str(), at.is_some())).collect();
    assert_eq!(got, [("builder-01", true), ("builder-02", false)]);
    assert_eq!(on[0].0.task_id.as_deref(), Some("T-001"));
    assert!(s.agents_on_worker(run, "w-09").await.unwrap().is_empty());
}

#[tokio::test]
async fn active_worker_counts_span_runs_and_skip_retired_and_control_rows() {
    let (_d, s, run) = with_agent().await;
    s.upsert_agent(NewAgent { id: "overseer".into(), run_id: run, cluster: "center".into(), role: "overseer".into() })
        .await
        .unwrap();
    let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
    let owner = s.create_owner_agent(run, "build", "builder", "builder").await.unwrap();
    s.set_agent_work(&extra, None, Some("w-1")).await.unwrap();
    s.set_agent_work(&owner, None, Some("w-1")).await.unwrap();
    assert_eq!(s.active_worker_agents(&[run]).await.unwrap(), 3, "builder-01, the extra and the owner");
    let on = async |runs: Option<&[i64]>, worker: &str| {
        s.agents_on_workers(runs).await.unwrap().get(worker).copied().unwrap_or_default().agents
    };
    assert_eq!(on(None, "w-1").await, 2);
    assert!(s.retire_extra_agent(&extra).await.unwrap());
    assert_eq!(s.active_worker_agents(&[run]).await.unwrap(), 2, "a retired extra is not a stream user");
    let other = s.current_run("other").await.unwrap().id;
    let second = s.create_extra_agent(other, "build", "builder", "builder", 5).await.unwrap().unwrap();
    s.set_agent_work(&second, None, Some("w-2")).await.unwrap();
    assert_eq!(s.active_worker_agents(&[run, other]).await.unwrap(), 3, "another run's worker agent counts too");
    assert_eq!(s.active_worker_agents(&[run]).await.unwrap(), 2, "unless that run is not at work");
    assert_eq!((on(None, "w-2").await, on(Some(&[run, other]), "w-2").await), (1, 1));
    assert_eq!(on(Some(&[run]), "w-2").await, 0);
    let task = crate::NewTask { key: "a".into(), cluster: "build".into(), ..crate::NewTask::default() };
    let id = s.add_tasks(other, vec![task]).await.unwrap().unwrap().remove(0);
    s.set_agent_work(&second, Some(&id), Some("w-2")).await.unwrap();
    let on_w2 = async || s.agents_on_workers(None).await.unwrap()["w-2"];
    let builder = AgentsOn { agents: 1, on_a_task: 1, light: 0, light_at_work: 0 };
    assert_eq!(on_w2().await, builder);

    // One that only reads and writes counts apart, and only when it has something to do.
    assert_eq!(s.agents_at_work(&[run, other]).await.unwrap(), 1, "the others have no task");
    let reader = s.create_owner_agent(other, "study", "researcher", "researcher").await.unwrap();
    s.set_agent_work(&reader, None, Some("w-2")).await.unwrap();
    assert_eq!(on_w2().await, AgentsOn { agents: 2, light: 1, ..builder });
    let added = s.create_extra_agent(other, "study", "researcher", "researcher", 5).await.unwrap().unwrap();
    s.set_agent_work(&added, None, Some("w-2")).await.unwrap();
    assert_eq!(on_w2().await, AgentsOn { agents: 3, light: 2, light_at_work: 1, ..builder });
    assert_eq!(s.agents_at_work(&[run, other]).await.unwrap(), 2, "one that was just added is about to have one");
    assert_eq!(s.agents_at_work(&[run]).await.unwrap(), 0);
}
