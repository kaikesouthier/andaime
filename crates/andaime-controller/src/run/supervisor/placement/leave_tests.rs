//! A worker is freed of its agents, but never the last one a run may use.

use super::*;
use crate::run::supervisor::placement::testkit::{beside, evac_world};
use andaime_store::AgentsOn;
use std::sync::Arc;

#[tokio::test]
async fn evacuating_a_worker_checkpoints_and_moves_agents_to_a_healthy_alternative() {
    let (_dir, sup, link, store) = evac_world(&["w-1", "w-2"], true).await;
    let report = sup.evacuate_worker("w-1").await.unwrap();
    assert_eq!((report.moved, report.paused, report.no_alternative), (1, 0, 0), "{report:?}");
    let agent = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(agent.worker_id.as_deref(), Some("w-2"), "moved off the draining worker");
    assert_eq!(agent.task_id.as_deref(), Some("T-001"), "the task stays owned by the agent");
    assert_eq!(agent.state, AgentState::Paused, "the pause reason for test is preserved");
    let task = store.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.owner.as_deref()), (andaime_store::TaskState::Running, Some("builder-01")));
    {
        let execs = link.execs.lock().unwrap();
        let checkpoint = execs
            .iter()
            .find(|e| e.input.get("action").and_then(serde_json::Value::as_str) == Some("commit"))
            .expect("the agent's work was checkpointed before moving");
        assert_eq!(checkpoint.input["dir"], "agents/builder-01/T-001");
        assert_eq!(checkpoint.input["branch"], "task/T-001");
        assert_eq!(checkpoint.input["author"], "andaime-recovery");
        assert_eq!(checkpoint.worker_id, "w-1");
    }
    let events = store.recent_events(20).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("Evacuated builder-01 from w-1 to w-2")), "{events:?}");
}

/// An update waited ten minutes for one agent's tests, and nineteen others there with it.
#[tokio::test]
async fn who_runs_something_stays_while_the_others_go() {
    let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
    let second = beside(&first, &link).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    hub.attach_supervisor(first.clone());
    hub.attach_supervisor(second.clone());
    let on = async |id: &str| store.agent(id).await.unwrap().unwrap().worker_id.unwrap();

    let said = hub.evacuate_all_but("w-1", &["builder-01".to_owned()].into()).await.unwrap();
    assert!(said.contains("moved 1"), "{said}");
    assert_eq!((on("builder-01").await.as_str(), on("shop_builder-01").await.as_str()), ("w-1", "w-2"));
    assert!(hub.evacuate("w-1").await.unwrap().contains("moved 1"), "it follows when it is done");
    assert_eq!(on("builder-01").await, "w-2");
}

/// Seen live: a project got another team in that very second, and the update ended for the other three workers too.
#[tokio::test]
async fn an_update_waits_for_a_project_that_is_just_being_restarted() {
    let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
    let second = beside(&first, &link).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    hub.attach_supervisor(first.clone());
    hub.attach_supervisor(second.clone());
    let _session = hub.attach("w-1", andaime_proto::Capabilities::default());
    let on = async |id: &str| store.agent(id).await.unwrap().unwrap().worker_id.unwrap();

    first.inner.ctx.shutdown.cancel();
    let waits = "Waits for demo, which is being stopped or started again";
    assert_eq!(hub.leaves_for_an_update("w-1").await, waits);
    assert_eq!(hub.leaves_for_an_update("w-1").await, waits, "it is asked again");
    // The run is gone: its agents are nobody's concern until it starts again.
    hub.detach_supervisor(first.run_id());
    assert_eq!(hub.leaves_for_an_update("w-1").await, "they left");
    assert_eq!((on("builder-01").await.as_str(), on("shop_builder-01").await.as_str()), ("w-1", "w-2"));
}

#[tokio::test]
async fn a_worker_is_freed_of_the_agents_of_every_run_at_work() {
    let (_dir, first, link, store) = evac_world(&["w-1", "w-2"], true).await;
    let second = beside(&first, &link).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    hub.attach_supervisor(first.clone());
    hub.attach_supervisor(second.clone());
    assert_eq!(
        first.others_agents().await.unwrap()["w-1"],
        AgentsOn { agents: 1, on_a_task: 1, ..AgentsOn::default() }
    );

    let said = hub.evacuate("w-1").await.unwrap();
    assert!(said.contains("moved 2"), "{said}");
    for id in ["builder-01", "shop_builder-01"] {
        assert_eq!(store.agent(id).await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"), "{id}");
    }
    // Each one's work is saved from its own folder, and the news of it is its project's.
    let saved: Vec<String> =
        link.execs.lock().unwrap().iter().filter_map(|e| Some(e.input.get("dir")?.as_str()?.to_owned())).collect();
    assert_eq!(saved, ["agents/builder-01/T-001", "agents/shop_builder-01/T-002"]);
    let news = store.for_run(second.run_id()).recent_events(20).await.unwrap();
    assert!(news.iter().any(|e| e.title.starts_with("Evacuated shop_builder-01")), "{news:?}");

    // A run that stopped leaves its agents where they were, and they weigh on nobody.
    hub.detach_supervisor(second.run_id());
    assert!(first.others_agents().await.unwrap().is_empty());
    assert!(hub.evacuate("w-2").await.unwrap().contains("moved 1"));
    assert_eq!(store.agent("shop_builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));
}

#[tokio::test]
async fn agents_do_not_move_to_a_worker_that_leaves_as_well() {
    let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2", "w-3"], true).await;
    let on = async || store.agent("builder-01").await.unwrap().unwrap().worker_id;
    sup.inner.ctx.hub.begins_to_leave("w-2");
    assert_eq!(sup.evacuate_worker("w-1").await.unwrap().moved, 1);
    assert_eq!(on().await.as_deref(), Some("w-3"));
    // With no other left, it is better than none.
    sup.inner.ctx.hub.begins_to_leave("w-1");
    assert_eq!(sup.evacuate_worker("w-3").await.unwrap().moved, 1);
    assert_eq!(on().await.as_deref(), Some("w-1"));
}

#[tokio::test]
async fn no_run_loses_all_the_workers_it_may_use_at_once() {
    let workers = ["w-1", "w-2", "w-3", "w-4", "w-5", "w-6"];
    let (_dir, first, link, _store) = evac_world(&workers, true).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    let _sessions = workers.map(|w| hub.attach(w, andaime_proto::Capabilities::default()));
    assert!(hub.may_leave("w-6", &["w-5"]), "four others are at work");
    // This run may use two of them only.
    let exclude_workers = workers[..4].iter().map(|w| (*w).to_owned()).collect();
    let settings = crate::run::RunSettings { exclude_workers, ..(*first.inner.ctx.settings).clone() };
    let ctx = crate::run::RunCtx { settings: Arc::new(settings), ..first.inner.ctx.clone() };
    hub.attach_supervisor(Supervisor::new(ctx, link, Vec::new()));
    assert!(!hub.may_leave("w-6", &["w-5"]));
    assert!(hub.may_leave("w-6", &["w-1"]) && hub.may_leave("w-1", &["w-5"]) && hub.may_leave("w-5", &[]));
    assert!(!hub.may_leave("w-1", &["w-2", "w-3", "w-4"]), "two would stay of six");
}

/// Two agents waited on a worker the owner had drained: every call of theirs was held there.
#[tokio::test]
async fn agents_go_on_elsewhere_when_the_owner_drains_their_worker() {
    let (_dir, first, _link, store) = evac_world(&["w-1", "w-2"], true).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    hub.attach_supervisor(first.clone());
    let on = async || store.agent("builder-01").await.unwrap().unwrap().worker_id;
    hub.free_drained("w-1");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(on().await.as_deref(), Some("w-1"), "no other worker is connected: it waits");
    let _other = hub.attach("w-2", andaime_proto::Capabilities::default());
    hub.free_drained("w-1");
    for _ in 0..200 {
        if on().await.as_deref() == Some("w-2") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("still on {:?}", on().await);
}

#[tokio::test]
async fn evacuating_with_no_alternative_pauses_and_raises_an_owner_visible_event() {
    let (_dir, sup, link, store) = evac_world(&["w-1"], false).await;
    let report = sup.evacuate_worker("w-1").await.unwrap();
    assert_eq!((report.moved, report.paused, report.no_alternative), (0, 1, 1), "{report:?}");
    let agent = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(agent.worker_id.as_deref(), Some("w-1"), "no alternative: it stays on its worker");
    assert_eq!(agent.state, AgentState::Paused);
    assert!(agent.paused_reason.starts_with(EVACUATION_PAUSED_PREFIX), "{}", agent.paused_reason);
    assert!(link.execs.lock().unwrap().is_empty(), "no checkout was moved or rewritten");
    let events = store.recent_events(20).await.unwrap();
    assert!(
        events.iter().any(|e| e.level == Level::Warn && e.title.contains("needs the owner: no alternative worker")),
        "{events:?}"
    );
}
