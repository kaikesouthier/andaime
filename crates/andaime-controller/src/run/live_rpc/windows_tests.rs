//! A window gets what is new, and outlives a read that fails.

use super::*;
use crate::auth::Via;
use crate::run::live_rpc::testkit::{Rig, enroll, entry_seqs, frame, principal_with, stored};
use crate::run::window::{demo_transcript, demo_worker_window};
use andaime_core::ChatMessage;
use andaime_store::AgentState;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_subscription_pushes_deltas_resets_on_a_new_session_and_unsubscribes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let state = &rig.state;
    let owner = principal_with(state, Via::Bearer).await;
    let s = &rig.store;
    let mut subs = Subscriptions::new();

    let initial =
        frame(&subs.subscribe(state, false, &owner, "demo", "win-1".into(), "agent", Some("builder-01".into())).await);
    assert_eq!(initial["type"], "transcript");
    assert_eq!(initial["id"], "win-1");
    assert_eq!(initial["data"]["agent"], "builder-01");
    assert_eq!(entry_seqs(&initial), [-1, 0], "the full transcript comes first");
    assert!(!subs.is_empty());

    s.put_message("builder-01", 1, 1, &stored(&ChatMessage::assistant_text("one")), Some("qwen")).await.unwrap();
    subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
    let delta = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
    assert_eq!(delta["type"], "transcript");
    assert_eq!(entry_seqs(&delta), [1], "only entries after the last seq");
    assert!(subs.refresh_due(state, false, &owner, Instant::now()).await.is_empty(), "an unchanged window is not sent");

    s.put_message("builder-01", 1, 2, &stored(&ChatMessage::assistant_text("two")), Some("qwen")).await.unwrap();
    subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
    let delta = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
    assert_eq!(entry_seqs(&delta), [2]);

    let session = s
        .start_agent_session(
            "builder-01",
            "task",
            None,
            &serde_json::to_string(&ChatMessage::user_text("new packet")).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(session, 2);
    s.put_message("builder-01", session, 1, &stored(&ChatMessage::assistant_text("fresh")), Some("qwen"))
        .await
        .unwrap();
    subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
    let reset = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
    assert_eq!(reset["data"]["session"], 2);
    assert_eq!(entry_seqs(&reset), [-1, 0, 1], "a new session starts with the full transcript");

    s.put_message("builder-01", session, 2, &stored(&ChatMessage::assistant_text("fresh again")), Some("qwen"))
        .await
        .unwrap();
    subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
    let delta = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
    assert_eq!(entry_seqs(&delta), [2], "the cursor restarted with the new session");

    subs.unsubscribe("win-1");
    subs.unsubscribe("never-subscribed");
    assert!(subs.is_empty());
    subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
    assert!(subs.refresh_due(state, false, &owner, Instant::now()).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thinking_agent_pushes_live_turn_changes_without_an_event() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let state = &rig.state;
    let owner = principal_with(state, Via::Bearer).await;
    let s = &rig.store;
    s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();
    let mut subs = Subscriptions::new();
    let initial =
        frame(&subs.subscribe(state, false, &owner, "demo", "live".into(), "agent", Some("builder-01".into())).await);
    assert_eq!(initial["data"]["state"], "thinking");
    assert_eq!(initial["data"]["live"], Value::Null);

    let slot = rig.ctx.as_ref().unwrap().live.slot("builder-01").unwrap();
    crate::run::live::start(&slot, 1, 1234);
    crate::run::live::apply(&slot, 1, &andaime_core::StreamEvent::TextDelta { text: "working".into() });
    let second = Duration::from_secs(1);
    let mut now = Instant::now() + second;
    let frames = subs.refresh_due(state, false, &owner, now).await;
    assert_eq!(frames.len(), 1);
    let live = frame(&frames[0]);
    assert_eq!(live["data"]["live"]["text"], "working");
    assert!(entry_seqs(&live).is_empty(), "no stored entries changed");
    now += second;
    assert!(subs.refresh_due(state, false, &owner, now).await.is_empty(), "an unchanged live turn is not repeated");

    crate::run::live::apply(&slot, 1, &andaime_core::StreamEvent::TextDelta { text: " more".into() });
    assert!(
        subs.refresh_due(state, false, &owner, now + second / 2).await.is_empty(),
        "the turn in flight goes out once a second, not with every word"
    );
    now += second;
    let frames = subs.refresh_due(state, false, &owner, now).await;
    assert_eq!(frames.len(), 1);
    assert_eq!(frame(&frames[0])["data"]["live"]["text"], "working more");

    s.put_message("builder-01", 1, 1, &stored(&ChatMessage::assistant_text("stored")), Some("qwen")).await.unwrap();
    now += second;
    let frames = subs.refresh_due(state, false, &owner, now).await;
    assert_eq!(frames.len(), 1);
    assert_eq!(entry_seqs(&frame(&frames[0])), [1]);
    now += second;
    assert!(
        subs.refresh_due(state, false, &owner, now).await.is_empty(),
        "a stored entry's delta is not followed by an empty push while still thinking"
    );
}

/// One failed read ended an agent's or a worker's window: it stood still until reopened. It
/// stays subscribed, is told once, is read again after growing waits, and gets the first good
/// read whether or not anything changed, which clears its error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_outlives_failed_reads_and_gets_the_next_good_one() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    enroll(&rig.store, "w-01").await;
    // The same project on a store that answers nothing.
    let failing = Rig::start(true).await;
    failing.break_store().await;
    let owner = principal_with(&rig.state, Via::Bearer).await;
    let (good, bad) = (&rig.state, &failing.state);
    let kinds = |frames: &[String]| {
        let mut kinds: Vec<String> = frames.iter().map(|f| frame(f)["type"].as_str().unwrap().to_owned()).collect();
        kinds.sort();
        kinds
    };

    let mut subs = Subscriptions::new();
    subs.subscribe(good, false, &owner, "demo", "a".into(), "agent", Some("builder-01".into())).await;
    subs.subscribe(good, false, &owner, "demo", "w".into(), "worker", Some("w-01".into())).await;
    subs.mark_all_dirty();
    let start = Instant::now();
    let ms = |n: u64| start + Duration::from_millis(n);
    let told = subs.refresh_due(bad, false, &owner, ms(0)).await;
    assert_eq!(kinds(&told), ["subscription_error", "subscription_error"]);
    assert!(told.iter().all(|f| frame(f)["status"] == 500), "{told:?}");
    assert!(subs.refresh_due(good, false, &owner, ms(900)).await.is_empty(), "it waits a second first");
    assert!(subs.refresh_due(bad, false, &owner, ms(1000)).await.is_empty(), "the window knows already");
    assert!(subs.refresh_due(good, false, &owner, ms(2900)).await.is_empty(), "then two");
    let back = subs.refresh_due(good, false, &owner, ms(3000)).await;
    assert_eq!(kinds(&back), ["transcript", "worker_window"], "unchanged, and sent all the same");

    // One opened while the store fails is filled as soon as it answers.
    let mut subs = Subscriptions::new();
    let refused =
        frame(&subs.subscribe(bad, false, &owner, "demo", "a".into(), "agent", Some("builder-01".into())).await);
    assert_eq!((refused["type"].as_str(), refused["status"].as_u64()), (Some("subscription_error"), Some(500)));
    let filled = subs.refresh_due(good, false, &owner, Instant::now() + RETRY_FIRST).await;
    assert_eq!(kinds(&filled), ["transcript"]);
    assert_eq!(entry_seqs(&frame(&filled[0])), [-1, 0], "from the start");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_subscriptions_push_on_events_and_demo_matches_http() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let state = &rig.state;
    let owner = principal_with(state, Via::Bearer).await;
    let mut subs = Subscriptions::new();
    let error = frame(&subs.subscribe(state, false, &owner, "demo", "bad".into(), "worker", Some("w-99".into())).await);
    assert_eq!((error["type"].as_str(), error["status"].as_u64()), (Some("subscription_error"), Some(404)));
    assert!(subs.is_empty(), "a failed subscribe is not kept");

    let initial =
        frame(&subs.subscribe(state, true, &owner, "demo", "demo-worker".into(), "worker", Some("w-01".into())).await);
    assert_eq!((initial["type"].as_str(), initial["data"]["name"].as_str()), (Some("worker_window"), Some("metal-01")));
    let missing =
        frame(&subs.subscribe(state, true, &owner, "demo", "bad-demo".into(), "worker", Some("w-99".into())).await);
    assert_eq!((missing["type"].as_str(), missing["status"].as_u64()), (Some("subscription_error"), Some(404)));

    let demo_agent =
        frame(&subs.subscribe(state, true, &owner, "demo", "demo-agent".into(), "agent", Some("anyone".into())).await);
    assert_eq!(demo_agent["type"], "transcript");
    assert_eq!(demo_agent["data"]["agent"], "anyone");
    assert_eq!(serde_json::to_value(demo_transcript("anyone", None).unwrap().0).unwrap()["agent"], "anyone");
    assert_eq!(serde_json::to_value(demo_worker_window("w-01").unwrap()).unwrap()["name"], "metal-01");

    enroll(&rig.store, "w-01").await;
    let mut live_subs = Subscriptions::new();
    let w =
        frame(&live_subs.subscribe(state, false, &owner, "demo", "worker".into(), "worker", Some("w-01".into())).await);
    assert_eq!(w["type"], "worker_window");
    assert_eq!(w["data"]["agents"], json!([]));
    live_subs.workers_changed();
    assert!(
        live_subs.refresh_due(state, false, &owner, Instant::now()).await.is_empty(),
        "unchanged worker window is not repeated"
    );
    live_subs.unsubscribe("worker");
    assert!(live_subs.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriptions_are_capped_per_socket() {
    let rig = Rig::start(false).await;
    let owner = principal_with(&rig.state, Via::Bearer).await;
    let mut subs = Subscriptions::new();
    for n in 0..MAX_SUBSCRIPTIONS {
        let frame = frame(
            &subs.subscribe(&rig.state, true, &owner, "demo", format!("win-{n}"), "agent", Some("anyone".into())).await,
        );
        assert_eq!(frame["type"], "transcript", "subscription {n}");
    }
    let over =
        frame(&subs.subscribe(&rig.state, true, &owner, "demo", "over".into(), "agent", Some("anyone".into())).await);
    assert_eq!((over["type"].as_str(), over["status"].as_u64()), (Some("subscription_error"), Some(429)));
    let replaced =
        frame(&subs.subscribe(&rig.state, true, &owner, "demo", "win-0".into(), "agent", Some("anyone".into())).await);
    assert_eq!(replaced["type"], "transcript", "reusing a key does not need another slot");
}
