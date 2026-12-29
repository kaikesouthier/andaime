//! The switch that turns attempts side by side off.

use super::testkit::fixture;

#[tokio::test]
async fn parallel_off_meta_round_trips() {
    let (_d, s, run, _gate) = fixture().await;
    assert!(!s.gate_parallel_off(run).await.unwrap());
    s.set_gate_parallel_off(run, true).await.unwrap();
    assert!(s.gate_parallel_off(run).await.unwrap());
    s.set_gate_parallel_off(run, false).await.unwrap();
    assert!(!s.gate_parallel_off(run).await.unwrap());
}
