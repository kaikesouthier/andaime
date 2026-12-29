//! A task goes to one agent, and only when nobody holds what it needs.

use super::*;
use crate::testing::store;
use crate::{AttemptCarry, LeasePatch, NewAgent, NewTask};

pub(super) fn new_task(key: &str, kind: &str, files: &[&str]) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: kind.into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    }
}

pub(super) async fn add_agent(s: &Store, run: i64, id: &str) {
    s.upsert_agent(NewAgent { id: id.into(), run_id: run, cluster: "build".into(), role: "builder".into() })
        .await
        .unwrap();
}

pub(super) fn dispatch_data(claims: u32) -> TaskData {
    TaskData { branch: "task/T-001".into(), worker: Some("w-1".into()), claims, ..TaskData::default() }
}

#[tokio::test]
async fn concurrent_dispatch_cannot_double_claim_or_double_claim_a_serial_lease() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    s.add_tasks(run, vec![new_task("a", "build", &["src/**"]), new_task("b", "build", &["src/a.rs"])])
        .await
        .unwrap()
        .unwrap();

    // Two racing dispatches for the same task: one claim only.
    let (one, two) = tokio::join!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy),
        s.dispatch_task_leased("T-001", "builder-02", "w-1", dispatch_data(1), LeasePolicy::Legacy),
    );
    let outcomes = [one.unwrap(), two.unwrap()];
    assert_eq!(outcomes.iter().filter(|o| **o == DispatchOutcome::Claimed).count(), 1, "{outcomes:?}");
    assert_eq!(outcomes.iter().filter(|o| **o == DispatchOutcome::NotAvailable).count(), 1, "{outcomes:?}");
    // T-001 is running; T-002 overlaps it and conflicts whichever idle agent tries it.
    let holder = if outcomes[0] == DispatchOutcome::Claimed { "builder-01" } else { "builder-02" };
    let other = if holder == "builder-01" { "builder-02" } else { "builder-01" };
    let out = s.dispatch_task_leased("T-002", other, "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap();
    assert_eq!(out, DispatchOutcome::Conflict { holder: "T-001".into() });
    let loser = s.task("T-002").await.unwrap().unwrap();
    assert_eq!((loser.state, loser.owner.as_deref()), (TaskState::Ready, None));
    let agent = s.agent(other).await.unwrap().unwrap();
    assert_eq!((agent.state, agent.task_id.as_deref()), (crate::AgentState::Idle, None));
    let claims = s.claim_rows(run).await.unwrap();
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!((claims[0].task_id.as_str(), claims[0].agent_id.as_str()), ("T-001", holder));

    // Two overlapping serial tasks, two idle agents, at once: one claimed, one conflicted.
    let run2 = s.current_run("q").await.unwrap().id;
    add_agent(&s, run2, "q_builder-01").await;
    add_agent(&s, run2, "q_builder-02").await;
    s.add_tasks(run2, vec![new_task("c", "build", &["docs/**"]), new_task("d", "build", &["docs/a.md"])])
        .await
        .unwrap()
        .unwrap();
    let ids = ["T-003", "T-004"];
    let (a, b) = tokio::join!(
        s.dispatch_task_leased(ids[0], "q_builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy),
        s.dispatch_task_leased(ids[1], "q_builder-02", "w-1", dispatch_data(1), LeasePolicy::Legacy),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!([&a, &b].iter().filter(|o| ***o == DispatchOutcome::Claimed).count(), 1, "{a:?} {b:?}");
    assert!(
        matches!((&a, &b), (DispatchOutcome::Claimed, DispatchOutcome::Conflict { holder })
            if holder == "T-003")
            || matches!((&a, &b), (DispatchOutcome::Conflict { holder }, DispatchOutcome::Claimed)
                if holder == "T-004"),
        "{a:?} {b:?}"
    );
    let rows = s.claim_rows(run2).await.unwrap();
    assert_eq!(rows.len(), 1, "the conflict wrote no claim: {rows:?}");
    let loser_id = if a == DispatchOutcome::Claimed { ids[1] } else { ids[0] };
    assert_eq!(s.task(loser_id).await.unwrap().unwrap().state, TaskState::Ready);
}

#[tokio::test]
async fn dispatch_conflict_leaves_no_orphan_claim_or_agent_change() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    s.add_tasks(run, vec![new_task("a", "build", &["src/**"]), new_task("b", "build", &["src/a.rs"])])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let before = s.claim_rows(run).await.unwrap();
    let out =
        s.dispatch_task_leased("T-002", "builder-02", "w-2", dispatch_data(1), LeasePolicy::Legacy).await.unwrap();
    assert_eq!(out, DispatchOutcome::Conflict { holder: "T-001".into() });
    assert_eq!(s.claim_rows(run).await.unwrap(), before, "claims unchanged");
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Ready);
    let agent = s.agent("builder-02").await.unwrap().unwrap();
    assert_eq!(
        (agent.state, agent.task_id, agent.worker_id),
        (crate::AgentState::Idle, None, None),
        "the agent was never touched"
    );
}

#[tokio::test]
async fn a_task_held_for_repair_is_not_claimed() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    s.add_tasks(run, vec![new_task("a", "build", &["src/**"])]).await.unwrap().unwrap();
    // The dispatcher read the task before the planner held it.
    assert!(s.set_task_repair_pending("T-001", true).await.unwrap());
    let claim = || s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy);
    assert_eq!(claim().await.unwrap(), DispatchOutcome::NotAvailable);
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Ready);
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().task_id, None);
    assert!(s.set_task_repair_pending("T-001", false).await.unwrap());
    assert_eq!(claim().await.unwrap(), DispatchOutcome::Claimed);
}

#[tokio::test]
async fn a_task_handed_back_waits_for_a_decision_and_is_not_requeued() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    let mut task = new_task("a", "build", &["src/**"]);
    task.data.done_test = "python3 -m unittest tests.test_a".into();
    s.add_tasks(run, vec![task]).await.unwrap().unwrap();
    assert!(s.dispatch_task("T-001", "builder-01", "w-1", dispatch_data(1)).await.unwrap());
    let status = serde_json::json!({"summary": "s"});
    let back = |owner: &'static str| s.hand_back_task(run, "T-001", owner, &status, "blocked", "no such module");
    assert_eq!(back("builder-02").await.unwrap(), FinishOutcome::NotYours);
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Running);
    assert_eq!(back("builder-01").await.unwrap(), FinishOutcome::Done(Vec::new()));
    let row = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((row.state, row.owner.as_deref()), (TaskState::Paused, None));
    let failure = row.data.last_failure.unwrap();
    assert_eq!((failure.cause.as_str(), failure.reason.as_str()), ("blocked", "no such module"));
    assert_eq!(row.data.result, Some(status.clone()));
    assert!(s.claim_rows(run).await.unwrap().is_empty(), "its lease is free");
    let limits = crate::RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 1 };
    let actions = s.recover_paused_tasks(run, &limits, now_ms() + 3_600_000, LeasePolicy::Legacy).await.unwrap();
    assert!(actions.is_empty(), "{actions:?}");
    assert_eq!(back("builder-01").await.unwrap(), FinishOutcome::NotYours, "only once");
}

#[tokio::test]
async fn dispatch_validates_the_stored_lease_and_writes_the_claim_from_it() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    s.add_tasks(run, vec![new_task("a", "build", &["docs/b.md"]), new_task("b", "build", &["docs/**"])])
        .await
        .unwrap()
        .unwrap();
    // T-002's dispatcher snapshot still says docs/** but the stored lease was narrowed to
    // docs/a.md, which does not overlap T-001's docs/b.md.
    s.narrow_lease(
        run,
        "T-002",
        0,
        &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
        LeasePolicy::Legacy,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let stale = TaskData {
        branch: "task/T-002".into(),
        worker: Some("w-1".into()),
        claims: 1,
        files: vec!["docs/**".into()],
        ..TaskData::default()
    };
    assert_eq!(
        s.dispatch_task_leased("T-002", "builder-02", "w-1", stale, LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed,
        "the stored narrowed lease decides, not the stale snapshot"
    );
    let t2 = s.task("T-002").await.unwrap().unwrap();
    assert_eq!((t2.data.files.clone(), t2.data.lease_rev), (vec!["docs/a.md".to_owned()], 1));
    let claims = s.claim_rows(run).await.unwrap();
    let c2 = claims.iter().find(|r| r.task_id == "T-002").unwrap();
    let writes: Vec<String> = c2.claim.writes.iter().map(|s| s.raw().to_owned()).collect();
    assert_eq!(writes, ["docs/a.md"], "the claim carries the stored lease");
}

pub(super) async fn claim_and_finish(s: &Store, run: i64, task: &str, agent: &str) -> i64 {
    let data = dispatch_data(1);
    assert_eq!(
        s.dispatch_task_leased(task, agent, "w-1", data.clone(), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let mut done = s.task(task).await.unwrap().unwrap().data;
    done.branch = format!("task/{task}");
    let out = s.finish_task(run, task, agent, &done, crate::FinishTo::Gate, LeasePolicy::Legacy).await.unwrap();
    assert!(matches!(out, crate::FinishOutcome::Done(_)));
    s.set_agent_work(agent, None, None).await.unwrap();
    s.gate_rows(run, 10).await.unwrap().into_iter().find(|g| g.task_id == task).unwrap().id
}

pub(super) async fn is_active(s: &Store, run: i64, task: &str) -> bool {
    s.claim_rows(run).await.unwrap().iter().any(|r| r.task_id == task)
}

pub(super) async fn claim_gate_attempt(s: &Store, gate: i64, slot: u32, task: &str) -> crate::GateAttemptRow {
    let dir = format!("gate-attempts/p/{gate}.{slot}.a");
    let branch = format!("gate/{task}.{gate}.{slot}.a");
    let no = s.gate_attempt_next_no(gate).await.unwrap();
    s.claim_gate_attempt(gate, no, slot, "w-1", &dir, &branch, "fp", "", AttemptCarry::default())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn optimistic_overlaps_dispatch_together_while_serial_and_exclusive_still_conflict() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    for i in 1..=5 {
        add_agent(&s, run, &format!("builder-{i:02}")).await;
    }
    let mut t1 = new_task("a", "build", &["docs/**"]);
    t1.data.lease_mode = LeaseMode::Optimistic;
    let mut t2 = new_task("b", "build", &["docs/a.md"]);
    t2.data.lease_mode = LeaseMode::Optimistic;
    let serial = new_task("s", "build", &["docs/a.md"]);
    let mut ex1 = new_task("e1", "build", &["src/a.rs"]);
    ex1.data.lease_mode = LeaseMode::Optimistic;
    ex1.data.exclusive = vec!["resource:db".into()];
    let mut ex2 = new_task("e2", "build", &["src/b.rs"]);
    ex2.data.lease_mode = LeaseMode::Optimistic;
    ex2.data.exclusive = vec!["resource:db".into()];
    s.add_tasks(run, vec![t1, t2, serial, ex1, ex2]).await.unwrap().unwrap();

    // Soft write overlap never blocks dispatch of another optimistic writer.
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(
        s.dispatch_task_leased("T-002", "builder-02", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed,
        "optimistic write overlap is merge risk, not a hard conflict"
    );
    // A serial row overlapping an optimistic writer is a hard conflict (both directions).
    assert_eq!(
        s.dispatch_task_leased("T-003", "builder-03", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Conflict { holder: "T-001".into() }
    );
    // Exclusive resources serialize regardless of disjoint files and optimistic mode.
    assert_eq!(
        s.dispatch_task_leased("T-004", "builder-04", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(
        s.dispatch_task_leased("T-005", "builder-05", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Conflict { holder: "T-004".into() }
    );

    // Legacy is the kill switch: the same optimistic rows serialize.
    let legacy_run = s.new_run("legacy").await.unwrap().id;
    add_agent(&s, legacy_run, "builder-11").await;
    add_agent(&s, legacy_run, "builder-12").await;
    let mut a = new_task("la", "build", &["src/**"]);
    a.data.lease_mode = LeaseMode::Optimistic;
    let mut b = new_task("lb", "build", &["src/a.rs"]);
    b.data.lease_mode = LeaseMode::Optimistic;
    let ids = s.add_tasks(legacy_run, vec![a, b]).await.unwrap().unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Conflict { holder: ids[0].clone() }
    );
}

#[tokio::test]
async fn claim_conflicts_follow_the_stored_lease_not_stale_claim_scopes() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    let mut opt = new_task("a", "build", &["docs/**"]);
    opt.data.lease_mode = LeaseMode::Optimistic;
    let mut writer = new_task("b", "build", &["docs/a.md"]);
    writer.data.lease_mode = LeaseMode::Optimistic;
    let ids = s.add_tasks(run, vec![opt, writer]).await.unwrap().unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-01", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    // Simulate a stale serial claim snapshot (as a migration or missed refresh would leave
    // it): the stored row is optimistic soft intent, so it must not act as a hard lock.
    let task = s.task(&ids[0]).await.unwrap().unwrap();
    let stale = LeaseClaim {
        generation: task.data.claims,
        mode: LeaseMode::Serial,
        hard: vec![Scope::of("docs/**")],
        writes: vec![Scope::of("docs/**")],
    };
    s.sync_claims(run, &[ClaimUpsert { task_id: ids[0].clone(), agent_id: "builder-01".into(), claim: stale }], &[])
        .await
        .unwrap();
    assert_eq!(s.claim_rows(run).await.unwrap()[0].claim.hard.len(), 1, "the stale snapshot is stored");
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-02", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed,
        "the stored optimistic row decides, not the stale claim snapshot"
    );

    // The opposite stale snapshot (optimistic/empty scopes for a stored serial row) cannot
    // hide a hard lease either.
    let run2 = s.new_run("q").await.unwrap().id;
    add_agent(&s, run2, "builder-11").await;
    add_agent(&s, run2, "builder-12").await;
    let ids = s
        .add_tasks(run2, vec![new_task("c", "build", &["src/**"]), new_task("d", "build", &["src/a.rs"])])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let task = s.task(&ids[0]).await.unwrap().unwrap();
    let stale_soft = LeaseClaim {
        generation: task.data.claims,
        mode: LeaseMode::Optimistic,
        hard: Vec::new(),
        writes: vec![Scope::of("src/**")],
    };
    s.sync_claims(
        run2,
        &[ClaimUpsert { task_id: ids[0].clone(), agent_id: "builder-11".into(), claim: stale_soft }],
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Conflict { holder: ids[0].clone() },
        "the stored serial hard lease still blocks"
    );
}
