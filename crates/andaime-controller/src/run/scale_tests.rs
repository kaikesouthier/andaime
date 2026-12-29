use super::*;
use crate::run::SpendState;

#[path = "scale_tests/urgent.rs"]
mod urgent;

fn cluster(name: &str, configured: u32, agents: u32, idle: u32, runnable: u32) -> ClusterDemand {
    ClusterDemand {
        cluster: name.into(),
        configured,
        agents,
        idle,
        movable: 0,
        ready: runnable,
        runnable,
        urgent: 0,
        blocked: 0,
        running: 0,
        waiting: 0,
        sent_back: 0,
        gate: 0,
        gate_bound: 0,
        waiting_soon: 0,
        paused: 0,
        idle_pinned: 0,
        idle_unplaced: 0,
        deferred_gate: 0,
        extras: 0,
        retired: 0,
    }
}

fn extra(id: &str, cluster: &str, retired: bool) -> ExtraAgent {
    ExtraAgent { id: id.into(), cluster: cluster.into(), retired, idle: !retired, pinned: false, updated_at: 0 }
}

fn healthy(streams: u32) -> Capacity {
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

fn view(clusters: Vec<ClusterDemand>, extras: Vec<ExtraAgent>, active: u32, base: u32) -> ScaleView {
    let mut rooms = BTreeMap::new();
    rooms.insert("w-1".to_owned(), 5);
    let cluster_workers =
        clusters.iter().map(|c| (c.cluster.clone(), vec!["w-1".to_owned()])).collect::<BTreeMap<_, _>>();
    ScaleView {
        clusters,
        extras,
        cluster_paused: BTreeSet::new(),
        worker_headroom: WorkerHeadroom { light_rooms: rooms.clone(), unused: rooms.clone(), rooms, cluster_workers },
        capacity: healthy(4),
        active_worker_agents: active,
        at_work: active,
        base_total: base,
        gate_saturated: false,
        light: BTreeSet::new(),
        now_ms: 1_000_000,
    }
}

fn pool() -> PoolSettings {
    PoolSettings::default()
}

fn up_reason(plan: &ScalePlan, cluster: &str) -> Option<&'static str> {
    plan.decisions.iter().find(|d| d.cluster == cluster && d.direction == "up").map(|d| d.reason)
}

fn down_reason(plan: &ScalePlan, cluster: &str) -> Option<&'static str> {
    plan.decisions.iter().find(|d| d.cluster == cluster && d.direction == "down").map(|d| d.reason)
}

#[test]
fn scale_up_only_for_shortage_up_to_step_and_caps() {
    let mut p = pool();
    p.max_extra = 8;
    p.max_extra_per_cluster = 2;
    p.step = 1;
    let mut v = view(vec![cluster("build", 1, 1, 1, 3)], Vec::new(), 1, 1);
    let mut state = ScaleState::default();
    let now = Instant::now();

    let first = plan_scale(&v, &p, now, &mut state);
    assert_eq!(first.create.len(), 1);
    assert!(first.reactivate.is_empty() && first.retire.is_empty());
    assert_eq!(up_reason(&first, "build"), Some("shortage"));
    assert_eq!(first.decisions.iter().find(|d| d.direction == "up").map(|d| d.count), Some(1));

    // After one active extra: the step still allows one more, up to the per-cluster cap.
    v.clusters[0].agents = 2;
    v.clusters[0].extras = 1;
    v.active_worker_agents = 2;
    let second = plan_scale(&v, &p, now, &mut state);
    assert_eq!(second.create.len(), 1);
    assert_eq!(up_reason(&second, "build"), Some("shortage"));

    // At two active extras the per-cluster cap holds, however large the shortage.
    v.clusters[0].agents = 3;
    v.clusters[0].extras = 2;
    v.active_worker_agents = 3;
    let capped = plan_scale(&v, &p, now, &mut state);
    assert!(capped.create.is_empty(), "{capped:?}");
    assert_eq!(up_reason(&capped, "build"), Some("per_cluster_cap"));

    // A larger per-cluster cap reaches the global pool_max_extra across two clusters.
    p.max_extra = 1;
    p.max_extra_per_cluster = 4;
    p.step = 1;
    let two = view(vec![cluster("build", 1, 1, 0, 2), cluster("research", 1, 1, 0, 2)], Vec::new(), 2, 2);
    let global = plan_scale(&two, &p, now, &mut state);
    assert_eq!(global.create.len(), 1, "only one row fits max_extra=1: {global:?}");
    assert_eq!(up_reason(&global, "build"), Some("shortage"));
    assert_eq!(up_reason(&global, "research"), Some("global_cap"));

    // The cluster hard cap holds when agents - retired is MAX_CLUSTER_AGENTS.
    let mut big = view(vec![cluster("build", 1, 256, 1, 3)], Vec::new(), 256, 1);
    big.capacity = healthy(200);
    let hard = plan_scale(&big, &p, now, &mut state);
    assert!(hard.create.is_empty(), "{hard:?}");
    assert_eq!(up_reason(&hard, "build"), Some("cluster_hard_cap"));
}

#[test]
fn scale_up_respects_provider_ceiling_and_backpressure() {
    let p = pool();
    let now = Instant::now();
    let mut state = ScaleState::default();
    let base = || view(vec![cluster("build", 1, 1, 0, 2)], Vec::new(), 1, 1);

    let cases = [
        (Capacity { available: false, ..healthy(4) }, 1, "no_worker_model"),
        (Capacity { spend: SpendState::Warn, ..healthy(4) }, 1, "provider_warn"),
        (Capacity { available: false, spend: SpendState::Capped, ..healthy(4) }, 1, "provider_capped"),
        (Capacity { waiting: 4, ..healthy(4) }, 1, "provider_queue"),
        (Capacity { longest_wait_ms: 60_000, ..healthy(4) }, 1, "provider_queue"),
        (healthy(4), 8, "provider_streams"),
    ];
    for (capacity, active, reason) in cases {
        let mut v = base();
        v.capacity = capacity;
        v.active_worker_agents = active;
        let plan = plan_scale(&v, &p, now, &mut state);
        assert!(plan.create.is_empty(), "{reason}: {plan:?}");
        assert_eq!(up_reason(&plan, "build"), Some(reason));
    }

    // One below the ceiling of 2 * streams still adds one.
    let mut v = base();
    v.active_worker_agents = 7;
    let plan = plan_scale(&v, &p, now, &mut state);
    assert_eq!(plan.create.len(), 1);
    assert_eq!(up_reason(&plan, "build"), Some("shortage"));

    // Queue wait just below the threshold does not block.
    let mut v = base();
    v.capacity.longest_wait_ms = 59_999;
    let plan = plan_scale(&v, &p, now, &mut state);
    assert_eq!(plan.create.len(), 1);
}

#[test]
fn scale_up_needs_worker_headroom_and_skips_paused_clusters() {
    let p = pool();
    let now = Instant::now();
    let mut state = ScaleState::default();

    let mut v = view(vec![cluster("build", 1, 1, 0, 3)], Vec::new(), 1, 1);
    v.worker_headroom.rooms.insert("w-1".into(), 0);
    let none = plan_scale(&v, &p, now, &mut state);
    assert!(none.create.is_empty());
    assert_eq!(up_reason(&none, "build"), Some("no_worker_headroom"));

    // Headroom 1 caps a need of 3 to one addition even with a larger step.
    let mut p2 = p;
    p2.step = 3;
    p2.max_extra_per_cluster = 3;
    v.worker_headroom.rooms.insert("w-1".into(), 1);
    let one = plan_scale(&v, &p2, now, &mut state);
    assert_eq!(one.create.len(), 1);
    assert_eq!(up_reason(&one, "build"), Some("shortage"));

    // Shared worker room is allocated once: two clusters fitting the same single-slot worker
    // cannot both add in one pass.
    let mut shared = view(vec![cluster("build", 1, 1, 0, 2), cluster("research", 1, 1, 0, 2)], Vec::new(), 2, 2);
    shared.worker_headroom.rooms.insert("w-1".into(), 1);
    let split = plan_scale(&shared, &p, now, &mut state);
    assert_eq!(split.create.len(), 1, "one shared worker slot is spent once: {split:?}");
    assert_eq!(up_reason(&split, "build"), Some("shortage"));
    assert_eq!(up_reason(&split, "research"), Some("no_worker_headroom"));

    // With two shared slots both clusters can add one; disjoint workers keep their own room.
    let mut two = shared.clone();
    two.worker_headroom.rooms.insert("w-2".into(), 1);
    for workers in two.worker_headroom.cluster_workers.values_mut() {
        workers.push("w-2".into());
    }
    let both = plan_scale(&two, &p, now, &mut state);
    assert_eq!(both.create.len(), 2, "{both:?}");
    let mut disjoint = shared;
    disjoint.worker_headroom.rooms.insert("w-2".into(), 1);
    disjoint.worker_headroom.cluster_workers.insert("research".into(), vec!["w-2".into()]);
    let own = plan_scale(&disjoint, &p, now, &mut state);
    assert_eq!(own.create.len(), 2, "{own:?}");

    let mut paused = view(vec![cluster("build", 1, 1, 0, 3)], Vec::new(), 1, 1);
    paused.cluster_paused.insert("build".into());
    let held = plan_scale(&paused, &p, now, &mut state);
    assert!(held.create.is_empty());
    assert_eq!(up_reason(&held, "build"), Some("cluster_paused"));

    // The control cluster and a configured=0 cluster never appear in actions or decisions.
    let off = view(
        vec![cluster(CONTROL_CLUSTER, 1, 1, 0, 5), cluster("off", 0, 0, 0, 5), cluster("build", 1, 1, 0, 2)],
        Vec::new(),
        1,
        1,
    );
    let only = plan_scale(&off, &p, now, &mut state);
    assert_eq!(only.create.len(), 1);
    assert_eq!(only.create[0].cluster, "build");
    assert!(only.decisions.iter().all(|d| d.cluster == "build"), "{:?}", only.decisions);
}

#[test]
fn scale_up_reactivates_retired_extras_before_creating_rows() {
    let mut p = pool();
    p.step = 2;
    let now = Instant::now();
    let mut state = ScaleState::default();

    // Same-cluster retired extra: re-activate it, then create the second unit.
    let mut v = view(vec![cluster("build", 1, 2, 1, 3)], vec![extra("builder-02", "build", true)], 1, 1);
    v.clusters[0].retired = 1;
    let plan = plan_scale(&v, &p, now, &mut state);
    assert_eq!(plan.reactivate, [Reactivation { agent: "builder-02".into(), cluster: "build".into() }]);
    assert_eq!(plan.create, [Creation { cluster: "build".into() }]);

    // A retired extra of another cluster is re-homed into the cluster with the shortage.
    let mut p1 = pool();
    p1.step = 1;
    let research = cluster("research", 1, 2, 1, 1);
    let build = cluster("build", 1, 1, 1, 2);
    let rehome = view(vec![research, build], vec![extra("research-02", "research", true)], 2, 2);
    let plan = plan_scale(&rehome, &p1, now, &mut state);
    assert!(plan.create.is_empty(), "{plan:?}");
    assert_eq!(plan.reactivate, [Reactivation { agent: "research-02".into(), cluster: "build".into() }]);

    // At the global row cap, re-activation is still allowed and creation is not.
    let mut capped = pool();
    capped.max_extra = 1;
    capped.step = 2;
    let mut v = view(vec![cluster("build", 1, 2, 1, 3)], vec![extra("builder-02", "build", true)], 1, 1);
    v.clusters[0].retired = 1;
    let plan = plan_scale(&v, &capped, now, &mut state);
    assert_eq!(plan.reactivate.len(), 1);
    assert!(plan.create.is_empty(), "no new row once the extra-row budget is spent: {plan:?}");
    assert_eq!(up_reason(&plan, "build"), Some("shortage"));
}

#[test]
fn scale_down_waits_for_hysteresis_and_tracks_quiet_per_cluster() {
    let p = pool();
    let t0 = Instant::now();
    let mut state = ScaleState::default();
    let mut quiet = view(vec![cluster("build", 1, 2, 2, 0)], vec![extra("builder-02", "build", false)], 2, 1);

    let start = plan_scale(&quiet, &p, t0, &mut state);
    assert!(start.retire.is_empty());
    assert_eq!(down_reason(&start, "build"), Some("quiet_hysteresis"));
    let just_before = plan_scale(&quiet, &p, t0 + Duration::from_secs(179), &mut state);
    assert!(just_before.retire.is_empty());
    assert_eq!(down_reason(&just_before, "build"), Some("quiet_hysteresis"));
    let due = plan_scale(&quiet, &p, t0 + Duration::from_secs(180), &mut state);
    assert_eq!(due.retire, [Retirement { agent: "builder-02".into(), cluster: "build".into() }]);
    assert_eq!(down_reason(&due, "build"), Some("hysteresis"));
    assert_eq!(due.decisions.iter().find(|d| d.direction == "down").map(|d| d.count), Some(1));

    // Runnable work arriving resets the quiet clock: the next quiet period waits in full.
    quiet.clusters[0].runnable = 2;
    quiet.clusters[0].ready = 2;
    let busy = plan_scale(&quiet, &p, t0 + Duration::from_secs(200), &mut state);
    assert!(busy.retire.is_empty());
    assert_eq!(down_reason(&busy, "build"), Some("no_surplus"));
    assert!(!state.quiet_since.contains_key("build"));

    quiet.clusters[0].runnable = 0;
    quiet.clusters[0].ready = 0;
    let t1 = t0 + Duration::from_secs(300);
    let restarted = plan_scale(&quiet, &p, t1, &mut state);
    assert_eq!(down_reason(&restarted, "build"), Some("quiet_hysteresis"));
    let early = plan_scale(&quiet, &p, t1 + Duration::from_secs(179), &mut state);
    assert!(early.retire.is_empty());
    let later = plan_scale(&quiet, &p, t1 + Duration::from_secs(180), &mut state);
    assert_eq!(later.retire.len(), 1);
}

#[test]
fn scale_down_never_retires_base_owner_pinned_working_or_just_touched_extras() {
    let mut p = pool();
    p.step = 5;
    p.max_extra_per_cluster = 5;
    let t0 = Instant::now();
    let now = t0 + Duration::from_secs(180);
    let mut state = ScaleState::default();

    // Only the free idle extra is a candidate; pinned, working and already retired rows are not.
    let mut extras = vec![
        extra("builder-02", "build", false),
        ExtraAgent { pinned: true, ..extra("builder-03", "build", false) },
        ExtraAgent { idle: false, ..extra("builder-04", "build", false) },
        extra("builder-05", "build", true),
    ];
    extras.sort_by(|a, b| a.id.cmp(&b.id));
    let v = view(vec![cluster("build", 1, 5, 5, 0)], extras, 1, 1);
    state.quiet_since.insert("build".into(), t0);
    let plan = plan_scale(&v, &p, now, &mut state);
    assert_eq!(plan.retire, [Retirement { agent: "builder-02".into(), cluster: "build".into() }]);

    // An extra touched within the scale cooldown is not retired.
    let mut just = view(vec![cluster("build", 1, 2, 2, 0)], vec![extra("builder-02", "build", false)], 2, 1);
    just.extras[0].updated_at = just.now_ms - 1_000;
    let touched = plan_scale(&just, &p, now, &mut state);
    assert!(touched.retire.is_empty(), "{touched:?}");
    assert_eq!(down_reason(&touched, "build"), Some("cooldown"));

    // At the floor no extra retires.
    let mut floor = view(vec![cluster("build", 1, 1, 1, 0)], vec![extra("builder-02", "build", false)], 2, 1);
    let at_floor = plan_scale(&floor, &p, now, &mut state);
    assert!(at_floor.retire.is_empty(), "{at_floor:?}");
    assert_eq!(down_reason(&at_floor, "build"), Some("base_floor"));

    // A paused cluster never retires and resets its quiet timer.
    floor.cluster_paused.insert("build".into());
    let paused = plan_scale(&floor, &p, now, &mut state);
    assert!(paused.retire.is_empty());
    assert_eq!(down_reason(&paused, "build"), Some("cluster_paused"));
    assert!(!state.quiet_since.contains_key("build"));

    // step caps retirements per pass.
    let mut p1 = pool();
    p1.step = 1;
    let many = view(
        vec![cluster("build", 1, 4, 4, 0)],
        vec![
            extra("builder-02", "build", false),
            extra("builder-03", "build", false),
            extra("builder-04", "build", false),
        ],
        1,
        1,
    );
    state.quiet_since.insert("build".into(), t0);
    let stepped = plan_scale(&many, &p1, now, &mut state);
    assert_eq!(stepped.retire.len(), 1);
    assert_eq!(stepped.decisions.iter().find(|d| d.direction == "down").map(|d| d.count), Some(1));
}

#[test]
fn scale_down_retires_at_most_one_step_and_keeps_the_floor_across_clusters() {
    let mut p = pool();
    p.step = 1;
    let t0 = Instant::now();
    let now = t0 + Duration::from_secs(180);
    let mut state = ScaleState::default();
    state.quiet_since.insert("build".into(), t0);
    state.quiet_since.insert("research".into(), t0);

    // Both clusters quiet with one active extra each: one retirement per cluster in the pass.
    let both = view(
        vec![cluster("build", 1, 2, 2, 0), cluster("research", 1, 2, 2, 0)],
        vec![extra("builder-02", "build", false), extra("research-02", "research", false)],
        2,
        2,
    );
    let plan = plan_scale(&both, &p, now, &mut state);
    assert_eq!(
        plan.retire,
        [
            Retirement { agent: "builder-02".into(), cluster: "build".into() },
            Retirement { agent: "research-02".into(), cluster: "research".into() },
        ]
    );

    // The shared floor is consumed globally: only one above the configured floor retires.
    let mut scarce = both.clone();
    scarce.base_total = 3;
    state.quiet_since.insert("build".into(), t0);
    state.quiet_since.insert("research".into(), t0);
    let one = plan_scale(&scarce, &p, now, &mut state);
    assert_eq!(one.retire, [Retirement { agent: "builder-02".into(), cluster: "build".into() }]);
    assert_eq!(down_reason(&one, "research"), Some("base_floor"));
}

#[test]
fn scale_up_holds_on_gate_saturation_and_gate_deferred_work() {
    let p = pool();
    let now = Instant::now();
    let mut state = ScaleState::default();
    let mut v = view(vec![cluster("build", 1, 1, 0, 2)], Vec::new(), 1, 1);
    v.gate_saturated = true;
    let plan = plan_scale(&v, &p, now, &mut state);
    assert!(plan.create.is_empty(), "{plan:?}");
    assert_eq!(up_reason(&plan, "build"), Some("gate_backpressure"));

    let mut v = view(vec![cluster("build", 1, 1, 0, 2)], Vec::new(), 1, 1);
    v.clusters[0].runnable = 0;
    v.clusters[0].ready = 0;
    v.clusters[0].deferred_gate = 2;
    let plan = plan_scale(&v, &p, now, &mut state);
    assert!(plan.create.is_empty(), "{plan:?}");
    assert_eq!(up_reason(&plan, "build"), Some("gate_wip_limit"));
}

#[test]
fn scale_down_keeps_extras_for_gate_and_waiting_work_and_uses_pending_work() {
    let p = pool();
    let t0 = Instant::now();
    let now = t0 + Duration::from_secs(180);
    let mut state = ScaleState::default();

    // Work in the gate: no extra retires and the quiet timer is reset.
    let mut gated = cluster("build", 1, 2, 2, 0);
    gated.gate = 1;
    gated.gate_bound = 1;
    state.quiet_since.insert("build".into(), t0);
    let v = view(vec![gated], vec![extra("builder-02", "build", false)], 2, 1);
    let plan = plan_scale(&v, &p, now, &mut state);
    assert!(plan.retire.is_empty(), "{plan:?}");
    assert_eq!(down_reason(&plan, "build"), Some("gate_work"));
    assert!(!state.quiet_since.contains_key("build"));

    // Waiting work (even not yet waiting-soon) also holds and resets the quiet timer.
    let mut waiting = cluster("build", 1, 2, 2, 0);
    waiting.waiting = 1;
    state.quiet_since.insert("build".into(), t0);
    let v = view(vec![waiting], vec![extra("builder-02", "build", false)], 2, 1);
    let plan = plan_scale(&v, &p, now, &mut state);
    assert!(plan.retire.is_empty(), "{plan:?}");
    assert_eq!(down_reason(&plan, "build"), Some("gate_work"));

    // Sent-back work is pending agent work: 2 idle - 2 sent back = no surplus; 2 idle - 1
    // sent back = one surplus extra retires.
    let mut two_back = cluster("build", 1, 2, 2, 0);
    two_back.sent_back = 2;
    state.quiet_since.insert("build".into(), t0);
    let v = view(vec![two_back], vec![extra("builder-02", "build", false)], 2, 1);
    let plan = plan_scale(&v, &p, now, &mut state);
    assert!(plan.retire.is_empty(), "{plan:?}");
    assert_eq!(down_reason(&plan, "build"), Some("no_surplus"));

    let mut one_back = cluster("build", 1, 2, 2, 0);
    one_back.sent_back = 1;
    state.quiet_since.insert("build".into(), t0);
    let v = view(vec![one_back], vec![extra("builder-02", "build", false)], 2, 1);
    let plan = plan_scale(&v, &p, now, &mut state);
    assert_eq!(plan.retire.len(), 1, "{plan:?}");
    assert_eq!(down_reason(&plan, "build"), Some("hysteresis"));

    // One piece of work that waits keeps one extra, not all of them.
    let mut much = cluster("build", 1, 5, 5, 0);
    much.waiting = 1;
    let extras = (2..=5).map(|n| extra(&format!("builder-0{n}"), "build", false)).collect();
    state.quiet_since.insert("build".into(), t0);
    let plan = plan_scale(&view(vec![much], extras, 5, 1), &PoolSettings { step: 9, ..p }, now, &mut state);
    assert_eq!(plan.retire.len(), 3, "{plan:?}");
}

#[test]
fn those_that_build_nothing_have_room_of_their_own_and_wait_for_no_gate() {
    let p = PoolSettings { step: 32, max_extra: 100, max_extra_per_cluster: 100, ..pool() };
    let now = Instant::now();
    let mut state = ScaleState::default();
    let clusters = || vec![cluster("build", 10, 10, 0, 5), cluster("study", 10, 10, 0, 40)];
    let counts = |plan: &ScalePlan| {
        let of = |id: &str| plan.create.iter().filter(|c| c.cluster == id).count();
        (of("build"), of("study"))
    };

    // The worker is full of agents, most without a task, and so is the model's ceiling.
    let mut v = view(clusters(), Vec::new(), 90, 20);
    v.capacity = healthy(45);
    (v.at_work, v.gate_saturated) = (20, true);
    v.light.insert("study".into());
    v.worker_headroom.rooms.insert("w-1".into(), 0);
    v.worker_headroom.light_rooms.insert("w-1".into(), 60);
    let plan = plan_scale(&v, &p, now, &mut state);
    assert_eq!(counts(&plan), (0, 32), "{plan:?}");
    assert_eq!(up_reason(&plan, "build"), Some("gate_backpressure"));

    // Their own room ends too, and so do the streams that are really used.
    v.worker_headroom.light_rooms.insert("w-1".into(), 7);
    assert_eq!(counts(&plan_scale(&v, &p, now, &mut state)), (0, 7));
    v.worker_headroom.light_rooms.insert("w-1".into(), 60);
    v.at_work = 88;
    assert_eq!(counts(&plan_scale(&v, &p, now, &mut state)), (0, 2));
}
