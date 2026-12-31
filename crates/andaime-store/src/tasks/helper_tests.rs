//! How many helpers there may be, and what their parent waits for.

use super::*;
use crate::lease::LeasePolicy;
use crate::tasks::add::BatchOptions;
use crate::tasks::finish::{FinishOutcome, FinishTo};
use crate::tasks::testkit::{agent, helper_limits, helper_new, leased_task, running_parent, task};
use crate::testing::store;
use crate::{TaskData, TaskState};

#[tokio::test]
async fn a_helper_is_added_ready_with_parent_depth_priority_and_marker_in_one_write() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "path").await;

    let marker = "exec:builder-01.1.3.1";
    let mut helper = helper_new("Check the API limits", &["docs/**"]);
    helper.data.done_test = String::new();
    let id =
        s.add_helper_task(run, &parent, "builder-01", helper.clone(), helper_limits(), marker).await.unwrap().unwrap();
    assert_eq!(id, "T-002");
    let t = s.task("T-002").await.unwrap().unwrap();
    assert_eq!(
        (t.state, t.cluster.as_str(), t.priority.as_str(), t.kind.as_str()),
        (TaskState::Ready, "build", "path", "research")
    );
    assert_eq!(t.data.parent.as_deref(), Some(parent.as_str()));
    assert_eq!(t.data.spawn_depth, 1);
    assert!(t.deps.is_empty(), "caller deps are ignored");
    assert_eq!(t.data.files, ["docs/**"]);
    assert_eq!(t.data.created_by, "builder-01");
    assert_eq!(t.data.description, "Check the API limits description");
    assert_eq!(s.meta(marker).await.unwrap().as_deref(), Some(r#"["T-002"]"#));

    // Replaying the marker returns the same id and adds nothing.
    let again = s.add_helper_task(run, &parent, "builder-01", helper, helper_limits(), marker).await.unwrap();
    assert_eq!(again.unwrap(), "T-002");
    assert_eq!(s.tasks(run).await.unwrap().len(), 2);

    // A done run refuses new helpers (the marker above still replays first).
    s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    s.set_task_state(&parent, TaskState::Merged, None).await.unwrap();
    assert!(matches!(s.finish_run(run, None, "done").await.unwrap(), crate::RunEnd::Done(_)));
    let refused = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Late", &[]), helper_limits(), "exec:late")
        .await
        .unwrap();
    assert_eq!(refused.unwrap_err(), TaskProblem::RunDone);
}

#[tokio::test]
async fn helper_caps_depth_and_switch_are_enforced_in_the_write() {
    // Switch off.
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let off = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Off", &[]), HelperLimits::default(), "m0")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&off, TaskProblem::Helper(m) if m.contains("off")), "{off}");

    // max_children_per_task counts every helper row, merged or not.
    let mut lim = helper_limits();
    lim.max_children_per_task = 1;
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("One", &[]), lim, "m1").await.unwrap().unwrap(),
        "T-002"
    );
    s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    let err =
        s.add_helper_task(run, &parent, "builder-01", helper_new("Two", &[]), lim, "m2").await.unwrap().unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("max_children_per_task")), "{err}");

    // max_open_children_per_task: a merged child frees an open slot; a replaced child does not
    // count as open but still counts toward max_children_per_task.
    let (_d2, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let lim = helper_limits();
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("H1", &[]), lim, "a").await.unwrap().unwrap(),
        "T-002"
    );
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("H2", &[]), lim, "b").await.unwrap().unwrap(),
        "T-003"
    );
    let err =
        s.add_helper_task(run, &parent, "builder-01", helper_new("H3", &[]), lim, "c").await.unwrap().unwrap_err();
    assert!(
        matches!(&err, TaskProblem::Helper(m) if m.contains("max_open_children_per_task") && m.contains("T-002 running") || m.contains("T-002 ready")),
        "{err}"
    );
    s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("H3", &[]), lim, "c").await.unwrap().unwrap(),
        "T-004"
    );
    s.set_task_state("T-003", TaskState::Replaced, None).await.unwrap();
    s.set_task_state("T-004", TaskState::Replaced, None).await.unwrap();
    let err =
        s.add_helper_task(run, &parent, "builder-01", helper_new("H4", &[]), lim, "d").await.unwrap().unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("max_children_per_task")), "{err}");

    // max_helper_tasks_per_run.
    let (_d3, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let mut lim = helper_limits();
    lim.max_helper_tasks_per_run = 1;
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("H1", &[]), lim, "r1").await.unwrap().unwrap(),
        "T-002"
    );
    let err =
        s.add_helper_task(run, &parent, "builder-01", helper_new("H2", &[]), lim, "r2").await.unwrap().unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("max_helper_tasks_per_run")), "{err}");

    // Depth: a depth-1 helper cannot spawn with max_helper_depth = 0; with 1 the child is depth 2.
    let (_d4, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let child = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Depth 1", &[]), helper_limits(), "d1")
        .await
        .unwrap()
        .unwrap();
    assert!(s.claim_task(&child, "builder-01", s.task(&child).await.unwrap().unwrap().data).await.unwrap());
    let err = s
        .add_helper_task(run, &child, "builder-01", helper_new("Depth 2 off", &[]), helper_limits(), "d2off")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("depth 1") && m.contains("max_helper_depth")), "{err}");
    let mut lim = helper_limits();
    lim.max_helper_depth = 1;
    let grandchild =
        s.add_helper_task(run, &child, "builder-01", helper_new("Depth 2", &[]), lim, "d2on").await.unwrap().unwrap();
    assert_eq!(s.task(&grandchild).await.unwrap().unwrap().data.spawn_depth, 2);

    // Parent state and ownership: Ready, Gate or another owner is refused.
    let (_d5, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let ready =
        s.add_tasks(run, vec![leased_task("r", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap().remove(0);
    let err = s
        .add_helper_task(run, &ready, "builder-01", helper_new("No", &[]), helper_limits(), "s1")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("not running under you")), "{err}");
    assert!(s.claim_task(&ready, "builder-01", s.task(&ready).await.unwrap().unwrap().data).await.unwrap());
    let err = s
        .add_helper_task(run, &ready, "builder-02", helper_new("No", &[]), helper_limits(), "s2")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("not running under you")), "{err}");
    s.set_task_state(&ready, TaskState::Gate, None).await.unwrap();
    let err = s
        .add_helper_task(run, &ready, "builder-01", helper_new("No", &[]), helper_limits(), "s3")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("not running under you")), "{err}");
}

#[tokio::test]
async fn helpers_need_another_available_agent_in_the_cluster() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let only = s
        .add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g1")
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&only, TaskProblem::Helper(m) if m.contains("no other agent") && m.contains("only builder-01")),
        "{only}"
    );
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    s.set_agent_hold("builder-02", crate::AgentState::Paused, "held").await.unwrap();
    assert!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g2")
            .await
            .unwrap()
            .is_err()
    );
    s.set_agent_hold("builder-02", crate::AgentState::Stopped, "stopped").await.unwrap();
    assert!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g3")
            .await
            .unwrap()
            .is_err()
    );
    // Another cluster's idle agent does not count.
    s.upsert_agent(crate::NewAgent {
        id: "research-01".into(),
        run_id: run,
        cluster: "study".into(),
        role: "researcher".into(),
    })
    .await
    .unwrap();
    assert!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g4")
            .await
            .unwrap()
            .is_err()
    );
    // A second non-held agent in the same cluster does.
    s.set_agent_hold("builder-02", crate::AgentState::Idle, "").await.unwrap();
    s.set_agent_activity("builder-02", crate::AgentState::Thinking, "").await.unwrap();
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("Yes", &[]), helper_limits(), "g5")
            .await
            .unwrap()
            .unwrap(),
        "T-002"
    );

    // P0-02: two running parents with their own open helpers must not both reserve the other
    // agent as a helper slot (the two-parent / two-helper deadlock).
    let (_d2, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let p1 = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
    let p2 = running_parent(&s, run, "builder-02", &["src/b/**"], "normal").await;
    s.set_agent_work("builder-01", Some(&p1), None).await.unwrap();
    s.set_agent_work("builder-02", Some(&p2), None).await.unwrap();
    s.set_agent_activity("builder-01", crate::AgentState::Thinking, "").await.unwrap();
    s.set_agent_activity("builder-02", crate::AgentState::Thinking, "").await.unwrap();
    let h1 = s
        .add_helper_task(run, &p1, "builder-01", helper_new("H1", &[]), helper_limits(), "dead1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h1, "T-003");
    // builder-01's agent is now blocked at its barrier with T-003 open: builder-02 has no slot.
    let dead = s
        .add_helper_task(run, &p2, "builder-02", helper_new("H2", &[]), helper_limits(), "dead2")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&dead, TaskProblem::Helper(m) if m.contains("no other agent")), "{dead}");
    s.set_task_state(&h1, TaskState::Merged, None).await.unwrap();
    assert_eq!(
        s.add_helper_task(run, &p2, "builder-02", helper_new("H2", &[]), helper_limits(), "dead2")
            .await
            .unwrap()
            .unwrap(),
        "T-004"
    );
}

#[tokio::test]
async fn finishing_a_parent_with_open_helpers_is_refused_until_they_close() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let child = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "f1")
        .await
        .unwrap()
        .unwrap();
    let done = TaskData::default();
    let blocked = s.finish_task(run, &parent, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap();
    assert_eq!(blocked, FinishOutcome::ChildrenOpen(vec![(child.clone(), TaskState::Ready)]));
    assert_eq!(s.task(&parent).await.unwrap().unwrap().state, TaskState::Running, "no write on refusal");
    assert!(s.gate_rows(run, 10).await.unwrap().is_empty());
    // A research helper itself has no children and finishes merged.
    assert!(s.claim_task(&child, "builder-02", s.task(&child).await.unwrap().unwrap().data).await.unwrap());
    let helper_done =
        s.finish_task(run, &child, "builder-02", &done, FinishTo::Merged, LeasePolicy::Legacy).await.unwrap();
    assert_eq!(helper_done, FinishOutcome::Done(Vec::new()));
    let finished = s.finish_task(run, &parent, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap();
    assert_eq!(finished, FinishOutcome::Done(Vec::new()));
    assert_eq!(s.task(&parent).await.unwrap().unwrap().state, TaskState::Gate);

    // A Replaced child closes the barrier too.
    let (_d2, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let child = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "f2")
        .await
        .unwrap()
        .unwrap();
    s.set_task_state(&child, TaskState::Replaced, None).await.unwrap();
    assert_eq!(
        s.finish_task(run, &parent, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );

    // Non-parents are unchanged, and a wrong owner is NotYours.
    let (_d3, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    let plain =
        s.add_tasks(run, vec![leased_task("plain", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap().remove(0);
    assert!(s.claim_task(&plain, "builder-01", s.task(&plain).await.unwrap().unwrap().data).await.unwrap());
    assert_eq!(
        s.finish_task(run, &plain, "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::NotYours
    );
    assert_eq!(
        s.finish_task(run, &plain, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );

    // The barrier follows the task id across reassign and restart-like release/re-claim.
    let (_d4, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let child = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "f3")
        .await
        .unwrap()
        .unwrap();
    s.set_task_state(&parent, TaskState::Running, Some(Some("builder-02"))).await.unwrap();
    assert_eq!(
        s.finish_task(run, &parent, "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::ChildrenOpen(vec![(child.clone(), TaskState::Ready)])
    );
    let released = s.release_unheld_tasks(run).await.unwrap();
    assert!(released.contains(&parent));
    assert!(s.claim_task(&parent, "builder-02", s.task(&parent).await.unwrap().unwrap().data).await.unwrap());
    assert_eq!(
        s.finish_task(run, &parent, "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::ChildrenOpen(vec![(child, TaskState::Ready)])
    );
}

#[tokio::test]
async fn helper_totals_count_every_helper_of_the_run_and_its_deepest() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let other = s.current_run("q").await.unwrap().id;
    let helper = |key: &str, parent: &str, depth: u8| {
        let mut t = task(key, &[]);
        t.data.parent = Some(parent.into());
        t.data.spawn_depth = depth;
        t
    };
    s.add_tasks(run, vec![task("parent", &[]), helper("one", "T-001", 1), helper("two", "T-001", 2)])
        .await
        .unwrap()
        .unwrap();
    s.add_tasks(other, vec![helper("elsewhere", "T-009", 4)]).await.unwrap().unwrap();
    assert_eq!(s.helper_totals(run).await.unwrap(), HelperTotals { total: 2, max_depth: 2 });
    s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    assert_eq!(
        s.helper_totals(run).await.unwrap(),
        HelperTotals { total: 2, max_depth: 2 },
        "closed helpers still count"
    );
    assert_eq!(s.helper_totals(run + 100).await.unwrap(), HelperTotals::default());
    let plan: Vec<String> = s
        .db
        .read(|c| {
            query_all(
                c,
                "EXPLAIN QUERY PLAN SELECT COUNT(*), COALESCE(MAX(CAST(json_extract(data, '$.spawn_depth') AS INTEGER)), 0)
                 FROM tasks WHERE run_id = 1 AND json_valid(data)
                   AND json_extract(data, '$.parent') IS NOT NULL",
                [],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(plan.iter().any(|l| l.contains("tasks_by_run_parent")), "{plan:?}");
}

#[tokio::test]
async fn a_task_with_open_children_cannot_be_replaced() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let child = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "r1")
        .await
        .unwrap()
        .unwrap();
    s.set_task_state(&parent, TaskState::Paused, None).await.unwrap();
    let refused = s
        .add_tasks_with(run, vec![task("piece", &[])], BatchOptions { replaces: Some(parent.clone()), marker: None })
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::NotReplaceable(id, why) if id == &parent && why.contains(&child) && why.contains("open helper")),
        "{refused}"
    );
    assert_eq!(s.tasks(run).await.unwrap().len(), 2, "a refused split adds nothing");
    s.set_task_state(&child, TaskState::Merged, None).await.unwrap();
    let pieces = s
        .add_tasks_with(run, vec![task("piece", &[])], BatchOptions { replaces: Some(parent.clone()), marker: None })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pieces, ["T-003"]);
    assert_eq!(s.task(&parent).await.unwrap().unwrap().state, TaskState::Replaced);
}
