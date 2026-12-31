//! A claim lives as long as its task holds the files.

use super::*;
use crate::claims::DispatchOutcome;
use crate::claims::tests::{add_agent, claim_and_finish, claim_gate_attempt, dispatch_data, is_active, new_task};
use crate::lease::{Lease, LeasePolicy};
use crate::testing::store;
use crate::{AttemptEnd, AttemptTimings, GateCheck, LeasePatch, LeaseRelease, TaskData, TaskState, TestCounts};

#[tokio::test]
async fn stale_generation_claims_are_ignored_and_sync_replaces_them() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    s.add_tasks(run, vec![new_task("a", "build", &["src/**"]), new_task("b", "build", &["docs/**"])])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(s.claim_rows(run).await.unwrap()[0].generation, 1);
    // The task moved to generation 2 while the claim row still says 1: it is stale.
    s.db.write(move |c| {
        c.execute("UPDATE tasks SET data = json_set(data, '$.claims', 2) WHERE id = 'T-001'", [])
            .ctx("bump claims")
            .map(drop)
    })
    .await
    .unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-002", "builder-02", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed,
        "the stale claim does not conflict"
    );

    // sync_claims rewrites T-001 at its stored generation 2, even though generation 1's row exists.
    let task = s.task("T-001").await.unwrap().unwrap();
    let lease = Lease::of_task(&task, LeasePolicy::Legacy);
    let up =
        ClaimUpsert { task_id: "T-001".into(), agent_id: "builder-01".into(), claim: lease.claim(task.data.claims) };
    s.sync_claims(run, std::slice::from_ref(&up), &[]).await.unwrap();
    s.sync_claims(run, std::slice::from_ref(&up), &[]).await.unwrap();
    let rows = s.claim_rows(run).await.unwrap();
    let t1 = rows.iter().find(|r| r.task_id == "T-001").unwrap();
    assert_eq!((t1.generation, t1.agent_id.as_str()), (2, "builder-01"));
    assert_eq!(rows.iter().filter(|r| r.task_id == "T-001").count(), 1, "only one active claim per task");
    let raw: i64 =
        s.db.read(move |c| {
            crate::query::query_value(
                c,
                "SELECT COUNT(*) FROM task_claims WHERE task_id = 'T-001' AND active = 0 AND generation = 1",
                [],
                |r| r.get(0),
                "count inactive claims",
            )
        })
        .await
        .unwrap();
    assert_eq!(raw, 1, "the old generation row is deactivated, not deleted");

    // Reassign then dispatch writes generation N+1 and leaves the old row inactive.
    s.set_task_state("T-001", TaskState::Ready, Some(None)).await.unwrap();
    assert!(s.claim_rows(run).await.unwrap().iter().all(|r| r.task_id != "T-001"), "reassign releases the claim");
    s.set_agent_work("builder-01", None, None).await.unwrap();
    let out =
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(0), LeasePolicy::Legacy).await.unwrap();
    assert_eq!(out, DispatchOutcome::Claimed);
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(t.data.claims, 3, "generation follows the stored claim count");
    let claims = s.claim_rows(run).await.unwrap();
    let t1 = claims.iter().find(|r| r.task_id == "T-001").unwrap();
    assert_eq!(t1.generation, 3);
    let active_old: i64 =
        s.db.read(move |c| {
            crate::query::query_value(
                c,
                "SELECT COUNT(*) FROM task_claims WHERE task_id = 'T-001' AND active = 0",
                [],
                |r| r.get(0),
                "count inactive claims",
            )
        })
        .await
        .unwrap();
    assert_eq!(active_old, 2, "generations 1 and 2 are inactive");
}

#[tokio::test]
async fn claims_live_from_dispatch_through_finish_gate_and_the_legacy_terminal_transitions() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    s.add_tasks(
        run,
        vec![
            new_task("a", "build", &["src/**"]),
            new_task("b", "build", &["docs/**"]),
            new_task("c", "build", &["tests/**"]),
        ],
    )
    .await
    .unwrap()
    .unwrap();

    // finish_task(Gate) keeps the claim; gate_merged deactivates it.
    let gate = claim_and_finish(&s, run, "T-001", "builder-01").await;
    assert!(is_active(&s, run, "T-001").await, "the gate holds the lease");
    let t = s.task("T-001").await.unwrap().unwrap();
    s.gate_merged(gate, "T-001", &[], "commit", &t.data, None, None).await.unwrap();
    assert!(!is_active(&s, run, "T-001").await, "merged releases the claim");

    // gate_sent_back keeps it; gate_held (paused) deactivates it.
    let gate = claim_and_finish(&s, run, "T-002", "builder-02").await;
    let t = s.task("T-002").await.unwrap().unwrap();
    s.gate_sent_back(gate, "T-002", &[], "fix it", &t.data).await.unwrap();
    assert!(is_active(&s, run, "T-002").await, "sent back still holds the lease");
    s.gate_held(gate, "T-002", None, "held for the overseer", &t.data).await.unwrap();
    assert!(!is_active(&s, run, "T-002").await, "a held task releases its claim");

    // set_task_state(Ready) (reassign) deactivates; release_task and release_unheld_tasks do too.
    assert_eq!(
        s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert!(is_active(&s, run, "T-003").await);
    s.set_task_state("T-003", TaskState::Ready, Some(None)).await.unwrap();
    assert!(!is_active(&s, run, "T-003").await, "reassign releases the claim");
    s.set_agent_work("builder-01", None, None).await.unwrap();

    assert_eq!(
        s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert!(s.release_task("T-003", "builder-01").await.unwrap());
    assert!(!is_active(&s, run, "T-003").await, "release_task releases the claim");
    s.set_agent_work("builder-01", None, None).await.unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let data = s.task("T-003").await.unwrap().unwrap().data;
    assert!(s.park_agent("builder-01", "T-003", None, "paused").await.unwrap());
    assert!(!is_active(&s, run, "T-003").await, "park_agent releases the claim");
    assert!(data.files.len() == 1, "the task data stays");
    s.set_agent_hold("builder-01", crate::AgentState::Idle, "").await.unwrap();

    // release_unheld_tasks deactivates the claim of a running task no agent holds.
    assert_eq!(
        s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    s.set_agent_work("builder-01", None, None).await.unwrap();
    let released = s.release_unheld_tasks(run).await.unwrap();
    assert!(released.contains(&"T-003".to_owned()));
    assert!(!is_active(&s, run, "T-003").await, "release_unheld_tasks releases the claim");

    // set_task_data deactivates because it can rewrite lease fields.
    assert_eq!(
        s.dispatch_task_leased("T-003", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let data = s.task("T-003").await.unwrap().unwrap().data;
    s.set_task_data("T-003", &data).await.unwrap();
    assert!(!is_active(&s, run, "T-003").await, "set_task_data releases the claim");

    // retire (split/replace) deactivates a stuck task's claim.
    s.set_task_state("T-003", TaskState::Paused, None).await.unwrap();
    let row = s.task("T-003").await.unwrap().unwrap();
    let lease = Lease::of_task(&row, LeasePolicy::Legacy);
    s.sync_claims(
        run,
        &[ClaimUpsert { task_id: "T-003".into(), agent_id: "builder-01".into(), claim: lease.claim(row.data.claims) }],
        &[],
    )
    .await
    .unwrap();
    assert!(is_active(&s, run, "T-003").await);
    let added = s
        .add_tasks_with(
            run,
            vec![new_task("piece", "build", &["tests/**"])],
            crate::BatchOptions { replaces: Some("T-003".into()), marker: None },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(added, ["T-004"]);
    assert!(!is_active(&s, run, "T-003").await, "retire releases the claim");
}

#[tokio::test]
async fn strict_gate_attempt_transitions_deactivate_or_keep_the_claim() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    s.add_tasks(
        run,
        vec![
            new_task("a", "build", &["src/**"]),
            new_task("b", "build", &["docs/**"]),
            new_task("c", "build", &["tests/**"]),
            new_task("d", "build", &["lib/**"]),
        ],
    )
    .await
    .unwrap()
    .unwrap();

    // Strict merged deactivates.
    let gate = claim_and_finish(&s, run, "T-001", "builder-01").await;
    let attempt = claim_gate_attempt(&s, gate, 0, "T-001").await;
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    assert!(
        s.attempt_ready(
            attempt.id,
            &checks,
            Some(TestCounts { passed: 1, failed: 0 }),
            None,
            None,
            &AttemptTimings::default()
        )
        .await
        .unwrap()
    );
    assert!(is_active(&s, run, "T-001").await);
    assert!(
        s.gate_attempt_merged(attempt.id, gate, "T-001", &checks, "commit", &TaskData::default(), None, None)
            .await
            .unwrap()
            .is_some()
    );
    assert!(!is_active(&s, run, "T-001").await, "strict merged releases the claim");

    // Strict unmerged to SentBack keeps it, then Held deactivates it.
    let gate = claim_and_finish(&s, run, "T-002", "builder-01").await;
    let attempt = claim_gate_attempt(&s, gate, 0, "T-002").await;
    assert!(
        s.gate_attempt_unmerged(
            attempt.id,
            gate,
            "T-002",
            AttemptEnd::SentBack,
            None,
            "conflict",
            "merge conflict",
            &TaskData::default()
        )
        .await
        .unwrap()
    );
    assert!(is_active(&s, run, "T-002").await, "sent back holds the gate reservation");
    let gate = s.gate_enter(run, "T-002").await.unwrap();
    let attempt = claim_gate_attempt(&s, gate, 1, "T-002").await;
    assert!(
        s.gate_attempt_unmerged(
            attempt.id,
            gate,
            "T-002",
            AttemptEnd::Held,
            None,
            "max_send_backs",
            "held",
            &TaskData::default()
        )
        .await
        .unwrap()
    );
    assert!(!is_active(&s, run, "T-002").await, "held releases the claim");

    // gate_hold_entry deactivates.
    let gate = claim_and_finish(&s, run, "T-003", "builder-01").await;
    assert!(gate > 0);
    assert!(is_active(&s, run, "T-003").await);
    assert!(s.gate_hold_entry(gate, "T-003", "infra", "too many failures", None, &TaskData::default()).await.unwrap());
    assert!(!is_active(&s, run, "T-003").await, "gate_hold_entry releases the claim");

    // gate_attempt_legacy_merged deactivates.
    let gate = claim_and_finish(&s, run, "T-004", "builder-01").await;
    assert!(is_active(&s, run, "T-004").await);
    assert!(
        s.gate_attempt_legacy_merged(
            gate,
            "T-004",
            0,
            "gate/p",
            "gate/T-004",
            "commit",
            &[],
            &TaskData::default(),
            None,
            None
        )
        .await
        .unwrap()
        .is_some()
    );
    assert!(!is_active(&s, run, "T-004").await, "legacy recovered merge releases the claim");
}

#[tokio::test]
async fn narrow_and_release_lease_refresh_the_active_claim() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    s.add_tasks(run, vec![new_task("a", "build", &["docs/**", "src/**"])]).await.unwrap().unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    s.narrow_lease(
        run,
        "T-001",
        0,
        &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
        LeasePolicy::Legacy,
    )
    .await
    .unwrap()
    .unwrap();
    let rows = s.claim_rows(run).await.unwrap();
    let writes: Vec<String> = rows[0].claim.writes.iter().map(|s| s.raw().to_owned()).collect();
    assert_eq!(writes, ["docs/a.md"], "the claim follows the narrowed lease");
    let hard: Vec<String> = rows[0].claim.hard.iter().map(|s| s.raw().to_owned()).collect();
    assert_eq!(hard, ["docs/a.md"]);

    let refused = s
        .release_lease(
            run,
            "T-001",
            1,
            &LeaseRelease { files: vec!["docs/a.md".into()], ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused, crate::LeaseProblem::WouldWiden);
    let rows = s.claim_rows(run).await.unwrap();
    assert_eq!(rows[0].claim.hard.len(), 1, "the refused release changed nothing");
}
