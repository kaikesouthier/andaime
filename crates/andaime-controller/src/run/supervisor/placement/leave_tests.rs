//! A worker is freed of its agents, but never the last one a run may use.

use super::*;
use crate::run::supervisor::placement::testkit::{beside, evac_world, joins};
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

/// Seen live: 45 agents left a worker one after another, and all of them stood still until the last one had.
#[tokio::test]
async fn several_leave_at_once_and_each_goes_on_without_the_others() {
    let (_dir, sup, link, store) = evac_world(&["w-1", "w-2"], false).await;
    let ((second, two), (third, _)) = (joins(&sup, 2).await, joins(&sup, 3).await);
    assert_eq!((second.as_str(), two.as_str(), third.as_str()), ("builder-02", "T-002", "builder-03"));
    *link.hangs.lock().unwrap() = "task/T-002";
    let on = async |id: &str| store.agent(id).await.unwrap().unwrap().worker_id.unwrap();
    // This run has no team, so a session that is to begin says so and ends.
    let went_on = async |id: &str| {
        let agent = store.agent(id).await.unwrap().unwrap();
        agent.worker_id.as_deref() == Some("w-2") && !agent.paused_reason.is_empty()
    };
    let leaving = tokio::spawn({
        let sup = sup.clone();
        async move { sup.evacuate_worker("w-1").await.unwrap() }
    });
    for _ in 0..500 {
        if went_on("builder-01").await && went_on("builder-03").await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(went_on("builder-01").await && went_on("builder-03").await && !leaving.is_finished());
    assert_eq!(on("builder-02").await, "w-1", "its work is still being saved");

    link.goes_on.notify_one();
    let report = leaving.await.unwrap();
    assert_eq!((report.moved, report.paused), (3, 0), "{report:?}");
    assert_eq!(on("builder-02").await, "w-2");
}

/// One whose work cannot be saved keeps nobody else, and one that has nothing there has nothing to save.
#[tokio::test]
async fn only_who_would_lose_work_stays() {
    for (says, moved, paused) in
        [("no space left on device", 2, 1), ("`agents/a/T-002` is not a checkout on this worker: check it out", 3, 0)]
    {
        let (_dir, sup, link, store) = evac_world(&["w-1", "w-2"], false).await;
        joins(&sup, 2).await;
        joins(&sup, 3).await;
        *link.fails.lock().unwrap() = ("task/T-002", says);
        let report = sup.evacuate_worker("w-1").await.unwrap();
        assert_eq!((report.moved, report.paused, report.errors.len()), (moved, paused, paused as usize), "{report:?}");
        let second = store.agent("builder-02").await.unwrap().unwrap();
        assert_eq!(second.worker_id.as_deref(), Some(if paused == 1 { "w-1" } else { "w-2" }), "{says}");
        assert_eq!(second.paused_reason.contains(says), paused == 1, "{}", second.paused_reason);
        if paused == 1 {
            // A failed checkpoint stays paused for the owner, also when the worker comes back.
            assert!(second.paused_reason.starts_with(EVACUATION_PAUSED_PREFIX), "{}", second.paused_reason);
            assert!(
                second.paused_reason.contains(crate::run::supervisor::EVACUATION_CHECKPOINT_FAILED),
                "{}",
                second.paused_reason
            );
            assert!(sup.resume_evacuation_paused("w-1").await.unwrap().is_empty());
            let still = store.agent("builder-02").await.unwrap().unwrap();
            assert_eq!((still.state, still.paused_reason), (AgentState::Paused, second.paused_reason));
        }
    }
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

/// Seen live: a worker that nothing ran on any more waited 12 minutes for the agents of another one to leave.
#[tokio::test]
async fn an_update_looks_at_the_other_workers_while_the_agents_of_one_leave() {
    let (_dir, sup, link, store) = evac_world(&["w-1", "w-2"], true).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    hub.attach_supervisor(sup.clone());
    let _session = hub.attach("w-1", andaime_proto::Capabilities::default());
    *link.hangs.lock().unwrap() = "task/T-001";
    for _ in 0..3 {
        let said = tokio::time::timeout(std::time::Duration::from_secs(10), hub.waits_for_an_update("w-1")).await;
        assert_eq!(said.expect("it does not wait for them").as_deref(), Some("Its agents go on elsewhere"));
    }
    link.goes_on.notify_one();
    assert_eq!(hub.leaves_for_an_update("w-1").await, "they left");
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));
    assert_eq!(link.execs.lock().unwrap().len(), 1, "it was asked to leave once");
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
    assert_eq!(agent.paused_reason, no_alternative_reason("w-1"));
    assert!(link.execs.lock().unwrap().is_empty(), "no checkout was moved or rewritten");
    let events = store.recent_events(20).await.unwrap();
    assert!(
        events.iter().any(|e| e.level == Level::Warn && e.title.contains("has no healthy alternative for 1 agent(s)")),
        "{events:?}"
    );
    // Evacuating again tells the owner no more often than the quiet period allows.
    sup.evacuate_worker("w-1").await.unwrap();
    let warned = store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.title.contains("has no healthy alternative"))
        .count();
    assert_eq!(warned, 1, "one warning per worker, not one per evacuation");
}

/// A hold for want of an alternative moves to a healthy worker once one has room, after its
/// work is checkpointed; a checkpoint that still fails keeps the wait, not an owner hold.
#[tokio::test]
async fn a_waiting_evacuation_hold_moves_and_resumes_once_another_worker_has_room() {
    let (_dir, sup, link, store) = evac_world(&["w-1"], false).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    // w-1 is out of room (its disk is full): no healthy alternative exists while w-2 is away.
    let _w1 = hub.attach_with_load("w-1", andaime_proto::Capabilities::default(), crate::hub::Hub::disk(1024));
    store.set_run_paused(sup.run_id(), true).await.unwrap();
    let report = sup.evacuate_worker("w-1").await.unwrap();
    assert_eq!((report.paused, report.no_alternative), (1, 1), "{report:?}");
    let held = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(held.paused_reason, no_alternative_reason("w-1"));

    // A second worker with room comes up while w-1 still drains.
    link.add_online("w-2");
    let _w2 = hub.attach_with_load("w-2", andaime_proto::Capabilities::default(), crate::hub::Hub::disk(120 * 1024));

    // Its work cannot be saved yet: the agent keeps its no-alternative hold, not an owner hold.
    *link.fails.lock().unwrap() = ("task/T-001", "no space left on device");
    assert!(sup.resume_waiting_for_worker("w-2").await.unwrap().is_empty());
    let still = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(still.worker_id.as_deref(), Some("w-1"));
    assert_eq!(still.paused_reason, no_alternative_reason("w-1"));

    *link.fails.lock().unwrap() = ("", "");
    link.execs.lock().unwrap().clear();
    assert_eq!(sup.resume_waiting_for_worker("w-2").await.unwrap(), ["builder-01"]);
    let moved = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(moved.worker_id.as_deref(), Some("w-2"));
    assert_eq!((moved.state, moved.paused_reason.as_str()), (AgentState::Idle, ""));
    assert_eq!(moved.task_id.as_deref(), Some("T-001"), "the task stays its own");
    let commits: Vec<String> = link
        .execs
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.input.get("action").and_then(serde_json::Value::as_str) == Some("commit"))
        .map(|e| e.worker_id.clone())
        .collect();
    assert_eq!(commits, ["w-1"], "the work was checkpointed on the old worker before moving");
    let events = store.recent_events(20).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("Evacuated builder-01 from w-1 to w-2")), "{events:?}");
}

/// A worker whose disk is full takes no held agent back until its heartbeat reports room again.
#[tokio::test]
async fn an_evacuation_hold_waits_on_a_worker_short_of_disk() {
    let (_dir, sup, _link, store) = evac_world(&["w-1"], false).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let _w1 = hub.attach_with_load("w-1", andaime_proto::Capabilities::default(), crate::hub::Hub::disk(120 * 1024));
    store.set_run_paused(sup.run_id(), true).await.unwrap();
    assert_eq!(sup.evacuate_worker("w-1").await.unwrap().no_alternative, 1);
    let _w1 = hub.attach_with_load("w-1", andaime_proto::Capabilities::default(), crate::hub::Hub::disk(1024));
    assert!(sup.resume_evacuation_paused("w-1").await.unwrap().is_empty(), "a full worker takes no agent back");
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
    hub.beat("w-1", crate::hub::Hub::disk(120 * 1024));
    assert_eq!(sup.resume_evacuation_paused("w-1").await.unwrap(), ["builder-01"]);
    let row = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((row.state, row.paused_reason.as_str()), (AgentState::Idle, ""));
}

/// An agent held because a checkout could not start on a worker with no room goes on or moves
/// once a healthy worker has room, without a checkpoint (it never had a checkout there).
#[tokio::test]
async fn a_worker_capacity_hold_moves_to_a_healthy_worker_without_checkpointing() {
    let (_dir, sup, link, store) = evac_world(&["w-1"], false).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let _w1 = hub.attach_with_load("w-1", andaime_proto::Capabilities::default(), crate::hub::Hub::disk(1024));
    store.set_run_paused(sup.run_id(), true).await.unwrap();
    let reason = format!(
        "{}worker w-1 cannot take a checkout now (fs_full): No space left on device",
        crate::run::supervisor::WORKER_UNAVAILABLE_PREFIX
    );
    store.set_agent_hold("builder-01", AgentState::Paused, &reason).await.unwrap();
    link.add_online("w-2");
    let _w2 = hub.attach_with_load("w-2", andaime_proto::Capabilities::default(), crate::hub::Hub::disk(120 * 1024));
    assert_eq!(sup.resume_waiting_for_worker("w-2").await.unwrap(), ["builder-01"]);
    let moved = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(moved.worker_id.as_deref(), Some("w-2"));
    assert_eq!((moved.state, moved.paused_reason.as_str()), (AgentState::Idle, ""));
    assert!(link.execs.lock().unwrap().is_empty(), "there was no checkout to checkpoint");
}

/// Only agents held for want of a healthy alternative resume when the worker comes back; one
/// whose checkpoint failed stays paused for the owner, however it is held.
#[tokio::test]
async fn resuming_evacuation_paused_lifts_only_no_alternative_holds() {
    let (_dir, sup, _link, store) = evac_world(&["w-1"], false).await;
    let report = sup.evacuate_worker("w-1").await.unwrap();
    assert_eq!((report.moved, report.paused, report.no_alternative), (0, 1, 1), "{report:?}");
    let held = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(held.state, AgentState::Paused);
    assert_eq!(held.paused_reason, no_alternative_reason("w-1"));

    let run_id = store.current_run("demo").await.unwrap().id;
    store
        .ensure_configured_agent(andaime_store::NewAgent {
            id: "builder-02".into(),
            run_id,
            cluster: "build".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
    store.set_agent_work("builder-02", None, Some("w-1")).await.unwrap();
    let failed = checkpoint_failed_reason("w-1", "no space left on device");
    store.set_agent_hold("builder-02", AgentState::Paused, &failed).await.unwrap();

    // The worker is back and the run stays paused, so resuming starts no session.
    store.set_run_paused(run_id, true).await.unwrap();
    assert_eq!(sup.resume_evacuation_paused("w-1").await.unwrap(), ["builder-01"]);
    let row = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((row.state, row.paused_reason.as_str()), (AgentState::Idle, ""));
    let row = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((row.state, row.paused_reason.as_str()), (AgentState::Paused, failed.as_str()));
}

/// Two runs evacuating one worker at once must not send both agents to the same empty worker:
/// the destination is chosen again and taken under the hub's placement lock.
#[tokio::test]
async fn concurrent_evacuations_of_two_runs_do_not_share_one_target() {
    let (_dir, first, link, store) = evac_world(&["w-1", "w-2", "w-3"], false).await;
    let second = beside(&first, &link).await;
    let hub = Arc::clone(&first.inner.ctx.hub);
    hub.attach_supervisor(first.clone());
    hub.attach_supervisor(second.clone());
    // Paused runs carry their moved agents on no session, so both stay task-pinned.
    store.set_run_paused(first.run_id(), true).await.unwrap();
    store.set_run_paused(second.run_id(), true).await.unwrap();
    // The first run's checkpoint waits, so the second run's evacuation finishes first.
    *link.hangs.lock().unwrap() = "task/T-001";
    let one = tokio::spawn({
        let first = first.clone();
        async move { first.evacuate_worker("w-1").await.unwrap() }
    });
    let mut checkpointing = false;
    for _ in 0..500 {
        checkpointing = link.execs.lock().unwrap().iter().any(|e| {
            e.input.get("action").and_then(serde_json::Value::as_str) == Some("commit")
                && e.input.get("branch").and_then(serde_json::Value::as_str) == Some("task/T-001")
        });
        if checkpointing {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(checkpointing, "the first run's checkpoint did not begin");
    assert!(!one.is_finished(), "the first run waits in its checkpoint");

    let two = second.evacuate_worker("w-1").await.unwrap();
    assert_eq!(two.moved, 1, "{two:?}");
    let on = async |id: &str| store.agent(id).await.unwrap().unwrap().worker_id.unwrap();
    assert_eq!(on("shop_builder-01").await, "w-2", "the first free worker in order");

    link.goes_on.notify_one();
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), one).await.expect("no deadlock").unwrap();
    assert_eq!(report.moved, 1, "{report:?}");
    assert_eq!(on("builder-01").await, "w-3", "its target was checked again under the lock");
    assert_eq!(on("shop_builder-01").await, "w-2");
    first.stop_all().await;
    second.stop_all().await;
}

/// Leaving a worker that is gone chooses and takes the new worker under the hub's placement
/// lock, as placement and scaling do.
#[tokio::test]
async fn leaving_a_gone_worker_waits_for_the_hub_placement_lock() {
    let (_dir, sup, _link, store) = evac_world(&["w-1", "w-2"], false).await;
    sup.inner.ctx.repos.init("demo").await.unwrap();
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let held = hub.placing().await;
    let leaving = tokio::spawn({
        let sup = sup.clone();
        async move { sup.leave_gone("w-1", &BTreeSet::new()).await.unwrap() }
    });
    for _ in 0..50 {
        assert_eq!(
            store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(),
            Some("w-1"),
            "an agent moved while another holder had the placement lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(held);
    let left = tokio::time::timeout(std::time::Duration::from_secs(5), leaving).await.expect("no deadlock").unwrap();
    assert_eq!(left, ["builder-01"]);
    assert_eq!(store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-2"));
    sup.stop_all().await;
}
