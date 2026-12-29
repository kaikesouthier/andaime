//! Enough workers stay while the others are brought up to date.

use super::*;
use crate::hub::ops::Findings;
use crate::hub::testing::hub_with_worker;
use crate::hub::update::LIMITS;
use crate::hub::update::testkit::{connect, fill, first_is_done, fleet, rolling, step};
use andaime_proto::Capabilities;
use std::time::Duration;

#[tokio::test]
async fn a_worker_that_builds_its_image_is_waited_for_and_takes_no_agents() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let step = Step {
        worker: id.clone(),
        request: "wup_1".into(),
        phase: Phase::Check,
        drained_before: false,
        known: Findings::default(),
        sandboxes: true,
    };
    let attach = |sandbox: SandboxCaps| hub.attach(&id, Capabilities { sandbox, ..Capabilities::default() });
    assert!(hub.look_at_sandboxes(&step).is_none(), "offline: the health check says so");
    tokio::time::pause();
    let building =
        SandboxCaps { preparing: true, problem: Some("building the image".into()), ..SandboxCaps::default() };
    let _session = attach(building);
    let text = "Installed: gets its sandboxes ready (building the image)";
    assert!(matches!(hub.look_at_sandboxes(&step), Some(Next::Wait(t)) if t == text));
    tokio::time::advance(LIMITS.prepare - Duration::from_secs(1)).await;
    assert!(matches!(hub.look_at_sandboxes(&step), Some(Next::Wait(_))));
    tokio::time::advance(Duration::from_secs(1)).await;
    let late = hub.look_at_sandboxes(&step);
    assert!(matches!(late, Some(Next::Failed { reason, keep_drained: true }) if reason.contains("building the image")));

    // What will not mend itself is not waited for that long, nor what did not work before.
    let _session = attach(SandboxCaps { problem: Some("no Docker".into()), ..SandboxCaps::default() });
    assert!(matches!(hub.look_at_sandboxes(&step), Some(Next::Failed { .. })));
    assert!(hub.look_at_sandboxes(&Step { sandboxes: false, ..step.clone() }).is_none());
    let _session = attach(SandboxCaps { ready: true, ..SandboxCaps::default() });
    assert!(hub.look_at_sandboxes(&step).is_none());
    hub.store.close().await;
}

#[tokio::test]
async fn a_worker_offline_at_its_turn_gets_time_to_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let waiting = rolling(std::slice::from_ref(&id));
    let turn = async || {
        let mut it = waiting.clone();
        fill(&hub, &mut it).await;
        let worker = hub.rollout().await.unwrap().unwrap().workers.remove(0);
        (worker.state, worker.text)
    };
    // The clock runs while the store works: paused, it would leap to whatever is due next.
    let pass = async |time| {
        tokio::time::pause();
        tokio::time::advance(time).await;
        tokio::time::resume();
    };
    let offline = "Offline: waits for it to come back".to_owned();
    assert_eq!(turn().await, (WorkerUpdate::Waiting, offline.clone()));

    // Back in time, it has its turn, and the time starts anew the next time it is away.
    pass(LIMITS.away - Duration::from_secs(20)).await;
    assert_eq!(turn().await.0, WorkerUpdate::Waiting);
    connect(&hub, &id);
    assert_eq!(turn().await.0, WorkerUpdate::Updating);
    hub.conns().clear();
    pass(Duration::from_secs(21)).await;
    assert_eq!(turn().await, (WorkerUpdate::Waiting, offline));

    pass(LIMITS.away).await;
    assert_eq!(turn().await, (WorkerUpdate::Skipped, "Offline at its turn".into()));
    hub.store.close().await;
}

#[tokio::test]
async fn the_first_goes_alone_and_then_no_more_than_stay_at_work() {
    for (workers, at_once) in [(1, 0), (2, 1), (3, 1), (4, 2), (6, 3), (7, 3), (20, 10)] {
        let dir = tempfile::tempdir().unwrap();
        let (hub, ids) = fleet(dir.path(), workers).await;
        let mut it = rolling(&ids);
        assert_eq!(fill(&hub, &mut it).await, ids[..1], "{workers} workers: the first alone");
        first_is_done(&mut it);
        assert_eq!(fill(&hub, &mut it).await, ids[1..=at_once], "{workers} workers");
        hub.store.close().await;
    }
}

#[tokio::test]
async fn workers_that_take_no_work_do_not_count_as_staying() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, ids) = fleet(dir.path(), 7).await;
    // Drained: the first and the second. Offline: the last. Four are at work.
    hub.drain(&ids[0], true).await.unwrap();
    hub.drain(&ids[1], true).await.unwrap();
    hub.conns().remove(&ids[6]);
    let mut it = rolling(&ids);
    assert_eq!(fill(&hub, &mut it).await, [ids[2].clone()], "one at work proves more than a drained one");
    first_is_done(&mut it);
    // A drained one takes nothing away from the work.
    assert_eq!(fill(&hub, &mut it).await, [ids[3].clone(), ids[4].clone(), ids[0].clone()]);
    assert!(it.steps[2].drained_before);
    hub.store.close().await;
}

#[tokio::test]
async fn the_one_with_the_fewest_checks_goes_first() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, ids) = fleet(dir.path(), 4).await;
    let _two = [hub.keep(&ids[0]), hub.keep(&ids[0])];
    let _one = hub.keep(&ids[1]);
    let mut it = rolling(&ids);
    assert_eq!(fill(&hub, &mut it).await, [ids[2].clone()]);
    first_is_done(&mut it);
    assert_eq!(fill(&hub, &mut it).await, [ids[3].clone(), ids[1].clone()]);
    hub.store.close().await;
}

/// Two of four are offline once the checks of the second have ended: with it gone as well,
/// nobody would be at work.
#[tokio::test]
async fn a_worker_stays_until_enough_others_are_at_work() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, ids) = fleet(dir.path(), 4).await;
    let mut it = rolling(&ids);
    it.steps = vec![step(&ids[0], Phase::Download), step(&ids[1], Phase::Checks)];
    hub.conns().retain(|id, _| ids[..2].contains(id));
    let look = async || hub.look_at(&it.steps[1], &it, false).await.unwrap();
    assert!(matches!(look().await, Next::Wait(t) if t == "Waits until more workers are at work"));
    connect(&hub, &ids[2]);
    connect(&hub, &ids[3]);
    assert!(matches!(look().await, Next::Phase(Phase::Finish)));
    hub.store.close().await;
}
