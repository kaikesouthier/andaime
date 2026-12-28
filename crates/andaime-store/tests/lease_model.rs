//! Lease-model integration tests through the public store API: monotonic lease edits, claim
//! sync/rebuild across a policy switch, and the hard-vs-soft dispatch rules.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_store::lease::{Lease, LeasePolicy};
use andaime_store::{
    ClaimUpsert, DispatchOutcome, LeaseMode, LeasePatch, LeaseProblem, LeaseRelease, NewAgent, NewTask, Store, TaskData,
};

async fn open() -> (tempfile::TempDir, Store, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run = store.current_run("p").await.unwrap().id;
    (dir, store, run)
}

async fn add_agent(s: &Store, run: i64, id: &str) {
    s.upsert_agent(NewAgent { id: id.into(), run_id: run, cluster: "build".into(), role: "builder".into() })
        .await
        .unwrap();
}

fn task(key: &str, kind: &str, files: &[&str], exclusive: &[&str], mode: LeaseMode) -> NewTask {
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
            exclusive: exclusive.iter().map(|e| (*e).to_owned()).collect(),
            lease_mode: mode,
            ..TaskData::default()
        },
    }
}

fn dispatch_data() -> TaskData {
    TaskData { worker: Some("w-1".into()), ..TaskData::default() }
}

#[tokio::test]
async fn migration_policy_switch_and_claim_sync_stay_coherent_with_the_stored_lease() {
    let (_d, s, run) = open().await;
    add_agent(&s, run, "builder-01").await;
    add_agent(&s, run, "builder-02").await;
    let ids = s
        .add_tasks(
            run,
            vec![
                task("a", "build", &["docs/**"], &[], LeaseMode::Serial),
                task("b", "build", &["docs/a.md"], &[], LeaseMode::Serial),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-01", "w-1", dispatch_data(), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    let before = s.claim_rows(run).await.unwrap();
    let hard: Vec<String> = before[0].claim.hard.iter().map(|x| x.raw().to_owned()).collect();
    assert_eq!(hard, ["docs/**"]);

    // Migration converts the non-terminal serial rows to optimistic; their task data changes
    // while the claim rows stay stale (tasks.rs does not refresh them). Conflict checks must
    // follow the stored task row, so the migrated optimistic overlap is soft write intent.
    let migrated = s.migrate_leases_to_optimistic(run).await.unwrap().unwrap();
    assert!(migrated.contains(&ids[0]) && migrated.contains(&ids[1]), "{migrated:?}");
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-02", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed,
        "the migrated optimistic row is soft write intent even with a stale serial claim row"
    );

    // Rebuild the claims from the stored rows under the optimistic policy.
    let mut upserts = Vec::new();
    for id in &ids {
        let row = s.task(id).await.unwrap().unwrap();
        let lease = Lease::of_task(&row, LeasePolicy::Optimistic);
        assert!(lease.hard.is_empty(), "{id} is optimistic soft intent");
        assert!(!lease.writes.is_empty(), "{id} still declares write intent");
        upserts.push(ClaimUpsert {
            task_id: id.clone(),
            agent_id: row.owner.clone().unwrap_or_default(),
            claim: lease.claim(row.data.claims),
        });
    }
    s.sync_claims(run, &upserts, &[]).await.unwrap();
    let rows = s.claim_rows(run).await.unwrap();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert!(row.claim.hard.is_empty(), "{} still carries hard scopes", row.task_id);
        assert!(!row.claim.writes.is_empty(), "{} lost its write intent", row.task_id);
    }
    // Repeating the sync is idempotent.
    s.sync_claims(run, &upserts, &[]).await.unwrap();
    assert_eq!(s.claim_rows(run).await.unwrap(), rows);

    // Switching the policy back to Legacy makes the same stored rows serial hard again (the
    // kill switch), and the claim rebuild carries those hard scopes.
    let row_b = s.task(&ids[1]).await.unwrap().unwrap();
    let legacy = Lease::of_task(&row_b, LeasePolicy::Legacy);
    assert!(!legacy.hard.is_empty());
}

#[tokio::test]
async fn narrow_and_release_are_monotonic_validated_and_refresh_claims() {
    let (_d, s, run) = open().await;
    add_agent(&s, run, "builder-01").await;
    let mut t = task("a", "build", &["docs/**", "src/**"], &["resource:db"], LeaseMode::Serial);
    t.data.reads = vec!["spec/design.md".into()];
    s.add_tasks(run, vec![t]).await.unwrap().unwrap();
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", dispatch_data(), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );

    // Blank entries are refused before anything changes.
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
    assert!(matches!(blank, LeaseProblem::InvalidEntry { ref field, .. } if field == "files"), "{blank:?}");
    assert_eq!(s.task("T-001").await.unwrap().unwrap().data.lease_rev, 0);

    // A non-subset is refused.
    let widen = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["tests/**".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(widen, LeaseProblem::NotSubset { ref field, .. } if field == "files"), "{widen:?}");

    // A valid narrow updates the row and its active claim in the same write.
    let change = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((change.lease_rev, change.files), (1, vec!["docs/a.md".to_owned()]));
    let claim = s.claim_rows(run).await.unwrap().remove(0);
    let writes: Vec<String> = claim.claim.writes.iter().map(|x| x.raw().to_owned()).collect();
    assert_eq!(writes, ["docs/a.md", "resource:db"]);

    // A stale revision is refused without writing.
    let stale = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { reads: Some(Vec::new()), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(stale, LeaseProblem::StaleRev { current: 1, given: 0, .. }), "{stale:?}");

    // Removing the last files entry would widen a build task to any-file.
    let widen_release = s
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
    assert_eq!(widen_release, LeaseProblem::WouldWiden);

    // Releasing reads and the exclusive scope succeeds and refreshes the active claim.
    let change = s
        .release_lease(
            run,
            "T-001",
            1,
            &LeaseRelease {
                exclusive: vec!["resource:db".into()],
                reads: vec!["spec/design.md".into()],
                ..Default::default()
            },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((change.lease_rev, change.exclusive.len(), change.reads.len()), (2, 0, 0));
    let claim = s.claim_rows(run).await.unwrap().remove(0);
    assert_eq!(claim.claim.writes.len(), 1);
    assert_eq!(claim.claim.writes[0].raw(), "docs/a.md");

    // Releasing an entry that is not present is refused.
    let missing = s
        .release_lease(
            run,
            "T-001",
            2,
            &LeaseRelease { files: vec!["nope.rs".into()], ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(missing, LeaseProblem::NotPresent { ref field, .. } if field == "files"), "{missing:?}");
}

#[tokio::test]
async fn optimistic_research_empty_any_and_exclusive_claims_follow_the_hard_soft_split() {
    let (_d, s, run) = open().await;
    for i in 1..=4 {
        add_agent(&s, run, &format!("builder-{i:02}")).await;
    }
    let ids = s
        .add_tasks(
            run,
            vec![
                task("r", "research", &["docs/**"], &[], LeaseMode::Serial),
                task("w", "build", &["docs/a.md"], &[], LeaseMode::Optimistic),
                task("any", "build", &[], &[], LeaseMode::Optimistic),
                task("serial", "build", &["docs/**"], &[], LeaseMode::Serial),
            ],
        )
        .await
        .unwrap()
        .unwrap();

    // Research files are advisory under the optimistic policy: no claim, no hard conflict.
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-01", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert!(s.claim_rows(run).await.unwrap().is_empty(), "read-only research holds no claim");
    // Overlapping optimistic writers and an optimistic any-file writer are all soft intent.
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-02", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(
        s.dispatch_task_leased(&ids[2], "builder-03", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed,
        "optimistic any-file write intent does not hard-block another optimistic writer"
    );
    // A serial row is a hard waiter against the optimistic holder's writes.
    assert_eq!(
        s.dispatch_task_leased(&ids[3], "builder-04", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Conflict { holder: ids[1].clone() }
    );

    // Exclusive resources serialize in either mode, with disjoint files.
    let run2 = s.new_run("exclusive").await.unwrap().id;
    add_agent(&s, run2, "builder-11").await;
    add_agent(&s, run2, "builder-12").await;
    let ids = s
        .add_tasks(
            run2,
            vec![
                task("x", "build", &["src/**"], &["resource:db"], LeaseMode::Optimistic),
                task("y", "build", &["lib/**"], &["resource:db"], LeaseMode::Optimistic),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-11", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-12", "w-1", dispatch_data(), LeasePolicy::Optimistic).await.unwrap(),
        DispatchOutcome::Conflict { holder: ids[0].clone() }
    );

    // Under Legacy, `files: []` is a serial universal (Any) hard claim that blocks writers.
    let run3 = s.new_run("legacy").await.unwrap().id;
    add_agent(&s, run3, "builder-21").await;
    add_agent(&s, run3, "builder-22").await;
    let ids = s
        .add_tasks(
            run3,
            vec![
                task("u", "build", &[], &[], LeaseMode::Serial),
                task("v", "build", &["docs/a.md"], &[], LeaseMode::Serial),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.dispatch_task_leased(&ids[0], "builder-21", "w-1", dispatch_data(), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Claimed
    );
    assert_eq!(
        s.dispatch_task_leased(&ids[1], "builder-22", "w-1", dispatch_data(), LeasePolicy::Legacy).await.unwrap(),
        DispatchOutcome::Conflict { holder: ids[0].clone() }
    );
}
