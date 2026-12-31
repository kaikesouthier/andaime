//! Research holds no files that others wait for.

use super::*;
use crate::claims::tests::{add_agent, dispatch_data, is_active, new_task};
use crate::claims::{ClaimUpsert, DispatchOutcome};
use crate::lease::{LeaseClaim, LeasePolicy};
use crate::testing::store;
use crate::{LeaseMode, LeasePatch, StoreError, TaskState};

#[tokio::test]
async fn research_waits_for_its_landing_without_a_gate_entry() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    for agent in ["researcher-01", "researcher-02"] {
        add_agent(&s, run, agent).await;
    }
    let mut after = new_task("c", "build", &["src/**"]);
    after.deps = vec!["a".into()];
    s.add_tasks(run, vec![new_task("a", "research", &["docs/a.md"]), new_task("b", "research", &["docs/b.md"]), after])
        .await
        .unwrap()
        .unwrap();
    let status = serde_json::json!({"summary": "s"});
    let files = vec!["docs/a.md".to_owned()];
    assert!(s.dispatch_task("T-001", "researcher-01", "w-1", dispatch_data(1)).await.unwrap());
    assert!(s.dispatch_task("T-002", "researcher-02", "w-1", dispatch_data(1)).await.unwrap());
    let other = s.hold_research(run, "T-001", "researcher-02", &status, &files, LeasePolicy::Legacy).await.unwrap();
    assert_eq!(other, FinishOutcome::NotYours);
    for (task, agent, file) in [("T-001", "researcher-01", "docs/a.md"), ("T-002", "researcher-02", "docs/b.md")] {
        let held = s.hold_research(run, task, agent, &status, &[file.to_owned()], LeasePolicy::Legacy).await.unwrap();
        assert_eq!(held, FinishOutcome::Done(Vec::new()));
    }
    let row = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((row.state, row.data.actual_files), (TaskState::Gate, files.clone()));
    assert!(s.gate_rows(run, 10).await.unwrap().is_empty());
    assert_eq!(s.task("T-003").await.unwrap().unwrap().state, TaskState::Waiting, "it needs the files");

    // One that goes through the gate after all no longer waits for a landing.
    s.gate_enter(run, "T-002").await.unwrap();
    let waiting: Vec<String> = s.research_waiting(run).await.unwrap().into_iter().map(|(id, _)| id).collect();
    assert_eq!(waiting, ["T-001"]);
    assert_eq!(s.research_landed(run, "T-002", "c0ffee").await.unwrap(), None);

    assert_eq!(s.research_landed(run, "T-001", "c0ffee").await.unwrap(), Some(vec!["T-003".to_owned()]));
    let row = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(row.state, TaskState::Merged);
    assert_eq!(row.data.result.unwrap()["landed"], "c0ffee");
    assert!(s.research_waiting(run).await.unwrap().is_empty());
    assert_eq!(s.research_landed(run, "T-001", "c0ffee").await.unwrap(), None);
}

#[tokio::test]
async fn optimistic_research_files_are_advisory_and_hold_no_claim_but_legacy_keeps_hard_lease() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    let ids = s
        .add_tasks(run, vec![new_task("r", "research", &["docs/**"]), new_task("b", "build", &["docs/a.md"])])
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-01", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert!(!is_active(&s, run, &ids[0]).await, "read-only research holds no active claim");
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-02", "w-1", dispatch_data(1), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed,
        "a research task's files are advisory under the optimistic policy"
    );

    // Legacy keeps research with explicit files as a serial hard lease.
    let legacy_run = s.new_run("legacy").await.unwrap().id;
    add_agent(&s, legacy_run, "builder-11").await;
    add_agent(&s, legacy_run, "builder-12").await;
    let ids = s
        .add_tasks(legacy_run, vec![new_task("r2", "research", &["docs/**"]), new_task("b2", "build", &["docs/a.md"])])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert!(is_active(&s, legacy_run, &ids[0]).await);
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Conflict { holder: ids[0].clone() }
    );
}

#[tokio::test]
async fn narrowing_a_research_task_to_read_only_releases_its_claim_and_blank_entries_are_refused() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "builder-01").await;
    s.add_tasks(run, vec![new_task("r", "research", &["docs/**"])]).await.unwrap().unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert!(is_active(&s, run, "T-001").await);
    let blank = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["  ".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(blank, crate::LeaseProblem::InvalidEntry { ref field, .. } if field == "files"), "{blank:?}");
    let change = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(Vec::new()), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(change.files.is_empty());
    assert!(!is_active(&s, run, "T-001").await, "the read-only lease releases its active claim");
    assert!(s.claim_rows(run).await.unwrap().is_empty());

    // sync_claims with a read-only claim also releases an active row rather than storing an empty one.
    let task = s.task("T-001").await.unwrap().unwrap();
    let read_only =
        LeaseClaim { generation: task.data.claims, mode: LeaseMode::Serial, hard: Vec::new(), writes: Vec::new() };
    s.sync_claims(
        run,
        &[ClaimUpsert { task_id: "T-001".into(), agent_id: "builder-01".into(), claim: read_only }],
        &[],
    )
    .await
    .unwrap();
    assert!(s.claim_rows(run).await.unwrap().is_empty(), "no empty claim row is stored");
}

#[tokio::test]
async fn hold_research_refuses_files_outside_a_lease_narrowed_while_the_task_ran() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    add_agent(&s, run, "researcher-01").await;
    s.add_tasks(run, vec![new_task("r", "research", &["docs/**"])]).await.unwrap().unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "researcher-01", "w-1", dispatch_data(1), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    // A concurrent narrow while the commit runs leaves the stored lease at docs/a.md only.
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
    let status = serde_json::json!({"summary": "s"});
    let err = s
        .hold_research(run, "T-001", "researcher-01", &status, &["docs/b.md".to_owned()], LeasePolicy::Legacy)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LeaseOutside { ref files } if files == "docs/b.md"), "{err:?}");
    let row = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(row.state, TaskState::Running, "the refused hold changed nothing");
    assert!(row.data.actual_files.is_empty());
    assert!(s.research_waiting(run).await.unwrap().is_empty());

    // A file inside the narrowed lease still holds.
    assert_eq!(
        s.hold_research(run, "T-001", "researcher-01", &status, &["docs/a.md".to_owned()], LeasePolicy::Legacy)
            .await
            .unwrap(),
        FinishOutcome::Done(Vec::new())
    );
    let row = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((row.state, row.data.actual_files), (TaskState::Gate, vec!["docs/a.md".to_owned()]));
}
