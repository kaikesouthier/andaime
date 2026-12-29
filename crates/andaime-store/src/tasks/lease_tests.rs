//! A lease only gets smaller, and nobody overwrites a newer one.

use super::*;
use crate::tasks::testkit::{agent, leased_task};
use crate::testing::store;

#[tokio::test]
async fn narrow_lease_cas_rejects_stale_rev_and_non_subsets() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(
        run,
        vec![
            leased_task(
                "a",
                "build",
                &["docs/research/*.md", "src/**"],
                &["resource:db", "migrations/**"],
                &["docs/**"],
            ),
            leased_task("empty", "build", &[], &[], &[]),
            leased_task("r", "research", &["docs/research/*.md"], &[], &[]),
            leased_task("rempty", "research", &[], &[], &[]),
        ],
    )
    .await
    .unwrap()
    .unwrap();

    // Stale revision and invalid entries.
    let stale = s
        .narrow_lease(
            run,
            "T-001",
            7,
            &LeasePatch { files: Some(vec!["src/a.rs".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(stale, LeaseProblem::StaleRev { current: 0, given: 7, .. }), "{stale:?}");
    let empty =
        s.narrow_lease(run, "T-001", 0, &LeasePatch::default(), LeasePolicy::Legacy).await.unwrap().unwrap_err();
    assert_eq!(empty, LeaseProblem::Empty);
    let invalid = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["resource:db".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(invalid, LeaseProblem::InvalidEntry { ref field, .. } if field == "files"), "{invalid:?}");

    // A concrete file inside the old glob is a subset; a different suffix or path is not.
    let non_subset = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/research/topic.txt".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(non_subset, LeaseProblem::NotSubset { ref entry, .. } if entry == "docs/research/topic.txt"));
    let too_wide = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/**".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(too_wide, LeaseProblem::NotSubset { .. }));
    let resource_swap = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { exclusive: Some(vec!["resource:cache".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(resource_swap, LeaseProblem::NotSubset { ref field, .. } if field == "exclusive"));

    let change = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch {
                files: Some(vec!["docs/research/topic.md".into(), "src/lib.rs".into()]),
                exclusive: Some(vec!["resource:db".into()]),
                reads: Some(vec!["docs/spec.md".into()]),
            },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.lease_rev, 1);
    assert_eq!(change.files, ["docs/research/topic.md", "src/lib.rs"]);
    let stored = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((stored.data.lease_rev, stored.data.exclusive.len()), (1, 1));
    let old_rev = s
        .narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["src/lib.rs".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(old_rev, LeaseProblem::StaleRev { current: 1, given: 0, .. }));

    // Emptying `files` on a build task would make it any-file; a research task may become read-only.
    let widen = s
        .narrow_lease(run, "T-001", 1, &LeasePatch { files: Some(vec![]), ..Default::default() }, LeasePolicy::Legacy)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(widen, LeaseProblem::WouldWiden);
    // An empty new list on a build task whose old list is already empty is a no-op.
    let noop = s
        .narrow_lease(run, "T-002", 0, &LeasePatch { files: Some(vec![]), ..Default::default() }, LeasePolicy::Legacy)
        .await
        .unwrap()
        .unwrap();
    assert!(noop.files.is_empty());
    // A universal old build lease (files: []) accepts any concrete narrowing.
    let universal = s
        .narrow_lease(
            run,
            "T-002",
            1,
            &LeasePatch { files: Some(vec!["src/a.rs".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(universal.files, ["src/a.rs"]);
    let research_empty = s
        .narrow_lease(run, "T-003", 0, &LeasePatch { files: Some(vec![]), ..Default::default() }, LeasePolicy::Legacy)
        .await
        .unwrap()
        .unwrap();
    assert!(research_empty.files.is_empty());
    let research_widen = s
        .narrow_lease(
            run,
            "T-004",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(research_widen, LeaseProblem::NotSubset { .. }));

    // Gate, merged and replaced tasks hold their lease.
    s.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
    let state = s
        .narrow_lease(run, "T-001", 1, &LeasePatch { reads: Some(vec![]), ..Default::default() }, LeasePolicy::Legacy)
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(state, LeaseProblem::State { ref state, .. } if state == "gate"), "{state:?}");
    assert!(matches!(
        s.narrow_lease(run, "T-404", 0, &LeasePatch { reads: Some(vec![]), ..Default::default() }, LeasePolicy::Legacy)
            .await
            .unwrap()
            .unwrap_err(),
        LeaseProblem::NotFound(id) if id == "T-404"
    ));
}

#[tokio::test]
async fn release_lease_removes_entries_keeps_build_files_non_empty() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(
        run,
        vec![
            leased_task("a", "build", &["src/a.rs", "docs/a.md"], &["resource:db", "migrations/**"], &["docs/**"]),
            leased_task("r", "research", &["docs/a.md"], &[], &[]),
        ],
    )
    .await
    .unwrap()
    .unwrap();
    let missing = s
        .release_lease(
            run,
            "T-001",
            0,
            &LeaseRelease { files: vec!["src/nope.rs".into()], ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(missing, LeaseProblem::NotPresent { ref field, .. } if field == "files"));
    let empty =
        s.release_lease(run, "T-001", 0, &LeaseRelease::default(), LeasePolicy::Legacy).await.unwrap().unwrap_err();
    assert_eq!(empty, LeaseProblem::Empty);
    let widened = s
        .release_lease(
            run,
            "T-001",
            0,
            &LeaseRelease { files: vec!["src/a.rs".into(), "docs/a.md".into()], ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(widened, LeaseProblem::WouldWiden);
    let change = s
        .release_lease(
            run,
            "T-001",
            0,
            &LeaseRelease {
                files: vec!["docs/a.md".into()],
                exclusive: vec!["resource:db".into()],
                reads: vec!["docs/**".into()],
            },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.lease_rev, 1);
    assert_eq!(
        (change.files.as_slice(), change.exclusive.as_slice(), change.reads.len()),
        (&["src/a.rs".to_owned()][..], &["migrations/**".to_owned()][..], 0)
    );
    // A research task's last file may go: it becomes read-only.
    let research = s
        .release_lease(
            run,
            "T-002",
            0,
            &LeaseRelease { files: vec!["docs/a.md".into()], ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(research.files.is_empty());
}

#[tokio::test]
async fn dispatch_task_keeps_a_lease_narrowed_after_the_dispatcher_snapshot() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.add_tasks(run, vec![leased_task("a", "build", &["docs/**"], &[], &[])]).await.unwrap().unwrap();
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
    // The dispatcher's snapshot still carries the old wide lease and revision.
    let snapshot = TaskData {
        branch: "task/T-001".into(),
        worker: Some("w-1".into()),
        claims: 1,
        files: vec!["docs/**".into()],
        ..TaskData::default()
    };
    assert!(s.dispatch_task("T-001", "builder-01", "w-1", snapshot).await.unwrap());
    let stored = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((stored.data.files.clone(), stored.data.lease_rev), (vec!["docs/a.md".to_owned()], 1));
    assert_eq!(stored.data.claims, 1, "the dispatcher's own fields are written");
}

#[tokio::test]
async fn migrate_leases_to_optimistic_converts_once_and_leaves_research_terminal_and_explicit_alone() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    let mut optimistic = leased_task("opt", "build", &["src/opt/**"], &[], &[]);
    optimistic.data.lease_mode = LeaseMode::Optimistic;
    optimistic.data.lease_rev = 5;
    let ids = s
        .add_tasks(
            run,
            vec![
                leased_task("a", "build", &["src/**"], &[], &[]),
                leased_task("b", "build", &["src/b/**"], &[], &[]),
                leased_task("r", "research", &["docs/**"], &[], &[]),
                leased_task("m", "build", &["src/m/**"], &[], &[]),
                leased_task("p", "build", &["src/p/**"], &[], &[]),
                optimistic,
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-001", "T-002", "T-003", "T-004", "T-005", "T-006"]);
    let t2 = s.task("T-002").await.unwrap().unwrap().data;
    assert!(s.claim_task("T-002", "builder-01", t2).await.unwrap());
    s.set_task_state("T-004", TaskState::Merged, None).await.unwrap();
    s.set_task_state("T-005", TaskState::Paused, None).await.unwrap();

    let migrated = s.migrate_leases_to_optimistic(run).await.unwrap().expect("first migration runs");
    assert_eq!(migrated, ["T-001", "T-002", "T-005"], "only non-terminal serial build tasks");
    assert_eq!(s.meta(&format!("lease_migration.{run}")).await.unwrap().as_deref(), Some("optimistic"));

    let mode = |t: &TaskData| (t.lease_mode, t.lease_rev);
    let get = |id: &str| {
        let s = s.clone();
        let id = id.to_owned();
        async move { s.task(&id).await.unwrap().unwrap().data }
    };
    let t1 = get("T-001").await;
    assert_eq!(mode(&t1), (LeaseMode::Optimistic, 1), "files become write intent and lease_rev bumps");
    assert_eq!(t1.files, ["src/**"], "files stay untouched");
    let t2 = get("T-002").await;
    assert_eq!(mode(&t2), (LeaseMode::Optimistic, 1));
    let research = get("T-003").await;
    assert_eq!(mode(&research), (LeaseMode::Serial, 0), "research is not migrated");
    let merged = get("T-004").await;
    assert_eq!(mode(&merged), (LeaseMode::Serial, 0), "terminal tasks keep their data");
    let paused = get("T-005").await;
    assert_eq!(mode(&paused), (LeaseMode::Optimistic, 1));
    let explicit = get("T-006").await;
    assert_eq!(mode(&explicit), (LeaseMode::Optimistic, 5), "an already optimistic row keeps its revision");

    // The marker makes the migration one-shot: a task created explicitly serial later is not
    // converted and a retry changes nothing.
    s.add_tasks(run, vec![leased_task("late", "build", &["src/late/**"], &[], &[])]).await.unwrap().unwrap();
    assert_eq!(s.migrate_leases_to_optimistic(run).await.unwrap(), None, "the marker stops a rerun");
    let late = get("T-007").await;
    assert_eq!(mode(&late), (LeaseMode::Serial, 0), "tasks created after the migration keep serial");

    // Another run has its own marker and migrates its own tasks.
    let other = s.current_run("q").await.unwrap().id;
    s.add_tasks(other, vec![leased_task("a", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap();
    let migrated = s.migrate_leases_to_optimistic(other).await.unwrap().expect("second run migrates");
    assert_eq!(migrated.len(), 1);
    assert_ne!(run, other);
}
