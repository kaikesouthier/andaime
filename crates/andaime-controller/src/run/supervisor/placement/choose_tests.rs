//! The worker with the most room is taken, and no agent moves for nothing.

use super::*;

fn worker_load(agents: u32, calls: u32, slots: u32, cpus: u32, memory_mb: u64) -> WorkerLoad {
    WorkerLoad { agents, calls, slots, cpus, memory_mb, ..WorkerLoad::default() }
}

fn load_map(entries: &[(&'static str, WorkerLoad)]) -> HashMap<&'static str, WorkerLoad> {
    entries.iter().copied().collect()
}

#[test]
fn placement_prefers_workers_with_fewer_assigned_agents_without_hub_data() {
    let load = load_map(&[("w-busy", worker_load(2, 0, 0, 0, 0)), ("w-idle", worker_load(1, 0, 0, 0, 0))]);
    assert_eq!(best_worker(&["w-busy", "w-idle"], &load), Some("w-idle"));
    // One agent more is no reason to move: the two workers would only trade places.
    assert!(!better_worker("w-busy", "w-idle", &load));
    let two = load_map(&[("w-busy", worker_load(3, 0, 0, 0, 0)), ("w-idle", worker_load(1, 0, 0, 0, 0))]);
    assert!(better_worker("w-busy", "w-idle", &two));
    // Ties keep worker order and do not move an agent (no thrash between equal workers).
    let equal = load_map(&[("w-1", worker_load(1, 0, 0, 0, 0)), ("w-2", worker_load(1, 0, 0, 0, 0))]);
    assert_eq!(best_worker(&["w-1", "w-2"], &equal), Some("w-1"));
    assert_eq!(best_worker(&["w-2", "w-1"], &equal), Some("w-2"));
    assert!(!better_worker("w-1", "w-2", &equal));
    // Only fitting workers are considered.
    assert_eq!(best_worker(&["w-busy"], &load), Some("w-busy"));
    // One whose disk is nearly full takes nobody new while another can, and its idle agents leave.
    let full = WorkerLoad { short_of_disk: true, ..worker_load(0, 0, 0, 0, 0) };
    let full = load_map(&[("w-full", full), ("w-busy", worker_load(9, 0, 0, 0, 0))]);
    assert_eq!(best_worker(&["w-full", "w-busy"], &full), Some("w-busy"));
    assert!(better_worker("w-full", "w-busy", &full) && !better_worker("w-busy", "w-full", &full));
}

#[test]
fn an_agent_at_work_moves_to_the_newest_version_while_there_is_room() {
    let hub: HashMap<String, HubWorker> = [("w-new", 7), ("w-old", 6)]
        .into_iter()
        .map(|(w, build)| (w.to_owned(), HubWorker { build, ..HubWorker::default() }))
        .collect();
    let load = load_map(&[("w-new", worker_load(9, 0, 4, 0, 0)), ("w-old", worker_load(0, 0, 4, 0, 0))]);
    let working = |n: u32| HashMap::from([("w-new".to_owned(), n)]);
    let both = ["w-new", "w-old"];
    assert_eq!(on_newest(&both, &hub, &working(3), &load), ["w-new"], "idle agents take no room");
    assert_eq!(on_newest(&both, &hub, &working(4), &load), both, "a full worker takes no more");
    assert_eq!(on_newest(&["w-old"], &hub, &working(0), &load), ["w-old"]);
    assert_eq!(on_newest(&both, &HashMap::new(), &working(0), &load), both, "unknown versions are equal");
    assert!(on_newest(&[], &hub, &working(0), &load).is_empty());
}

/// The second worker of a rolling update stood empty but for the idle agents; everyone at work
/// on the third went to the first instead.
#[test]
fn idle_agents_keep_no_one_at_work_from_an_empty_worker() {
    let load = load_map(&[("w-full", worker_load(7, 2, 16, 16, 0)), ("w-idle", worker_load(12, 0, 16, 16, 0))]);
    let both = ["w-full", "w-idle"];
    assert_eq!(best_worker(&both, &load), Some("w-full"), "for an agent without work they count");
    let working = HashMap::from([("w-full".to_owned(), 6)]);
    assert_eq!(best_worker(&both, &at_work(&load, &working)), Some("w-idle"));
}

#[test]
fn placement_prefers_workers_with_fewer_active_and_queued_calls() {
    let load = load_map(&[("w-calls", worker_load(2, 3, 0, 0, 0)), ("w-quiet", worker_load(2, 0, 0, 0, 0))]);
    assert_eq!(best_worker(&["w-calls", "w-quiet"], &load), Some("w-quiet"));
    // Busy calls can outweigh a single extra agent when capacity is the same.
    let busy = load_map(&[("w-busy", worker_load(1, 8, 0, 0, 0)), ("w-two", worker_load(2, 0, 0, 0, 0))]);
    assert_eq!(best_worker(&["w-busy", "w-two"], &busy), Some("w-two"));
    // They send an agent that needs a worker to the quiet one, but move none that has one.
    let level = load_map(&[("w-busy", worker_load(20, 14, 16, 0, 0)), ("w-calm", worker_load(20, 2, 16, 0, 0))]);
    assert_eq!(best_worker(&["w-busy", "w-calm"], &level), Some("w-calm"));
    assert!(!better_worker("w-busy", "w-calm", &level), "its sandbox would go for calls that end in seconds");
}

#[test]
fn placement_uses_slot_pressure_and_capability_fit() {
    let slots = load_map(&[("w-small", worker_load(1, 0, 2, 0, 0)), ("w-big", worker_load(1, 0, 4, 0, 0))]);
    assert_eq!(best_worker(&["w-small", "w-big"], &slots), Some("w-big"), "lower slot usage");

    let cores = load_map(&[("w-2c", worker_load(2, 0, 0, 2, 4096)), ("w-8c", worker_load(2, 0, 0, 8, 4096))]);
    assert_eq!(best_worker(&["w-2c", "w-8c"], &cores), Some("w-8c"), "cores stand in for slots");

    // Same pressure: fewer agents then fewer calls win before capability.
    let agents = load_map(&[("w-calls", worker_load(1, 1, 2, 4, 4096)), ("w-agents", worker_load(2, 0, 2, 4, 4096))]);
    assert_eq!(best_worker(&["w-calls", "w-agents"], &agents), Some("w-calls"));
    let calls = load_map(&[("w-more", worker_load(1, 1, 2, 4, 4096)), ("w-fewer", worker_load(1, 0, 2, 4, 4096))]);
    assert_eq!(best_worker(&["w-more", "w-fewer"], &calls), Some("w-fewer"));
    let memory = load_map(&[("w-small", worker_load(1, 0, 2, 4, 4096)), ("w-large", worker_load(1, 0, 2, 4, 16_384))]);
    assert_eq!(best_worker(&["w-small", "w-large"], &memory), Some("w-large"), "more memory fits more");
    assert!(!better_worker("w-small", "w-large", &memory), "level already");
    assert!(!better_worker("w-large", "w-small", &memory));
}

#[test]
fn placement_avoids_a_worker_under_memory_or_processor_pressure() {
    let base = || worker_load(0, 0, 4, 8, 28_000);
    let healthy = || worker_load(3, 0, 4, 8, 28_000);
    // More than three quarters of its memory in use: exactly 21_000 of 28_000 is still room.
    let at = load_map(&[
        ("w-pressured", WorkerLoad { memory_used_mb: 21_000, ..base() }),
        ("w-healthy", WorkerLoad { memory_used_mb: 10_000, ..healthy() }),
    ]);
    assert_eq!(best_worker(&["w-pressured", "w-healthy"], &at), Some("w-pressured"), "three quarters is still room");
    let over = load_map(&[
        ("w-pressured", WorkerLoad { memory_used_mb: 21_001, ..base() }),
        ("w-healthy", WorkerLoad { memory_used_mb: 10_000, ..healthy() }),
    ]);
    assert_eq!(best_worker(&["w-pressured", "w-healthy"], &over), Some("w-healthy"));
    assert!(better_worker("w-pressured", "w-healthy", &over));
    assert!(!better_worker("w-healthy", "w-pressured", &over));

    // Load above twice its processors: 16.0 on 8 processors is exactly twice, 16.1 is over.
    let at = load_map(&[
        ("w-pressured", WorkerLoad { load_avg_1m: 16.0, ..base() }),
        ("w-healthy", WorkerLoad { load_avg_1m: 12.0, ..healthy() }),
    ]);
    assert_eq!(
        best_worker(&["w-pressured", "w-healthy"], &at),
        Some("w-pressured"),
        "twice the processors is not strained"
    );
    let over = load_map(&[
        ("w-pressured", WorkerLoad { load_avg_1m: 16.1, ..base() }),
        ("w-healthy", WorkerLoad { load_avg_1m: 12.0, ..healthy() }),
    ]);
    assert_eq!(best_worker(&["w-pressured", "w-healthy"], &over), Some("w-healthy"));
    assert!(better_worker("w-pressured", "w-healthy", &over));
    assert!(!better_worker("w-healthy", "w-pressured", &over));

    // Unknown readings are no pressure: the old ranking decides.
    let unknown = load_map(&[
        ("w-1", WorkerLoad { memory_used_mb: 27_000, ..worker_load(1, 0, 4, 8, 0) }),
        ("w-2", worker_load(1, 0, 4, 8, 0)),
    ]);
    assert_eq!(best_worker(&["w-1", "w-2"], &unknown), Some("w-1"), "total memory unknown");
    let unknown = load_map(&[
        ("w-1", WorkerLoad { load_avg_1m: 99.0, ..worker_load(1, 0, 4, 0, 28_000) }),
        ("w-2", worker_load(1, 0, 4, 0, 28_000)),
    ]);
    assert_eq!(best_worker(&["w-1", "w-2"], &unknown), Some("w-1"), "processors unknown");
    let unknown = load_map(&[
        ("w-1", WorkerLoad { load_avg_1m: f32::NAN, ..worker_load(1, 0, 4, 8, 28_000) }),
        ("w-2", worker_load(1, 0, 4, 8, 28_000)),
    ]);
    assert_eq!(best_worker(&["w-1", "w-2"], &unknown), Some("w-1"), "a load that cannot be read");
}

#[test]
fn idle_agents_settle_when_they_cannot_be_split_evenly() {
    // 65 agents over three equal workers: one worker always has one fewer.
    let workers = ["w-1", "w-2", "w-3"];
    let mut load: HashMap<&str, WorkerLoad> = workers.iter().map(|w| (*w, worker_load(0, 0, 16, 16, 28_000))).collect();
    let mut at: Vec<&str> = vec!["w-1"; 65];
    load.get_mut("w-1").unwrap().agents = 65;
    let mut pass = |at: &mut Vec<&str>| {
        let mut moved = 0;
        for here in at.iter_mut() {
            let target = best_worker(&workers, &load).unwrap();
            if better_worker(here, target, &load) {
                load.get_mut(*here).unwrap().agents -= 1;
                load.get_mut(target).unwrap().agents += 1;
                *here = workers.iter().copied().find(|w| *w == target).unwrap();
                moved += 1;
            }
        }
        moved
    };
    assert!(pass(&mut at) > 0, "they spread");
    assert_eq!(pass(&mut at), 0, "and then stay");
    let mut counts: Vec<usize> = workers.iter().map(|w| at.iter().filter(|a| *a == w).count()).collect();
    counts.sort_unstable();
    assert_eq!(counts, [21, 22, 22]);
}
