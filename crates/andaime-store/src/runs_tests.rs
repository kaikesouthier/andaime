use super::*;
use crate::testing::store;

#[tokio::test]
async fn a_project_keeps_its_open_run() {
    let (_d, s) = store().await;
    let r1 = s.current_run("demo").await.unwrap();
    assert_eq!(s.current_run("demo").await.unwrap(), r1);
    assert_eq!(s.run_number(&r1).await.unwrap(), 1);
    let other = s.current_run("other").await.unwrap();
    assert_ne!(other.id, r1.id);
    assert_eq!(s.run_number(&other).await.unwrap(), 1);
    s.set_run_paused(r1.id, true).await.unwrap();
    assert!(s.current_run("demo").await.unwrap().paused);
}

fn task(key: &str) -> crate::NewTask {
    crate::NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: crate::TaskData::default(),
    }
}

#[tokio::test]
async fn a_run_is_done_once_and_only_with_no_task_open_and_stays_current() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap();
    assert!(!run.is_done());
    s.add_tasks(run.id, vec![task("a"), task("b"), task("c")]).await.unwrap().unwrap();
    s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
    assert_eq!(s.task_tally(run.id).await.unwrap(), TaskTally { total: 3, open: vec!["T-002".into(), "T-003".into()] });
    assert_eq!(
        s.finish_run(run.id, Some("abc"), "done").await.unwrap(),
        RunEnd::Open(vec!["T-002".into(), "T-003".into()]),
        "held and ready tasks are open"
    );
    s.set_task_state("T-002", TaskState::Replaced, None).await.unwrap();
    s.set_task_state("T-003", TaskState::Merged, None).await.unwrap();
    let RunEnd::Done(done) = s.finish_run(run.id, Some("abc"), "3 tests passed").await.unwrap() else {
        panic!("the run should be done")
    };
    assert!(done.is_done());
    assert_eq!((done.done_commit.as_deref(), done.done_summary.as_deref()), (Some("abc"), Some("3 tests passed")));
    let current = s.current_run("demo").await.unwrap();
    assert_eq!(current, done, "a done run stays the current run: no new one starts");
    assert_eq!(s.run_by_id(run.id).await.unwrap(), Some(done.clone()));
    assert_eq!(s.finish_run(run.id, Some("def"), "again").await.unwrap(), RunEnd::AlreadyDone(done));
    assert_eq!(s.finish_run(999, None, "x").await.unwrap(), RunEnd::Missing);

    // A done run takes no new task.
    let refused = s.add_tasks(run.id, vec![task("late")]).await.unwrap();
    assert_eq!(refused, Err(crate::TaskProblem::RunDone));
    assert_eq!(s.task_tally(run.id).await.unwrap().total, 3);
}

#[tokio::test]
async fn mains_verdict_is_kept_with_its_commit_and_samples_the_chart() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    assert_eq!(s.main_test(run).await.unwrap(), None);
    let failed = MainTest {
        commit: "abc".into(),
        passed: false,
        tests: Some(TestCounts { passed: 3, failed: 2 }),
        detail: "3 passed, 2 failed".into(),
        at: 5,
        env: String::new(),
    };
    s.record_main_test(run, &failed).await.unwrap();
    assert_eq!(s.main_test(run).await.unwrap(), Some(failed));
    let passed =
        MainTest { commit: "def".into(), passed: true, tests: None, detail: String::new(), at: 6, env: String::new() };
    s.record_main_test(run, &passed).await.unwrap();
    assert_eq!(s.main_test(run).await.unwrap(), Some(passed), "the latest verdict replaces the one before");
    let samples = s.test_samples(run).await.unwrap();
    assert_eq!(samples, [TestSample { at: 5, passing: 3, defined: 5 }], "a verdict without counts adds no sample");
}

#[tokio::test]
async fn main_test_env_defaults_empty_and_round_trips() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let old: MainTest = serde_json::from_str(r#"{"commit":"abc","passed":true,"tests":null,"at":1}"#).unwrap();
    assert_eq!(old.env, "", "an old verdict without an environment digest reads as cache-off");
    let test = MainTest {
        commit: "abc".into(),
        passed: true,
        tests: Some(TestCounts { passed: 2, failed: 0 }),
        detail: String::new(),
        at: 7,
        env: "e".repeat(64),
    };
    s.record_main_test(run, &test).await.unwrap();
    assert_eq!(s.main_test(run).await.unwrap(), Some(test));
}

#[tokio::test]
async fn counts_samples_and_reviews_read_what_was_written() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap();
    let id = run.id;
    s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES ('a1', {id}, 'core', 'build', 'busy', 0);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at) VALUES ('a2', {id}, 'core', 'build', 'busy', 0);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at, origin, paused_reason)
                     VALUES ('gone', {id}, 'core', 'build', 'stopped', 0, 'extra', 'pool: retired');
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t1', {id}, 'core', 'x', 'done', 0);
                 INSERT INTO test_samples VALUES ({id}, 20, 3, 10);
                 INSERT INTO test_samples VALUES ({id}, 10, 1, 10);
                 INSERT INTO reviews (run_id, at, summary) VALUES ({id}, 5, 'old');
                 INSERT INTO reviews (run_id, at, summary) VALUES ({id}, 9, 'new');"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();
    let agents = s.agent_counts(id).await.unwrap();
    assert_eq!(
        agents,
        [AgentCount { cluster: "core".into(), state: "busy".into(), n: 2 }],
        "who retired is not counted"
    );
    assert_eq!(s.task_counts(id).await.unwrap(), [("done".to_owned(), 1)]);
    let at: Vec<_> = s.test_samples(id).await.unwrap().into_iter().map(|t| t.at).collect();
    assert_eq!(at, [10, 20]);
    let reviews: Vec<_> = s.recent_reviews(id, 1).await.unwrap().into_iter().map(|r| r.summary).collect();
    assert_eq!(reviews, ["new"]);
}

#[tokio::test]
async fn merged_tasks_are_counted_by_cluster_from_the_index() {
    let (_d, s) = store().await;
    let id = s.current_run("demo").await.unwrap().id;
    s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t1', {id}, 'web', 'x', 'merged', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t2', {id}, 'core', 'x', 'merged', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t3', {id}, 'core', 'x', 'merged', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t4', {id}, 'core', 'x', 'replaced', 0);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('t5', {id}, 'study', 'x', 'ready', 0);"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();
    assert_eq!(s.merged_by_cluster(id).await.unwrap(), [("core".to_owned(), 2), ("web".to_owned(), 1)]);
    let plan: Vec<String> =
        s.db.read(|c| {
            query_all(
                c,
                &format!("EXPLAIN QUERY PLAN {MERGED_BY_CLUSTER}"),
                [1],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(plan.iter().any(|l| l.contains("tasks_by_run (run_id=? AND state=?)")), "{plan:?}");
}

/// The Overview asks for the run with every build: an open one is read, not queued behind the
/// writes. A store that takes no writes any more shows which it was.
#[tokio::test]
async fn an_open_run_is_found_without_the_writer() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap();
    s.close().await;
    assert_eq!(s.current_run("demo").await.unwrap(), run);
    assert!(matches!(s.current_run("new").await, Err(StoreError::Closed)), "a new run is written");
}
