//! Workers under memory or processor pressure take no new agents that build, but keep their
//! light seats.

use super::*;
use crate::run::supervisor::placement::testkit::evac_world;
use andaime_agent::{Playbook, Role};
use andaime_proto::{Capabilities, Load};
use std::sync::Arc;

fn cluster(id: &str, role: Role) -> Cluster {
    Cluster {
        id: id.into(),
        role,
        agents: 1,
        playbook: Playbook { name: id.into(), text: String::new() },
        network_profile: "open".into(),
    }
}

fn worker(slots: u32, cpus: u32, memory_mb: u64) -> Capabilities {
    Capabilities { cpus, memory_mb, slots, ..Capabilities::default() }
}

#[tokio::test]
async fn a_pressured_worker_advertises_no_room_for_builders_but_keeps_light_seats() {
    let clusters = [cluster("build", Role::Builder), cluster("research", Role::Researcher)];
    for (what, load) in [
        ("memory over three quarters", Load { load_avg_1m: 1.0, memory_used_mb: 24_000, ..Load::default() }),
        ("load over twice its processors", Load { load_avg_1m: 17.0, memory_used_mb: 8_000, ..Load::default() }),
    ] {
        let (_dir, sup, _link, _store) = evac_world(&["w-1", "w-2"], false).await;
        let hub = Arc::clone(&sup.inner.ctx.hub);
        let _pressured = hub.attach_with_load("w-1", worker(4, 8, 28_000), load);
        let _healthy = hub.attach_with_load(
            "w-2",
            worker(4, 8, 28_000),
            Load { load_avg_1m: 1.0, memory_used_mb: 8_000, ..Load::default() },
        );
        let head = sup.cluster_headrooms(&clusters).await.unwrap();
        assert_eq!(head.rooms.get("w-1"), Some(&0), "{what}: free room");
        assert_eq!(head.unused.get("w-1"), Some(&0), "{what}: no unclaimed place for builders either");
        assert_eq!(head.light_rooms.get("w-1"), Some(&(4 * LIGHT_PER_ROOM)), "{what}: light seats stay");
        assert_eq!(head.rooms.get("w-2"), Some(&4), "{what}: the healthy worker keeps its room");
        assert_eq!(head.unused.get("w-2"), Some(&4));
        assert_eq!(head.light_rooms.get("w-2"), Some(&(4 * LIGHT_PER_ROOM)));
        assert_eq!(head.room_for("build", false), 4, "{what}: builders only see the healthy worker");
        assert_eq!(head.room_for("research", true), 2 * 4 * LIGHT_PER_ROOM, "{what}: light work still places");
        assert!(
            head.cluster_workers.get("research").is_some_and(|ws| ws.iter().any(|w| w == "w-1")),
            "{what}: a light cluster still reaches the pressured worker"
        );
    }
}

/// No heartbeat data, or readings whose machine size is unknown, leave headroom as before.
#[tokio::test]
async fn unknown_metrics_leave_worker_room_as_before() {
    let clusters = [cluster("build", Role::Builder)];
    for (what, caps, load) in [
        ("no heartbeat load yet", worker(4, 8, 28_000), Load::default()),
        (
            "no total memory or processors known",
            worker(4, 0, 0),
            Load { load_avg_1m: 17.0, memory_used_mb: 24_000, ..Load::default() },
        ),
        ("exactly three quarters of memory", worker(4, 8, 28_000), Load { memory_used_mb: 21_000, ..Load::default() }),
        ("exactly twice the processors", worker(4, 8, 28_000), Load { load_avg_1m: 16.0, ..Load::default() }),
    ] {
        let (_dir, sup, _link, _store) = evac_world(&["w-1"], false).await;
        let hub = Arc::clone(&sup.inner.ctx.hub);
        let _only = hub.attach_with_load("w-1", caps, load);
        let head = sup.cluster_headrooms(&clusters).await.unwrap();
        assert_eq!(head.rooms.get("w-1"), Some(&3), "{what}: capacity 4 minus the builder on it");
        assert_eq!(head.unused.get("w-1"), Some(&4), "{what}");
        assert_eq!(head.light_rooms.get("w-1"), Some(&(4 * LIGHT_PER_ROOM)), "{what}");
        assert_eq!(head.room_for("build", false), 3, "{what}");
    }
}

/// A worker short of disk advertises no room for new agents, light ones included.
#[tokio::test]
async fn a_worker_short_of_disk_advertises_no_room_for_new_agents() {
    let clusters = [cluster("build", Role::Builder), cluster("research", Role::Researcher)];
    let (_dir, sup, _link, _store) = evac_world(&["w-1"], false).await;
    let hub = Arc::clone(&sup.inner.ctx.hub);
    let short = Load { disk_free_mb: 1024, disk_total_mb: 200 * 1024, ..Load::default() };
    let _only = hub.attach_with_load("w-1", worker(4, 8, 28_000), short);
    let head = sup.cluster_headrooms(&clusters).await.unwrap();
    assert_eq!(
        (head.rooms.get("w-1"), head.light_rooms.get("w-1"), head.unused.get("w-1")),
        (Some(&0), Some(&0), Some(&0)),
        "a full disk takes no new agent of any kind"
    );
    assert_eq!(head.room_for("build", true), 0, "light work waits too");
}
