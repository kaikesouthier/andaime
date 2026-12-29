//! What is refused when enough is open already.

use super::*;
use crate::tasks::LeaseMode;
use crate::tasks::add::BatchOptions;
use crate::tasks::testkit::{research, task};
use crate::testing::store;

#[tokio::test]
async fn admission_refuses_gate_cluster_wip_and_born_blocked_batches_atomically() {
    let files = |keys: &[&str]| -> Vec<NewTask> {
        keys.iter()
            .map(|k| {
                let mut t = task(k, &[]);
                t.data.files = vec![format!("src/{k}.rs")];
                t
            })
            .collect()
    };

    // Gate WIP cap = 2 + ready_headroom 1 = 3 build tasks; the fourth is refused atomically.
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let ok = s
        .add_tasks_checked(
            run,
            files(&["a", "b", "c"]),
            BatchOptions::default(),
            LeasePolicy::Legacy,
            2,
            1,
            0,
            &[],
            false,
        )
        .await
        .unwrap();
    assert!(ok.is_ok());
    let refused = s
        .add_tasks_checked(run, files(&["d"]), BatchOptions::default(), LeasePolicy::Legacy, 2, 1, 0, &[], false)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full") && m.contains("cap is 3")),
        "{refused}"
    );
    assert_eq!(s.tasks(run).await.unwrap().len(), 3, "the refused batch added nothing");

    // Per-cluster WIP cap = 1 configured agent * 1.
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let agents = [("build".to_owned(), 1u32)];
    let ok = s
        .add_tasks_checked(run, files(&["a"]), BatchOptions::default(), LeasePolicy::Legacy, 100, 0, 1, &agents, false)
        .await
        .unwrap();
    assert!(ok.is_ok());
    let refused = s
        .add_tasks_checked(
            run,
            files(&["b", "c"]),
            BatchOptions::default(),
            LeasePolicy::Legacy,
            100,
            0,
            1,
            &agents,
            false,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::Admission(m) if m.contains("cluster `build` is at its WIP cap") && m.contains("cap is 1")),
        "{refused}"
    );
    assert_eq!(s.tasks(run).await.unwrap().len(), 1);

    // Born-blocked: a ready task whose hard lease overlaps a Running holder is refused;
    // the same task under optimistic write intent is allowed.
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let mut holder = task("holder", &[]);
    holder.data.files = vec!["src/**".into()];
    s.add_tasks(run, vec![holder]).await.unwrap().unwrap();
    s.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();
    let mut blocked = task("blocked", &[]);
    blocked.data.files = vec!["src/a.rs".into()];
    let refused = s
        .add_tasks_checked(
            run,
            vec![blocked.clone()],
            BatchOptions::default(),
            LeasePolicy::Legacy,
            100,
            0,
            0,
            &[],
            true,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::Admission(m) if m.contains("would start lease-blocked by T-001") && m.contains("running") && m.contains("cluster `build`")),
        "{refused}"
    );
    let mut oke = blocked;
    oke.title = "optimistic".into();
    oke.data.lease_mode = LeaseMode::Optimistic;
    let ok = s
        .add_tasks_checked(run, vec![oke], BatchOptions::default(), LeasePolicy::Optimistic, 100, 0, 0, &[], true)
        .await
        .unwrap();
    assert!(ok.is_ok());
}

fn build_admission(
    gate_wip_limit: u32,
    ready_headroom: u32,
    repair_headroom: u32,
    cluster_wip_per_agent: u32,
    cluster_agents: Vec<(String, u32)>,
) -> AdmissionPolicy {
    AdmissionPolicy {
        gate_wip_limit,
        ready_headroom,
        repair_headroom,
        cluster_wip_per_agent,
        cluster_agents,
        lease_policy: LeasePolicy::Legacy,
        reject_born_blocked: false,
    }
}

fn build(keys: &[&str]) -> Vec<NewTask> {
    keys.iter()
        .map(|k| {
            let mut t = task(k, &[]);
            t.data.files = vec![format!("src/{k}.rs")];
            t
        })
        .collect()
}

#[tokio::test]
async fn admission_is_delta_aware_for_research_waiting_replacements_and_paused_tasks() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    // Normal cap = 2 + 1 = 3, repair lane +1 = 4.
    let policy = build_admission(2, 1, 1, 0, Vec::new());
    let ids = s
        .add_tasks_with_admission(run, build(&["a", "b", "c"]), BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-001", "T-002", "T-003"]);
    let refused = s
        .add_tasks_with_admission(run, build(&["d"]), BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full") && m.contains("cap is 3")),
        "{refused}"
    );
    assert_eq!(s.tasks(run).await.unwrap().len(), 3, "a refused batch adds nothing");

    // While the gate is full, research-only and non-ready (waiting) batches are admitted.
    let research_ids = s
        .add_tasks_with_admission(run, vec![research("r")], BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(research_ids, ["T-004"]);
    let mut waiting = build(&["w"]);
    waiting[0].deps = vec!["T-001".into()];
    let waiting_ids = s
        .add_tasks_with_admission(run, waiting, BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waiting_ids, ["T-005"]);
    assert_eq!(s.task("T-005").await.unwrap().unwrap().state, TaskState::Waiting);
    // A batch mixing one ready build task with waiting/research work is still over cap.
    let mut mixed = vec![research("r2"), build(&["m"]).remove(0)];
    mixed[1].deps = Vec::new();
    let refused = s
        .add_tasks_with_admission(run, mixed, BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");

    // Pausing one task frees its gate slot; replacing it 1-for-1 is net-zero and admitted
    // even with no repair headroom. Its lineage is recorded and nothing is paused first.
    s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    let ids = s
        .add_tasks_with_admission(run, build(&["p1"]), BatchOptions::default(), vec!["T-001".into()], policy.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-006"]);
    let old = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(old.state, TaskState::Replaced);
    assert_eq!(old.data.replaced_by, ["T-006"]);
    let new = s.task("T-006").await.unwrap().unwrap();
    assert_eq!(new.data.replaces, ["T-001"]);
    assert_eq!(new.data.lineage_root.as_deref(), Some("T-001"));
    assert_eq!(new.data.reissue_depth, 1);
    // The dependent of the replaced task now waits on the replacement.
    assert_eq!(s.task("T-005").await.unwrap().unwrap().deps, ["T-006"]);

    // A split of a paused task into two ready tasks needs repair headroom (existing ready 2,
    // paused target freed 1 -> delta 1; cap 3 + 1 = 4, after = 4). With no repair headroom
    // it is refused atomically; with the bounded repair lane it is admitted.
    s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
    let strict = build_admission(2, 1, 0, 0, Vec::new());
    let refused = s
        .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-002".into()], strict)
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Paused, "refusal writes nothing");
    let ids = s
        .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-002".into()], policy)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-007", "T-008"]);
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Replaced);

    // An already-over-cap graph never refuses a pure net-zero replacement or a batch that
    // adds no ready work, while a worsening normal add and a worsening split are refused.
    let (_d, s) = store().await;
    let run = s.current_run("q").await.unwrap().id;
    s.add_tasks(run, build(&["a", "b", "c", "d", "e"])).await.unwrap().unwrap();
    let policy = build_admission(2, 1, 1, 0, Vec::new());
    let refused = s
        .add_tasks_with_admission(run, build(&["x"]), BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");
    assert!(
        s.add_tasks_with_admission(run, vec![research("r")], BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .is_ok()
    );
    s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    assert!(
        s.add_tasks_with_admission(
            run,
            build(&["replace"]),
            BatchOptions::default(),
            vec!["T-001".into()],
            policy.clone()
        )
        .await
        .unwrap()
        .is_ok(),
        "net-zero replacement of a paused task is admitted even over cap"
    );
    s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
    let refused = s
        .add_tasks_with_admission(
            run,
            build(&["split1", "split2"]),
            BatchOptions::default(),
            vec!["T-002".into()],
            policy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");
}

#[tokio::test]
async fn cluster_wip_admission_is_delta_aware_and_uses_the_repair_lane() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let agents = vec![("build".to_owned(), 1u32)];
    let policy = build_admission(100, 0, 1, 1, agents);
    s.add_tasks_with_admission(run, build(&["a"]), BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap();
    let refused = s
        .add_tasks_with_admission(run, build(&["b"]), BatchOptions::default(), vec![], policy.clone())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::Admission(m) if m.contains("cluster `build` is at its WIP cap") && m.contains("cap is 1")),
        "{refused}"
    );
    // Waiting work adds no cluster WIP and is admitted even at the cap.
    let mut waiting = build(&["w"]);
    waiting[0].deps = vec!["T-001".into()];
    assert!(
        s.add_tasks_with_admission(run, waiting, BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .is_ok()
    );
    // Replacing a paused task 1-for-1 is net-zero; a 1->2 split uses the repair headroom.
    s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    let ids = s
        .add_tasks_with_admission(run, build(&["one"]), BatchOptions::default(), vec!["T-001".into()], policy.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-003"]);
    let strict = build_admission(100, 0, 0, 1, vec![("build".to_owned(), 1u32)]);
    s.set_task_state("T-003", TaskState::Paused, None).await.unwrap();
    let refused = s
        .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-003".into()], strict)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&refused, TaskProblem::Admission(m) if m.contains("cluster `build` is at its WIP cap")),
        "{refused}"
    );
    let ids = s
        .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-003".into()], policy)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-004", "T-005"]);
}

#[tokio::test]
async fn concurrent_admission_batches_are_serialized() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let policy = build_admission(2, 0, 0, 0, Vec::new());
    let (a, b) = (s.clone(), s.clone());
    let (pa, pb) = (policy.clone(), policy.clone());
    let (first, second) = tokio::join!(
        a.add_tasks_with_admission(run, build(&["a1", "a2"]), BatchOptions::default(), vec![], pa),
        b.add_tasks_with_admission(run, build(&["b1", "b2"]), BatchOptions::default(), vec![], pb),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let failures = [&first, &second].into_iter().filter(|r| r.is_err()).count();
    assert_eq!(failures, 1, "one concurrent batch wins and the other is refused");
    assert_eq!(s.tasks(run).await.unwrap().len(), 2, "only the winning batch was added");
    // Two concurrent splits of the same paused task: exactly one replaces it.
    let paused = s.tasks(run).await.unwrap()[0].id.clone();
    s.set_task_state(&paused, TaskState::Paused, None).await.unwrap();
    let (a, b) = (s.clone(), s.clone());
    let (pa, pb) = (policy.clone(), policy.clone());
    let target = paused.clone();
    let (first, second) = tokio::join!(
        a.add_tasks_with_admission(run, build(&["x"]), BatchOptions::default(), vec![target.clone()], pa),
        b.add_tasks_with_admission(run, build(&["y"]), BatchOptions::default(), vec![target], pb),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let failures = [&first, &second].into_iter().filter(|r| r.is_err()).count();
    assert_eq!(failures, 1, "one split wins and the other is refused: {first:?} {second:?}");
    assert_eq!(s.task(&paused).await.unwrap().unwrap().state, TaskState::Replaced);
}
