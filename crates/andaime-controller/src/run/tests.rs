use super::*;
use std::time::Duration;

fn capacity(streams: u32) -> Capacity {
    Capacity {
        available: true,
        spend: SpendState::Normal,
        budgeted: false,
        streams,
        in_use: 0,
        waiting: 0,
        longest_wait_ms: 0,
    }
}

#[test]
fn capacity_ceiling_and_congestion_guard_streams() {
    let cap = capacity(4);
    assert_eq!(cap.agent_ceiling(), 8, "2 agents per stream");
    assert_eq!(capacity(u32::MAX).agent_ceiling(), u32::MAX, "the ceiling saturates");
    assert!(!cap.congested(Duration::from_millis(60_000)));

    let no_streams = capacity(0);
    assert!(no_streams.congested(Duration::from_millis(60_000)));
    assert!(no_streams.congested(Duration::from_millis(0)), "no streams is always congested");

    let queue = Capacity { waiting: 4, ..capacity(4) };
    assert!(queue.congested(Duration::from_millis(60_000)));
    assert!(!Capacity { waiting: 3, ..capacity(4) }.congested(Duration::from_millis(60_000)));

    let slow = Capacity { longest_wait_ms: 60_000, ..capacity(4) };
    assert!(slow.congested(Duration::from_millis(60_000)), "at the threshold");
    assert!(!slow.congested(Duration::from_millis(60_001)), "just below the threshold");
    assert!(!slow.congested(Duration::from_millis(0)), "0 disables the wait-time rule");
    assert!(queue.congested(Duration::from_millis(0)), "0 keeps the queue-depth rule");
}
