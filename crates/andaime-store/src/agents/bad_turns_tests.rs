//! The counts of a run are those of its own agents.

use super::*;
use crate::agents::NewAgent;
use crate::agents::testkit::with_agent;

#[tokio::test]
async fn bad_turns_are_counted_by_kind_and_resolution() {
    let (_d, s, _) = with_agent().await;
    s.add_bad_turns("builder-01", vec![("lazy".into(), String::new()), ("lazy".into(), String::new())], "retry")
        .await
        .unwrap();
    s.add_bad_turns("builder-01", vec![("dropped".into(), "reset".into())], "parked").await.unwrap();
    let counts = s.bad_turn_counts("builder-01", 0).await.unwrap();
    assert_eq!(counts[0], BadTurnCount { kind: "lazy".into(), resolution: "retry".into(), n: 2 });
    assert_eq!(s.bad_turns_since(0).await.unwrap(), (3, 1));
    assert!(s.bad_turn_counts("builder-01", now_ms() + 1000).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_runs_bad_turns_add_up_its_agents_only() {
    let (_d, s, run) = with_agent().await;
    let other = NewAgent { id: "builder-02".into(), run_id: run, cluster: "build".into(), role: "builder".into() };
    s.upsert_agent(other).await.unwrap();
    s.add_bad_turns("builder-01", vec![("lazy".into(), String::new())], "retry").await.unwrap();
    s.add_bad_turns("builder-02", vec![("lazy".into(), String::new())], "parked").await.unwrap();
    s.add_bad_turns("builder-02", vec![("lazy".into(), String::new())], "retry").await.unwrap();
    s.add_bad_turns("ghost", vec![("lazy".into(), String::new())], "retry").await.unwrap();
    let counts = s.run_bad_turn_counts(run, 0).await.unwrap();
    assert_eq!(
        counts,
        [
            BadTurnCount { kind: "lazy".into(), resolution: "retry".into(), n: 2 },
            BadTurnCount { kind: "lazy".into(), resolution: "parked".into(), n: 1 },
        ],
        "an agent of no run of this project is left out"
    );
    assert!(s.run_bad_turn_counts(run + 1, 0).await.unwrap().is_empty());
    assert!(s.run_bad_turn_counts(run, now_ms() + 1000).await.unwrap().is_empty());
}
