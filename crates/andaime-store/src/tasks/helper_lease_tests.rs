//! A helper writes nothing that somebody else holds.

use super::*;
use crate::TaskState;
use crate::tasks::testkit::{agent, helper_limits, helper_new, leased_task, running_parent};
use crate::testing::store;

#[tokio::test]
async fn a_helper_lease_must_be_disjoint_from_ancestors_and_open_siblings() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
    let overlap = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Overlap", &["src/a/x.py"]), helper_limits(), "l1")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&overlap, TaskProblem::Helper(m) if m.contains(&parent) && m.contains("src/a/**")), "{overlap}");
    let sibling = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Disjoint", &["src/b/**"]), helper_limits(), "l2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sibling, "T-002");
    let sibling_overlap = s
        .add_helper_task(
            run,
            &parent,
            "builder-01",
            helper_new("Sibling overlap", &["src/b/c.py"]),
            helper_limits(),
            "l3",
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&sibling_overlap, TaskProblem::Helper(m) if m.contains("open helper T-002") && m.contains("src/b/**")),
        "{sibling_overlap}"
    );
    // Research helper with no files declares no lease, so any parent is fine.
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("Notes", &[]), helper_limits(), "l4")
            .await
            .unwrap()
            .unwrap(),
        "T-003"
    );
    // Once the overlapping sibling merged, its files may be reused.
    s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    assert_eq!(
        s.add_helper_task(run, &parent, "builder-01", helper_new("Reuse", &["src/b/**"]), helper_limits(), "l5")
            .await
            .unwrap()
            .unwrap(),
        "T-004"
    );

    // Nested: a grandchild must be disjoint from its grandparent too.
    let (_d2, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let top = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
    let mut nested_limits = helper_limits();
    nested_limits.max_helper_depth = 1;
    let mid = s
        .add_helper_task(run, &top, "builder-01", helper_new("Mid", &["src/b/**"]), nested_limits, "n1")
        .await
        .unwrap()
        .unwrap();
    assert!(s.claim_task(&mid, "builder-01", s.task(&mid).await.unwrap().unwrap().data).await.unwrap());
    let nested = s
        .add_helper_task(run, &mid, "builder-01", helper_new("Grandchild", &["src/a/x.py"]), nested_limits, "n2")
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&nested, TaskProblem::Helper(m) if m.contains(&top) && m.contains("src/a/**")), "{nested}");
    // A child disjoint from both ancestors is allowed.
    let good = s
        .add_helper_task(run, &mid, "builder-01", helper_new("Grandchild ok", &["docs/**"]), nested_limits, "n3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(good, "T-003");

    // P0-01: a non-research parent with empty `files` is the universal any-file lease.
    let (_d3, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let any_parent = running_parent(&s, run, "builder-01", &[], "normal").await;
    let any_err = s
        .add_helper_task(
            run,
            &any_parent,
            "builder-01",
            helper_new("Against any", &["src/a.rs"]),
            helper_limits(),
            "a1",
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&any_err, TaskProblem::Helper(m) if m.contains(&any_parent) && m.contains("any file")),
        "{any_err}"
    );
    // An open non-research sibling with empty files (a legacy/build helper row) is any-file
    // and overlaps a child with files.
    let (_d3b, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["docs/**"], "normal").await;
    let sibling_task = leased_task("sib", "build", &[], &[], &[]);
    let mut sibling_data = sibling_task.data;
    sibling_data.parent = Some(parent.clone());
    sibling_data.spawn_depth = 1;
    let sib = s
        .add_tasks(
            run,
            vec![NewTask {
                key: "sib".into(),
                cluster: "build".into(),
                title: "Any sibling".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: sibling_data,
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let sib_err = s
        .add_helper_task(
            run,
            &parent,
            "builder-01",
            helper_new("Against sibling", &["src/a.rs"]),
            helper_limits(),
            "a2",
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&sib_err, TaskProblem::Helper(m) if m.contains(&sib) && m.contains("open helper") && m.contains("any file")),
        "{sib_err}"
    );

    // A read-only research parent accepts a child with files.
    let (_d4, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let research =
        s.add_tasks(run, vec![leased_task("r", "research", &[], &[], &[])]).await.unwrap().unwrap().remove(0);
    assert!(s.claim_task(&research, "builder-01", s.task(&research).await.unwrap().unwrap().data).await.unwrap());
    assert_eq!(
        s.add_helper_task(run, &research, "builder-01", helper_new("Files ok", &["src/**"]), helper_limits(), "r1")
            .await
            .unwrap()
            .unwrap(),
        "T-002"
    );

    // W1 exclusive scopes join the footprint on both sides.
    let (_d5, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = s
        .add_tasks(run, vec![leased_task("p", "build", &["docs/**"], &["migrations/**", "resource:db"], &[])])
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    assert!(s.claim_task(&parent, "builder-01", s.task(&parent).await.unwrap().unwrap().data).await.unwrap());
    let excl = s
        .add_helper_task(
            run,
            &parent,
            "builder-01",
            helper_new("Exclusive overlap", &["migrations/001.sql"]),
            helper_limits(),
            "x1",
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&excl, TaskProblem::Helper(m) if m.contains(&parent) && m.contains("migrations/**")), "{excl}");
}

#[tokio::test]
async fn a_helper_lease_must_be_disjoint_from_every_other_open_task() {
    // P1-1: two running parents, two helpers and one idle agent. The barrier guard alone
    // cannot see the cross-parent lease cycle, so the store refuses any helper whose lease
    // overlaps another open task of the run.
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    for id in ["builder-01", "builder-02", "builder-03"] {
        s.upsert_agent(agent(id, run)).await.unwrap();
    }
    let p1 = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
    let p2 = running_parent(&s, run, "builder-02", &["src/b/**"], "normal").await;
    s.set_agent_work("builder-01", Some(&p1), None).await.unwrap();
    s.set_agent_work("builder-02", Some(&p2), None).await.unwrap();
    s.set_agent_activity("builder-01", crate::AgentState::Thinking, "").await.unwrap();
    s.set_agent_activity("builder-02", crate::AgentState::Thinking, "").await.unwrap();
    let h1 = s
        .add_helper_task(run, &p1, "builder-01", helper_new("Crosses P2", &["src/b/x.py"]), helper_limits(), "cross1")
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&h1, TaskProblem::Helper(m) if m.contains(&p2) && m.contains("open task") && m.contains("src/b/**")),
        "{h1}"
    );
    let h2 = s
        .add_helper_task(run, &p2, "builder-02", helper_new("Crosses P1", &["src/a/y.py"]), helper_limits(), "cross2")
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&h2, TaskProblem::Helper(m) if m.contains(&p1) && m.contains("open task") && m.contains("src/a/**")),
        "{h2}"
    );
    // Disjoint helpers are accepted, one per parent, with the third agent idle.
    let good1 = s
        .add_helper_task(run, &p1, "builder-01", helper_new("H1", &["docs/a.md"]), helper_limits(), "cross3")
        .await
        .unwrap()
        .unwrap();
    let good2 = s
        .add_helper_task(run, &p2, "builder-02", helper_new("H2", &["docs/b.md"]), helper_limits(), "cross4")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((good1.as_str(), good2.as_str()), ("T-003", "T-004"));
    // A new helper whose lease overlaps the other parent's open helper is refused too.
    let overlap = s
        .add_helper_task(
            run,
            &p1,
            "builder-01",
            helper_new("Cross parent helper", &["docs/b.md"]),
            helper_limits(),
            "cross5",
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&overlap, TaskProblem::Helper(m) if m.contains(&good2) && m.contains("open task")), "{overlap}");
    // Even a paused non-parent open task holds its lease footprint for the helper guard.
    s.set_task_state(&p2, TaskState::Paused, None).await.unwrap();
    let paused_refusal = s
        .add_helper_task(
            run,
            &p1,
            "builder-01",
            helper_new("Crosses paused P2", &["src/b/z.py"]),
            helper_limits(),
            "cross6",
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&paused_refusal, TaskProblem::Helper(m) if m.contains(&p2) && m.contains("paused")),
        "{paused_refusal}"
    );
}
