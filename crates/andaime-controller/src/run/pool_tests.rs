use super::*;
use std::collections::BTreeMap;

#[tokio::test]
async fn scaling_holds_the_hub_placement_lock_from_room_snapshot_to_apply() {
    use super::PoolBalancer;
    use crate::run::host::{LinkError, WorkerLink};
    use crate::run::scale::PoolSettings;
    use crate::run::supervisor::Supervisor;
    use crate::run::testkit::Kit;
    use andaime_core::ToolOutput;
    use andaime_proto::Sandbox;
    use andaime_store::NewExec;
    use futures::stream::BoxStream;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    struct TwoWorkers;
    #[async_trait::async_trait]
    impl WorkerLink for TwoWorkers {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into(), "w-2".into()]
        }
        async fn run(
            &self,
            _exec: NewExec,
            _sandbox: Option<Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            Err(LinkError::Cancelled)
        }
        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    let kit = Kit::new().await;
    let mut settings = (*kit.ctx.settings).clone();
    settings.clusters.retain(|c| c.id == "core");
    settings.clusters[0].agents = 1;
    settings.pool =
        PoolSettings { autoscale: true, max_extra: 2, max_extra_per_cluster: 2, step: 1, ..PoolSettings::default() };
    let mut ctx = kit.ctx.clone();
    ctx.settings = Arc::new(settings);
    let link: Arc<dyn WorkerLink> = Arc::new(TwoWorkers);
    let supervisor = Supervisor::new(ctx.clone(), link, Vec::new());
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    // `builder-01` takes w-1; w-2 is the run's one free worker slot.
    assert_eq!(ctx.store.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-1"));
    kit.add_task("Build A").await;
    kit.add_task("Build B").await;

    let balancer = PoolBalancer::new(ctx.clone(), supervisor.clone(), Duration::from_secs(30)).with_rebalance(false);
    // Another run holding the placement lock must keep this run from even taking the
    // worker-room snapshot and creating the extra until it lets go.
    let held = ctx.hub.placing().await;
    let pass = {
        let balancer = balancer.clone();
        tokio::spawn(async move { balancer.pass_at(Instant::now()).await })
    };
    for _ in 0..50 {
        assert!(
            ctx.store.agents(ctx.run_id).await.unwrap().len() <= 1,
            "an extra was created while another run held the placement lock"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(held);
    let outcome = tokio::time::timeout(Duration::from_secs(5), pass).await.expect("no deadlock").unwrap().unwrap();
    let scale = outcome.scale.expect("the scale is due");
    assert_eq!(scale.created.len(), 1, "{scale:?}");
    let agents = ctx.store.agents(ctx.run_id).await.unwrap();
    assert_eq!(agents.len(), 2);
    let extra = agents.iter().find(|a| a.id != "builder-01").unwrap();
    assert_eq!(extra.worker_id.as_deref(), Some("w-2"), "the extra takes the free worker slot");
    ctx.shutdown.cancel();
    supervisor.stop_all().await;
}

fn demand(cluster: &str, configured: u32, movable: u32, runnable: u32) -> ClusterDemand {
    ClusterDemand {
        cluster: cluster.into(),
        configured,
        agents: configured,
        idle: movable,
        movable,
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

fn movable(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    entries.iter().map(|(c, ids)| ((*c).to_owned(), ids.iter().map(|id| (*id).to_owned()).collect())).collect()
}

#[test]
fn planning_moves_only_surplus_idle_agents_to_shortage_and_keeps_the_total() {
    let clusters = [demand("research", 4, 4, 0), demand("build", 1, 1, 3), demand("audit", 2, 2, 2)];
    let pools = movable(&[
        ("research", &["research-01", "research-02", "research-03", "research-04"]),
        ("build", &["builder-01"]),
        ("audit", &["auditor-01", "auditor-02"]),
    ]);
    let moves = plan_moves(&clusters, &pools);
    let pairs: Vec<(&str, &str, &str)> =
        moves.iter().map(|m| (m.agent.as_str(), m.from.as_str(), m.to.as_str())).collect();
    assert_eq!(pairs.len(), 2, "build is short 2 agents: {pairs:?}");
    assert!(pairs.iter().all(|(_, from, to)| *from == "research" && *to == "build"), "{pairs:?}");
    assert!(pairs.iter().all(|(agent, ..)| *agent != "builder-01" && *agent != "auditor-01"));
    assert_eq!(moves.len(), 2, "no more than the shortage moves");
}

#[test]
fn planning_leaves_balanced_clusters_and_zero_agent_clusters_alone() {
    let clusters = [demand("a", 2, 2, 2), demand("b", 2, 0, 0), demand("off", 0, 0, 5)];
    let pools = movable(&[("a", &["a-1", "a-2"]), ("b", &[]), ("off", &[])]);
    assert!(plan_moves(&clusters, &pools).is_empty());
    // A disabled cluster (agents = 0) neither gives nor receives capacity.
    let clusters = [demand("a", 2, 2, 0), demand("off", 0, 0, 3)];
    let pools = movable(&[("a", &["a-1", "a-2"]), ("off", &[])]);
    assert!(plan_moves(&clusters, &pools).is_empty());
}

#[test]
fn planning_takes_from_the_largest_surplus_and_gives_to_the_largest_shortage() {
    let clusters =
        [demand("small", 2, 2, 1), demand("large", 3, 3, 0), demand("urgent", 1, 1, 4), demand("needy", 1, 0, 1)];
    let pools =
        movable(&[("small", &["s-1", "s-2"]), ("large", &["l-1", "l-2", "l-3"]), ("urgent", &["u-1"]), ("needy", &[])]);
    let moves = plan_moves(&clusters, &pools);
    let to_urgent = moves.iter().filter(|m| m.to == "urgent").count();
    let to_needy = moves.iter().filter(|m| m.to == "needy").count();
    assert_eq!((to_urgent, to_needy), (3, 1), "{moves:?}");
    let large_moved = moves.iter().filter(|m| m.from == "large").count();
    assert_eq!(large_moved, 3, "the largest surplus gives first");
}

#[test]
fn snapshot_totals_separate_rows_active_agents_and_the_configured_floor() {
    let mut build = demand("build", 2, 2, 0);
    build.agents = 4;
    build.retired = 1;
    build.extras = 1;
    let snapshot = PoolSnapshot {
        run_id: 1,
        clusters: vec![build, demand("research", 1, 1, 0)],
        extras: 1,
        retired_extras: 1,
        owner_agents: 2,
    };
    assert_eq!(snapshot.total_agents(), 5, "rows include retired extras");
    assert_eq!(snapshot.active_agents(), 4, "rows minus retired extras");
    assert_eq!(snapshot.configured_total(), 3, "the configured floor");
}

#[test]
fn gate_backed_waiting_and_gate_blocked_clusters_are_not_donors() {
    // All work in the gate: reserved agents keep the cluster from donating anyone.
    let mut gated = demand("gated", 4, 4, 0);
    gated.ready = 0;
    gated.gate = 4;
    gated.gate_bound = 4;
    // Ready tasks blocked by gate holders: ready is still pending work, so no donation.
    let mut blocked = demand("blocked", 4, 4, 0);
    blocked.ready = 4;
    blocked.blocked = 4;
    // Waiting soon on gate work: both waiting agents are reserved.
    let mut waiting = demand("waiting", 4, 2, 0);
    waiting.waiting = 2;
    waiting.waiting_soon = 2;
    // One ready task with 4 idle: only the surplus beyond its pending/gate work may move.
    let mut surplus = demand("surplus", 4, 4, 1);
    surplus.ready = 1;
    let needy = demand("needy", 1, 1, 6);
    let pools = movable(&[
        ("gated", &["g-1", "g-2", "g-3", "g-4"]),
        ("blocked", &["b-1", "b-2", "b-3", "b-4"]),
        ("waiting", &["w-1", "w-2"]),
        ("surplus", &["s-1", "s-2", "s-3", "s-4"]),
        ("needy", &["n-1"]),
    ]);
    let moves = plan_moves(&[gated, blocked, waiting, surplus, needy], &pools);
    // needy has runnable 6, idle 1 -> shortage 5; surplus can give 3, nobody else gives any.
    assert_eq!(moves.len(), 3, "{moves:?}");
    assert!(moves.iter().all(|m| m.from == "surplus" && m.to == "needy"), "{moves:?}");
}

#[test]
fn receiver_shortage_counts_pinned_idle_agents_and_deferred_gate_tasks() {
    // Two runnable tasks, one idle agent pinned to a sent-back task: only one more is needed.
    let receiver = demand("build", 2, 1, 2);
    let donor = demand("research", 4, 4, 0);
    let pools = movable(&[("research", &["r-1", "r-2", "r-3", "r-4"]), ("build", &[])]);
    let moves = plan_moves(&[receiver, donor.clone()], &pools);
    assert_eq!(moves.len(), 1, "one pinned idle agent already counts toward the receiver's idle: {moves:?}");

    // All ready work deferred by the gate WIP cap: runnable stays 0, so no one moves in.
    let mut deferred = demand("build", 1, 0, 0);
    deferred.ready = 3;
    deferred.deferred_gate = 3;
    let moves = plan_moves(&[deferred, donor], &pools);
    assert!(moves.is_empty(), "{moves:?}");
}

#[test]
fn far_future_waiting_backlog_does_not_strand_a_runnable_receiver() {
    // Mirrors the live pool: `research` has runnable tasks and no agents while `arch` holds
    // every idle agent and also a large waiting backlog. Waiting tasks must not reserve
    // agents, or the receiver stays starved forever.
    let mut research = demand("research", 48, 0, 18);
    research.agents = 0;
    let mut arch = demand("arch", 48, 57, 23);
    arch.agents = 57;
    arch.sent_back = 2;
    arch.waiting = 37;
    arch.waiting_soon = 5;
    let ids: Vec<String> = (1..=57).map(|i| format!("arch-{i:02}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let pools = movable(&[("research", &[]), ("arch", &refs)]);
    let moves = plan_moves(&[research, arch], &pools);
    // arch keeps 23 ready + 2 sent back + 5 waiting soon = 30 and moves the 18 research needs.
    assert_eq!(moves.len(), 18, "{moves:?}");
    assert!(moves.iter().all(|m| m.from == "arch" && m.to == "research"), "{moves:?}");
}

#[test]
fn donor_keeps_agents_for_immediate_and_gate_work_but_not_far_future_waiting() {
    let mut donor = demand("donor", 10, 10, 0);
    donor.ready = 2;
    donor.sent_back = 1;
    donor.waiting_soon = 3;
    donor.waiting = 100;
    donor.gate = 2;
    donor.gate_bound = 2;
    let receiver = demand("receiver", 4, 0, 9);
    let ids = ["d-1", "d-2", "d-3", "d-4", "d-5", "d-6", "d-7", "d-8", "d-9", "d-10"];
    let pools = movable(&[("donor", &ids), ("receiver", &[])]);
    let moves = plan_moves(&[donor, receiver], &pools);
    // Immediate work 2 + 1 + 3 plus gate 2 = 8 kept; only the 2 beyond that move.
    assert_eq!(moves.len(), 2, "{moves:?}");
    assert!(moves.iter().all(|m| m.from == "donor" && m.to == "receiver"), "{moves:?}");
}

#[test]
fn waiting_donor_supplies_the_largest_shortage_first_across_clusters() {
    let mut donor = demand("donor", 6, 6, 0);
    donor.ready = 1;
    donor.waiting = 20;
    let steady = demand("steady", 2, 2, 2);
    let urgent = demand("urgent", 2, 0, 4);
    let needy = demand("needy", 2, 0, 2);
    let ids = ["d-1", "d-2", "d-3", "d-4", "d-5", "d-6"];
    let pools = movable(&[("donor", &ids), ("steady", &["s-1", "s-2"]), ("urgent", &[]), ("needy", &[])]);
    let moves = plan_moves(&[donor, steady, urgent, needy], &pools);
    // donor keeps 1 for its ready task -> 5 surplus; urgent needs 4, needy takes the last 1.
    assert_eq!(moves.iter().filter(|m| m.to == "urgent").count(), 4, "{moves:?}");
    assert_eq!(moves.iter().filter(|m| m.to == "needy").count(), 1, "{moves:?}");
    assert!(moves.iter().all(|m| m.from == "donor"), "{moves:?}");
}

#[test]
fn waiting_work_becoming_ready_triggers_a_later_rebalance_without_thrashing() {
    let mut waiting_research = demand("research", 2, 0, 0);
    waiting_research.waiting = 2;
    let arch = demand("arch", 2, 2, 0);
    let pools = movable(&[("research", &[]), ("arch", &["a-1", "a-2"])]);
    // No runnable work yet: the waiting tasks do not pull agents from arch.
    assert!(plan_moves(&[waiting_research, arch.clone()], &pools).is_empty());

    // Research's waiting tasks become ready: arch donates both idle agents.
    let research = demand("research", 2, 0, 2);
    let moves = plan_moves(&[research, arch.clone()], &pools);
    assert_eq!(moves.len(), 2, "{moves:?}");
    assert!(moves.iter().all(|m| m.from == "arch" && m.to == "research"), "{moves:?}");

    // After the move both clusters have work covered: another pass moves nobody back.
    let moved_research = demand("research", 2, 2, 2);
    let moved_arch = demand("arch", 2, 0, 0);
    assert!(plan_moves(&[moved_research, moved_arch], &pools).is_empty());

    // Once research's work finishes and arch's waiting tasks turn ready, agents move back.
    let arch_ready = demand("arch", 2, 0, 2);
    let finished_research = demand("research", 2, 2, 0);
    let pools = movable(&[("research", &["a-1", "a-2"]), ("arch", &[])]);
    let moves = plan_moves(&[finished_research, arch_ready], &pools);
    assert_eq!(moves.len(), 2, "{moves:?}");
    assert!(moves.iter().all(|m| m.from == "research" && m.to == "arch"), "{moves:?}");
}
