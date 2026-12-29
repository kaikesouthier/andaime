//! What others wait for gets an agent of its own also when the model's line is long.

use super::*;

/// One cluster, everybody at work, with five runnable tasks of which `urgent` are awaited by others.
fn all_at_work(urgent: u32) -> ScaleView {
    let mut build = cluster("build", 2, 2, 0, 5);
    build.urgent = urgent;
    view(vec![build], Vec::new(), 2, 2)
}

fn wide() -> PoolSettings {
    PoolSettings { max_extra: 8, max_extra_per_cluster: 8, step: 8, ..pool() }
}

fn planned(v: &ScaleView) -> (usize, Option<&'static str>) {
    let plan = plan_scale(v, &wide(), Instant::now(), &mut ScaleState::default());
    (plan.create.len(), up_reason(&plan, "build"))
}

#[test]
fn urgent_work_gets_an_agent_while_everybody_waits_for_the_model() {
    let long_line = |mut v: ScaleView| {
        v.capacity.waiting = 90;
        v.capacity.longest_wait_ms = 400_000;
        v
    };
    assert_eq!(planned(&long_line(all_at_work(0))), (0, Some("provider_queue")));
    assert_eq!(planned(&long_line(all_at_work(2))), (2, Some("urgent")), "only those, not all five");

    let mut free = long_line(all_at_work(2));
    free.clusters[0].idle = 1;
    assert_eq!(planned(&free), (1, Some("urgent")), "the free one takes the other");
}

#[test]
fn urgent_work_gets_an_agent_past_full_streams_and_a_full_gate() {
    let mut streams = all_at_work(1);
    streams.active_worker_agents = 10_000;
    assert_eq!(planned(&streams), (1, Some("urgent")));
    let mut gate = all_at_work(1);
    gate.gate_saturated = true;
    assert_eq!(planned(&gate), (1, Some("urgent")));
    gate.clusters[0].urgent = 0;
    assert_eq!(planned(&gate), (0, Some("gate_backpressure")));
}

#[test]
fn urgent_work_gets_an_agent_where_many_sit_and_few_commands_run() {
    let mut full = all_at_work(1);
    full.worker_headroom.rooms.insert("w-1".into(), 0);
    assert_eq!(planned(&full), (1, Some("urgent")), "the seats are taken by agents that wait");
    full.worker_headroom.unused.insert("w-1".into(), 0);
    assert_eq!(planned(&full), (0, Some("no_worker_headroom")), "here the commands take all of it");
    full.worker_headroom.unused.insert("w-1".into(), 5);
    full.clusters[0].urgent = 0;
    assert_eq!(planned(&full), (0, Some("no_worker_headroom")), "what nobody waits for has to wait for a seat");
}

#[test]
fn urgent_work_goes_past_no_limit_of_money_room_or_number() {
    let held = |change: fn(&mut ScaleView)| {
        let mut v = all_at_work(3);
        v.capacity.waiting = 90;
        change(&mut v);
        planned(&v)
    };
    assert_eq!(held(|v| v.capacity.spend = SpendState::Capped), (0, Some("provider_capped")));
    assert_eq!(held(|v| v.capacity.available = false), (0, Some("no_worker_model")));
    assert_eq!(held(|v| v.worker_headroom.unused.clear()), (0, Some("no_worker_headroom")));
    assert_eq!(held(|v| v.clusters[0].extras = 8), (0, Some("per_cluster_cap")));
    assert_eq!(held(|v| v.cluster_paused.extend(["build".into()])), (0, Some("cluster_paused")));
}
