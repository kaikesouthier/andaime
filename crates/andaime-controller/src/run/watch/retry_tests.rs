//! What is tried again, and after how long.

use super::*;
use crate::run::plan::testkit::Kit;
use crate::run::watch::rules::Rule;
use serde_json::json;

#[test]
fn automatic_retries_lift_transient_pauses_only_and_back_off() {
    assert!(auto_retry_eligible(&format!("{}: 61 turns without a file change", Rule::Stalled.label())));
    assert!(auto_retry_eligible(&format!("{}: same shell error", Rule::RepeatedError.label())));
    assert!(auto_retry_eligible("2 bad attempts in a row; the last: context overflow"));
    assert!(auto_retry_eligible("could not start on T-001: no worker online"));
    assert!(!auto_retry_eligible("Paused by the owner."));
    assert!(!auto_retry_eligible("Stopped by the owner."));
    assert!(!auto_retry_eligible("The owner paused the cluster."));
    assert!(auto_retry_eligible("overseer: T-3887 changes the same files"), "the overseer's pauses end too");
    assert!(!auto_retry_eligible("Restarting from its checkpoint."));
    assert!(
        !auto_retry_eligible(&format!("{EVACUATION_PAUSED_PREFIX}w-1: no healthy alternative worker can take it")),
        "a worker evacuation hold is the supervisor's to lift"
    );
    assert!(!auto_retry_eligible(&format!("{EVACUATION_PAUSED_PREFIX}w-1: checkpoint failed: timeout")));
    assert!(
        !auto_retry_eligible(&format!("{WORKER_UNAVAILABLE_PREFIX}worker w-1 cannot take a checkout now")),
        "a worker capacity hold is the supervisor's to lift"
    );
    assert!(auto_retry_eligible("used 200 turns without finishing"), "an older version paused for it");
    assert!(!auto_retry_eligible("  "));

    let mut retry = AutoRetry::default();
    assert_eq!(retry.wait("builder-03", "the same tool error"), AUTO_RETRY_FIRST);
    assert_eq!(retry.wait("builder-03", "overseer: wait for T-3887"), PAUSE);
    for (attempts, expected) in [(1, 20 * 60), (2, 40 * 60), (3, 60 * 60), (9, 60 * 60)] {
        retry.attempts.insert("builder-03".into(), attempts);
        assert_eq!(
            retry.wait("builder-03", "the same tool error"),
            Duration::from_secs(expected),
            "after {attempts} retries"
        );
    }
}

/// Each update of the controller had begun the 45 minutes anew.
#[tokio::test]
async fn a_pause_ends_on_time_although_the_controller_restarted() {
    let kit = Kit::new().await;
    kit.add_agent("builder-08").await;
    let store = &kit.ctx.store;
    store.set_agent_hold("builder-08", AgentState::Paused, &format!("{PAUSED_BY} it stands still")).await.unwrap();
    let control = Arc::clone(&kit.control) as Arc<dyn AgentControl>;
    // A watch that just started, as after a restart.
    retry_paused(&kit.ctx, &control, &mut AutoRetry::default()).await;
    assert!(kit.control.calls().is_empty(), "it was paused just now");
    let long_ago = now_ms() - i64::try_from(PAUSE.as_millis()).unwrap() - 1;
    store.set_agent_data("builder-08", "paused_at", &json!(long_ago)).await.unwrap();
    retry_paused(&kit.ctx, &control, &mut AutoRetry::default()).await;
    let calls = kit.control.calls();
    assert_eq!(calls[0], "resume builder-08");
    assert!(calls[1].contains("Its pause is over"), "{calls:?}");
}

/// A worker evacuation hold waits for the supervisor's recovery, however long it lasts.
#[tokio::test]
async fn an_evacuation_paused_agent_is_not_retried_past_the_cooldown() {
    let kit = Kit::new().await;
    kit.add_agent("builder-08").await;
    kit.add_agent("builder-09").await;
    let store = &kit.ctx.store;
    let transient = format!("{}: 61 turns without a file change", Rule::Stalled.label());
    let held = format!("{EVACUATION_PAUSED_PREFIX}w-1: no healthy alternative worker can take it");
    store.set_agent_hold("builder-08", AgentState::Paused, &transient).await.unwrap();
    store.set_agent_hold("builder-09", AgentState::Paused, &held).await.unwrap();
    let long_ago = now_ms() - i64::try_from(AUTO_RETRY_FIRST.as_millis()).unwrap() - 1;
    for agent in ["builder-08", "builder-09"] {
        store.set_agent_data(agent, "paused_at", &json!(long_ago)).await.unwrap();
    }
    let control = Arc::clone(&kit.control) as Arc<dyn AgentControl>;
    retry_paused(&kit.ctx, &control, &mut AutoRetry::default()).await;
    let calls = kit.control.calls();
    assert!(calls.iter().any(|call| call == "resume builder-08"), "a transient pause still ends: {calls:?}");
    assert!(
        !calls.iter().any(|call| call.contains("builder-09")),
        "an evacuation-paused agent is not resumed or messaged: {calls:?}"
    );
}
