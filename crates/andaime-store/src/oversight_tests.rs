use super::FAILED_EXECS;
use crate::query::query_all;
use crate::testing::store;
use crate::workers::tests::enrolled;
use crate::{BatchOptions, NewAgent, NewExec, NewTask, Sql, TaskData, TaskProblem, TaskState};
use andaime_core::ToolOutput;
use serde_json::json;

fn task(key: &str, deps: &[&str]) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData::default(),
    }
}

fn replacing(old: &str) -> BatchOptions {
    BatchOptions { replaces: Some(old.into()), marker: None }
}

/// Review D: a split task stayed paused and its dependents waited on it forever.
#[tokio::test]
async fn a_replaced_task_is_retired_and_its_dependents_wait_on_the_new_tasks() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    // T-001 <- T-002 <- T-003, and T-004 on its own.
    s.add_tasks(run, vec![task("big", &[]), task("api", &["big"]), task("ui", &["api"]), task("logo", &[])])
        .await
        .unwrap()
        .unwrap();
    s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap();
    s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    let pieces = vec![task("parser", &["T-004"]), task("loader", &["parser"])];
    let ids = s.add_tasks_with(run, pieces, replacing("T-001")).await.unwrap().unwrap();
    assert_eq!(ids, ["T-005", "T-006"]);
    let big = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((big.state, big.owner), (TaskState::Replaced, None));
    assert_eq!(s.task("T-002").await.unwrap().unwrap().deps, ["T-005", "T-006"]);
    assert_eq!(s.task("T-003").await.unwrap().unwrap().deps, ["T-002"], "only direct dependents move");
    for id in ["T-004", "T-005", "T-006"] {
        s.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Ready);

    // Nothing new may wait on a replaced task.
    let e = s.add_tasks(run, vec![task("late", &["T-001"])]).await.unwrap().unwrap_err();
    assert!(matches!(e, TaskProblem::ReplacedDep(_, d) if d == "T-001"));
}

#[tokio::test]
async fn multi_target_replacement_repoints_all_dependents_and_records_lineage() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    // T-001 and T-002 are both needed by T-003, which T-004 waits on.
    s.add_tasks(run, vec![task("a", &[]), task("b", &[]), task("both", &["a", "b"]), task("after", &["both"])])
        .await
        .unwrap()
        .unwrap();
    let ids = s
        .add_tasks_with_admission(
            run,
            vec![task("x", &[]), task("y", &[]), task("z", &["x"])],
            BatchOptions::default(),
            vec!["T-001".into(), "T-002".into()],
            crate::AdmissionPolicy::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-005", "T-006", "T-007"]);
    for old in ["T-001", "T-002"] {
        let row = s.task(old).await.unwrap().unwrap();
        assert_eq!(row.state, TaskState::Replaced, "{old}");
        assert_eq!(row.data.replaced_by, ids, "{old} records every replacement");
    }
    let both = s.task("T-003").await.unwrap().unwrap();
    assert_eq!(both.deps, ["T-005", "T-006", "T-007"], "the dependent waits on every replacement");
    assert_eq!(s.task("T-004").await.unwrap().unwrap().deps, ["T-003"], "transitive dependents stay direct");
    let x = s.task("T-005").await.unwrap().unwrap();
    assert_eq!(x.data.replaces, ["T-001", "T-002"]);
    assert_eq!(x.data.lineage_root.as_deref(), Some("T-001"));
    assert_eq!(x.data.reissue_depth, 1);
    // Replacing a replacement continues the lineage.
    let next = s
        .add_tasks_with_admission(
            run,
            vec![task("x2", &[])],
            BatchOptions::default(),
            vec!["T-005".into()],
            crate::AdmissionPolicy::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let x2 = s.task(&next[0]).await.unwrap().unwrap();
    assert_eq!(x2.data.lineage_root.as_deref(), Some("T-001"));
    assert_eq!(x2.data.reissue_depth, 2);
    assert_eq!(x2.data.replaces, ["T-005"]);
    assert_eq!(
        s.task("T-003").await.unwrap().unwrap().deps,
        ["T-006", "T-007", "T-008"],
        "dependents follow the second replacement too"
    );
    // A replacement that waits on a dependent of any replaced task is refused atomically.
    let refused = s
        .add_tasks_with_admission(
            run,
            vec![task("bad", &["T-003"])],
            BatchOptions::default(),
            vec!["T-006".into()],
            crate::AdmissionPolicy::default(),
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&refused, TaskProblem::WaitsOnReplaced(_, d) if d == "T-003"), "{refused}");
    // Every target must be replaceable: one merged target refuses the whole batch.
    s.set_task_state("T-007", TaskState::Merged, None).await.unwrap();
    let refused = s
        .add_tasks_with_admission(
            run,
            vec![task("late", &[])],
            BatchOptions::default(),
            vec!["T-006".into(), "T-007".into()],
            crate::AdmissionPolicy::default(),
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::NotReplaceable(id, why) if id == "T-007" && why == "it is merged"),
        "{refused}"
    );
    assert_eq!(s.task("T-006").await.unwrap().unwrap().state, TaskState::Ready, "partial refusal writes nothing");
}

#[tokio::test]
async fn a_replacement_that_would_wait_on_itself_or_a_task_in_work_is_refused() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("big", &[]), task("api", &["big"]), task("ui", &["api"]), task("busy", &[])])
        .await
        .unwrap()
        .unwrap();
    // The pieces would wait on T-003, which waits on T-001 through T-002: a cycle once T-002
    // waits on the pieces.
    let e = s.add_tasks_with(run, vec![task("x", &["T-003"])], replacing("T-001")).await.unwrap().unwrap_err();
    assert!(matches!(&e, TaskProblem::WaitsOnReplaced(_, d) if d == "T-003"), "{e}");
    let e = s.add_tasks_with(run, vec![task("x", &["T-001"])], replacing("T-001")).await.unwrap().unwrap_err();
    assert!(matches!(&e, TaskProblem::WaitsOnReplaced(_, d) if d == "T-001"), "{e}");
    s.claim_task("T-004", "builder-01", TaskData::default()).await.unwrap();
    let e = s.add_tasks_with(run, vec![task("x", &[])], replacing("T-004")).await.unwrap().unwrap_err();
    assert_eq!(e, TaskProblem::NotReplaceable("T-004".into(), "it is running".into()));
    let e = s.add_tasks_with(run, vec![], replacing("T-001")).await.unwrap().unwrap_err();
    assert!(matches!(e, TaskProblem::NotReplaceable(..)), "an empty batch would set its dependents free");
    let other = s.current_run("q").await.unwrap().id;
    let e = s.add_tasks_with(other, vec![task("x", &[])], replacing("T-001")).await.unwrap().unwrap_err();
    assert!(matches!(e, TaskProblem::NotReplaceable(..)), "{e}");
    let tasks = s.tasks(run).await.unwrap();
    assert_eq!(tasks.len(), 4, "a refused batch adds nothing");
    assert_eq!(tasks[0].state, TaskState::Ready);
    assert_eq!(tasks[1].deps, ["T-001"]);
}

/// Review D: dependencies were looked up in every run.
#[tokio::test]
async fn a_dependency_is_a_task_of_the_same_run() {
    let (_d, s) = store().await;
    let other = s.current_run("q").await.unwrap().id;
    s.add_tasks(other, vec![task("theirs", &[])]).await.unwrap().unwrap();
    let run = s.current_run("p").await.unwrap().id;
    let e = s.add_tasks(run, vec![task("mine", &["T-001"])]).await.unwrap().unwrap_err();
    assert!(matches!(e, TaskProblem::UnknownDep(_, d) if d == "T-001"));
}

/// Review D: `add_tasks` wrote its replay marker after the tasks committed, so a crash
/// between the two added the tasks twice on the repeat.
#[tokio::test]
async fn a_batchs_marker_is_written_with_its_tasks() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let marked = BatchOptions { replaces: None, marker: Some("exec:master-plan.1.2.0".into()) };
    let ids = s.add_tasks_with(run, vec![task("a", &[]), task("b", &["a"])], marked.clone()).await.unwrap().unwrap();
    assert_eq!(s.meta("exec:master-plan.1.2.0").await.unwrap().as_deref(), Some(r#"["T-001","T-002"]"#));
    assert_eq!(ids, ["T-001", "T-002"]);
    let refused = BatchOptions { replaces: None, marker: Some("exec:master-plan.1.3.0".into()) };
    s.add_tasks_with(run, vec![task("c", &["T-404"])], refused).await.unwrap().unwrap_err();
    assert_eq!(s.meta("exec:master-plan.1.3.0").await.unwrap(), None, "a refused batch is not marked");
}

#[tokio::test]
async fn phase_and_reviews_are_recorded() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap();
    assert!(s.set_run_phase(run.id, "build").await.unwrap());
    assert!(!s.set_run_phase(run.id + 99, "build").await.unwrap());
    assert_eq!(s.current_run("demo").await.unwrap().phase, "build");
    s.add_review(run.id, "all well").await.unwrap();
    let reviews = s.recent_reviews(run.id, 5).await.unwrap();
    assert_eq!(reviews.iter().map(|r| r.summary.as_str()).collect::<Vec<_>>(), ["all well"]);
}

#[tokio::test]
async fn recent_turns_are_the_newest_oldest_first() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap();
    s.upsert_agent(NewAgent { id: "b-01".into(), run_id: run.id, cluster: "core".into(), role: "builder".into() })
        .await
        .unwrap();
    assert_eq!(s.recent_turns("b-01", 1, 10).await.unwrap(), None);
    let session = s.start_agent_session("b-01", "task", None, "packet").await.unwrap();
    for seq in 1..=5 {
        s.put_message("b-01", session, seq, &format!("m{seq}"), None).await.unwrap();
    }
    let got = s.recent_turns("b-01", session, 3).await.unwrap().unwrap();
    assert_eq!(got.turns.iter().map(|t| t.seq).collect::<Vec<_>>(), [3, 4, 5]);
    assert_eq!(got.turns[2].message, "m5");
    assert!(got.started_at > 0);
}

#[tokio::test]
async fn last_turn_at_is_the_time_of_the_newest_turn_not_the_packet() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap();
    s.upsert_agent(NewAgent { id: "b-01".into(), run_id: run.id, cluster: "core".into(), role: "builder".into() })
        .await
        .unwrap();
    assert_eq!(s.last_turn_at("b-01", 1).await.unwrap(), None);
    let session = s.start_agent_session("b-01", "task", None, "packet").await.unwrap();
    assert_eq!(s.last_turn_at("b-01", session).await.unwrap(), None, "the packet at seq 0 is not a turn");
    for seq in 1..=3 {
        s.put_message("b-01", session, seq, &format!("m{seq}"), None).await.unwrap();
    }
    s.db.write(move |c| {
        c.execute("UPDATE agent_messages SET at = seq * 100 WHERE agent_id = 'b-01' AND session = ?1", [session])
            .ctx("set turn times")?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(s.last_turn_at("b-01", session).await.unwrap(), Some(300));
    assert_eq!(s.last_turn_at("b-01", session + 1).await.unwrap(), None);
    assert_eq!(s.last_turn_at("b-02", session).await.unwrap(), None);
    // A high time on the packet does not hide the newest real turn.
    s.db.write(move |c| {
        c.execute(
            "UPDATE agent_messages SET at = 9999 WHERE agent_id = 'b-01' AND session = ?1 AND seq = 0",
            [session],
        )
        .ctx("set packet time")?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(s.last_turn_at("b-01", session).await.unwrap(), Some(300));
}

#[tokio::test]
async fn failed_execs_are_those_of_the_session() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "w").await;
    let exec = |id: &str| NewExec {
        id: Some(id.into()),
        worker_id: w.clone(),
        tool: "read".into(),
        input: json!({"path": "a"}),
        cwd: None,
        timeout_secs: 5,
        requested_by: "b-01".into(),
    };
    for (id, failed) in
        [("b-01.2.4.0", true), ("b-01.2.4.1", false), ("b-01.2.9.0", true), ("b-01.3.1.0", true), ("b-011.2.1.0", true)]
    {
        s.create_exec(exec(id)).await.unwrap();
        let out = if failed { ToolOutput::error("no") } else { ToolOutput::ok("yes") };
        s.finish_exec(id, &out, 1).await.unwrap();
    }
    assert_eq!(s.failed_execs("b-01", 2).await.unwrap(), ["b-01.2.4.0", "b-01.2.9.0"]);

    // A long run has tens of thousands of failed calls, nearly all of them other sessions'.
    s.optimize().await.unwrap();
    let plan: Vec<String> =
        s.db.read(|c| {
            query_all(
                c,
                &format!("EXPLAIN QUERY PLAN {FAILED_EXECS}"),
                ["a", "b"],
                |r| r.get(3),
                ("plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(plan.len() == 1 && plan[0].contains("(id>? AND id<?)"), "{plan:?}");
}
