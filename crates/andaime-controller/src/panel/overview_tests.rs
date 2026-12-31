//! When the Overview is pushed, and that all who watch it share one.

use super::*;
use crate::run::live_rpc::tests::Rig;

#[test]
fn a_question_or_a_run_change_pushes_the_overview_at_once_and_the_rest_waits() {
    let start = Instant::now();
    let ms = |n: u64| start + Duration::from_millis(n);
    let mut o = OverviewPushes::new(start, false);
    assert!(o.due(start), "the first one");
    o.pushed(start, Some(start));
    assert!(!o.due(ms(60_000)), "nothing changed");

    o.change(ms(100));
    assert!(!o.due(ms(1999)) && o.due(ms(2000)), "a heartbeat waits its turn");
    o.urgent(ms(200));
    assert!(!o.due(ms(499)) && o.due(ms(500)), "a question does not");
    o.pushed(ms(500), Some(ms(500)));
    o.urgent(ms(1500));
    assert!(o.due(ms(1500)));

    // What changed after the shared copy was built is still to be sent.
    o.pushed(ms(1500), Some(ms(1500)));
    o.change(ms(3600));
    o.pushed(ms(3700), Some(ms(3000)));
    assert!(!o.due(ms(5699)) && o.due(ms(5700)));
    // And so is one that could not be built.
    o.pushed(ms(5700), None);
    assert!(!o.due(ms(7699)) && o.due(ms(7700)));
}

#[test]
fn a_hidden_panel_gets_the_overview_every_30_s_and_at_once_when_it_is_seen_again() {
    let start = Instant::now();
    let ms = |n: u64| start + Duration::from_millis(n);
    let mut o = OverviewPushes::new(start, false);
    o.pushed(start, Some(start));
    o.set_hidden(ms(100), true);
    o.change(ms(200));
    o.urgent(ms(300));
    assert!(!o.due(ms(30_099)) && o.due(ms(30_100)), "even a question waits: nobody is there to answer");
    o.pushed(ms(30_100), Some(ms(30_100)));
    o.urgent(ms(30_200));
    assert!(!o.due(ms(60_099)));

    o.set_hidden(ms(40_000), false);
    assert!(o.due(ms(40_000)));
    o.pushed(ms(40_000), Some(ms(40_000)));
    o.urgent(ms(40_100));
    assert!(o.due(ms(40_500)), "and from then on as before");
}

/// Every open tab built its own Overview, a dozen queries each, for every change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_live_sockets_of_a_project_share_one_built_overview() {
    let rig = Rig::start(true).await;
    let cache = Arc::new(OverviewCache::default());
    let mut tabs = tokio::task::JoinSet::new();
    for n in 0..10 {
        let (cache, state) = (Arc::clone(&cache), rig.state.clone());
        let via = if n == 0 { Via::Bearer } else { Via::Cookie };
        tabs.spawn(async move {
            let (at, data) =
                cache.get(&state, "demo", false, (via, GlobalRole::Admin, None), None, OVERVIEW_LIFE).await.unwrap();
            assert_eq!(data.controller.signed_in, signed_in(via), "each caller's own");
            at
        });
    }
    let built: std::collections::HashSet<Instant> = tabs.join_all().await.into_iter().collect();
    assert_eq!(built.len(), 1, "one build for ten tabs");

    let asked = Instant::now();
    let admin = (Via::Cookie, GlobalRole::Admin, None);
    let (at, _) = cache.get(&rig.state, "demo", false, admin, Some(asked), OVERVIEW_LIFE).await.unwrap();
    assert!(at >= asked, "a change that does not wait is in the copy");
    tokio::time::sleep(OVERVIEW_LIFE).await;
    let (rare, _) = cache.get(&rig.state, "demo", false, admin, None, HIDDEN_OVERVIEW_LIFE).await.unwrap();
    assert_eq!(rare, at, "a hidden panel does with an older one");
    let (later, _) = cache.get(&rig.state, "demo", false, admin, None, OVERVIEW_LIFE).await.unwrap();
    assert!(later > at, "a copy is shared for a second only");
    rig.shutdown.cancel();
}

/// One copy serves every caller, so what a member may not see must be cut from it each time.
#[tokio::test]
async fn a_shared_overview_keeps_the_machines_events_from_a_projects_member() {
    let rig = Rig::start(true).await;
    rig.state
        .store
        .add_event(andaime_store::NewEvent {
            level: andaime_store::Level::Warn,
            kind: "worker",
            subject: "w-01".into(),
            title: "Worker w-01 went offline".into(),
            detail: "from 192.0.2.7".into(),
            link: "fleet",
        })
        .await
        .unwrap();
    let cache = OverviewCache::default();
    let mut seen = Vec::new();
    for role in [GlobalRole::Admin, GlobalRole::Member, GlobalRole::Admin] {
        let (_, data) =
            cache.get(&rig.state, "demo", false, (Via::Cookie, role, None), None, OVERVIEW_LIFE).await.unwrap();
        seen.push(serde_json::to_string(&data).unwrap().contains("192.0.2.7"));
    }
    assert_eq!(seen, [true, false, true]);
    rig.shutdown.cancel();
}

/// One shared copy serves every caller: a project Viewer keeps the pages' shots, not the machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_overview_keeps_shots_for_a_project_viewer() {
    let rig = Rig::start(true).await;
    crate::run::live_rpc::tests::seed_shot(&rig.state.store).await;
    let cache = OverviewCache::default();
    for (caller, shots, why) in [
        ((Via::Cookie, GlobalRole::Admin, None), 1, "the machine's own see everything"),
        ((Via::Cookie, GlobalRole::Member, Some(ProjectRole::Viewer)), 1, "a project Viewer reads its agents"),
        ((Via::Cookie, GlobalRole::Member, None), 0, "a Member outside the project reads no agent"),
    ] {
        let (_, data) = cache.get(&rig.state, "demo", false, caller, None, OVERVIEW_LIFE).await.unwrap();
        assert_eq!(data.shots.len(), shots, "{why}");
    }
    rig.shutdown.cancel();
}
