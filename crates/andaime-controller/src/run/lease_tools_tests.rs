use super::*;
use crate::run::plan::testkit::Kit;
use andaime_store::{LeaseMode, NewTask, TaskData};
use serde_json::json;

fn planner() -> Caller {
    Caller { agent: "master-plan".into(), session: 1, role: Role::Planner, task: None }
}

fn overseer() -> Caller {
    Caller { agent: "overseer".into(), session: 1, role: Role::Overseer, task: None }
}

fn builder(agent: &str, task: &str) -> Caller {
    Caller { agent: agent.into(), session: 1, role: Role::Builder, task: Some(task.into()) }
}

async fn kit_with_task() -> Kit {
    let kit = Kit::new().await;
    let task = NewTask {
        key: "a".into(),
        cluster: "core".into(),
        title: "Build it".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: vec!["docs/**".into(), "src/**".into()],
            reads: vec!["docs/spec.md".into()],
            exclusive: vec!["resource:db".into()],
            lease_mode: LeaseMode::Serial,
            ..TaskData::default()
        },
    };
    kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap();
    kit
}

#[tokio::test]
async fn planner_overseer_and_owner_can_narrow_and_release_a_builder_only_releases_its_own() {
    let kit = kit_with_task().await;
    let args = json!({"task": "T-001", "lease_rev": 0, "files": ["docs/a.md"]});
    // Builder cannot narrow another task or a non-running task.
    let r = NarrowLease.call(&kit.ctx, &builder("builder-01", "T-001"), "e0", &args).await;
    assert!(r.is_error && r.content.contains("only its own running task's lease"), "{}", r.content);
    let r = ReleaseLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-001"),
            "e1",
            &json!({"task": "T-001", "lease_rev": 0, "reads": ["docs/spec.md"]}),
        )
        .await;
    assert!(r.is_error && r.content.contains("own running task"), "{}", r.content);

    // Planner narrows successfully, emitting the task and gate events plus a lease event.
    let mut events = kit.ctx.events.subscribe();
    let r = NarrowLease.call(&kit.ctx, &planner(), "e2", &args).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("T-001's lease is now revision 1"), "{}", r.content);
    let mut got = Vec::new();
    while let Ok(e) = events.try_recv() {
        got.push(e);
    }
    assert!(got.contains(&RunEvent::Task { id: "T-001".into() }) && got.contains(&RunEvent::Gate), "{got:?}");
    let lease_events: Vec<_> =
        kit.ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == "lease").collect();
    assert_eq!(lease_events.len(), 1);
    assert_eq!(lease_events[0].title, "T-001's lease narrowed");
    assert!(lease_events[0].detail.contains("lease_rev 0 -> 1"), "{}", lease_events[0].detail);
    let task = kit.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.data.files, ["docs/a.md"]);

    // Stale revision and non-subset errors name the revision and the entry.
    let stale = NarrowLease.call(&kit.ctx, &planner(), "e3", &args).await;
    assert!(stale.is_error && stale.content.contains("lease revision 1, not 0"), "{}", stale.content);
    let bad = NarrowLease
        .call(&kit.ctx, &planner(), "e4", &json!({"task": "T-001", "lease_rev": 1, "files": ["src/**"]}))
        .await;
    assert!(bad.is_error && bad.content.contains("is not inside T-001's current files"), "{}", bad.content);

    // A task in the gate cannot be edited.
    kit.ctx.store.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
    let gate =
        NarrowLease.call(&kit.ctx, &overseer(), "e5", &json!({"task": "T-001", "lease_rev": 1, "reads": []})).await;
    assert!(gate.is_error && gate.content.contains("the gate holds its lease"), "{}", gate.content);
    kit.ctx.store.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();
    // The builder may release scopes of its own running task.
    let r = ReleaseLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-001"),
            "e6",
            &json!({"task": "T-001", "lease_rev": 1, "reads": ["docs/spec.md"], "reason": "done reading"}),
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("T-001's lease is now revision 2"), "{}", r.content);
    let task = kit.ctx.store.task("T-001").await.unwrap().unwrap();
    assert!(task.data.reads.is_empty());
    let r = ReleaseLease
        .call(&kit.ctx, &overseer(), "e7", &json!({"task": "T-001", "lease_rev": 2, "exclusive": ["resource:db"]}))
        .await;
    assert!(!r.is_error, "{}", r.content);
    let r = ReleaseLease
        .call(&kit.ctx, &overseer(), "e8", &json!({"task": "T-001", "lease_rev": 3, "files": ["docs/a.md"]}))
        .await;
    assert!(r.is_error && r.content.contains("would make T-001's lease any file"), "{}", r.content);
    let empty = NarrowLease.call(&kit.ctx, &planner(), "e9", &json!({"task": "T-001", "lease_rev": 3})).await;
    assert!(empty.is_error && empty.content.contains("give at least one of files"), "{}", empty.content);
    let missing =
        NarrowLease.call(&kit.ctx, &planner(), "e10", &json!({"task": "T-404", "lease_rev": 0, "reads": []})).await;
    assert!(missing.is_error && missing.content.contains("there is no task T-404 in this run"), "{}", missing.content);
}

#[tokio::test]
async fn lease_reason_is_bounded_and_flattened_in_the_event() {
    let kit = kit_with_task().await;
    let long = format!("  first line \n{}  ", "r".repeat(2000));
    let r = NarrowLease
        .call(
            &kit.ctx,
            &planner(),
            "e1",
            &json!({"task": "T-001", "lease_rev": 0, "reads": ["docs/spec.md"], "reason": long}),
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    let events: Vec<_> =
        kit.ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == "lease").collect();
    assert_eq!(events.len(), 1);
    let detail = &events[0].detail;
    assert!(
        detail.chars().filter(|c| *c == 'r').count() <= MAX_LEASE_REASON_CHARS,
        "reason must be bounded: {} chars",
        detail.len()
    );
    assert!(!detail.contains('\n'), "control characters are flattened: {detail:?}");
    assert!(detail.contains("first line"), "{detail}");
}

#[tokio::test]
async fn builder_can_narrow_only_its_own_running_task_monotonically() {
    let kit = Kit::new().await;
    let task = NewTask {
        key: "a".into(),
        cluster: "core".into(),
        title: "Build it".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: vec!["docs/**".into(), "src/**".into()],
            reads: vec!["docs/spec.md".into()],
            lease_mode: LeaseMode::Serial,
            ..TaskData::default()
        },
    };
    kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap();
    kit.ctx.store.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();

    let ok = NarrowLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-001"),
            "e1",
            &json!({"task": "T-001", "lease_rev": 0, "files": ["docs/a.md"]}),
        )
        .await;
    assert!(!ok.is_error, "a builder may narrow its own running task: {}", ok.content);
    assert!(ok.content.contains("revision 1"), "{}", ok.content);

    // The store still enforces monotonicity: a wider or different scope is refused.
    let wider = NarrowLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-001"),
            "e2",
            &json!({"task": "T-001", "lease_rev": 1, "files": ["src/**"]}),
        )
        .await;
    assert!(wider.is_error && wider.content.contains("is not inside T-001's current files"), "{}", wider.content);
    let widen_empty = NarrowLease
        .call(&kit.ctx, &builder("builder-01", "T-001"), "e3", &json!({"task": "T-001", "lease_rev": 1, "files": []}))
        .await;
    assert!(
        widen_empty.is_error && widen_empty.content.contains("would make T-001's lease any file"),
        "{}",
        widen_empty.content
    );
    let blank = NarrowLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-001"),
            "e4",
            &json!({"task": "T-001", "lease_rev": 1, "files": ["  "]}),
        )
        .await;
    assert!(blank.is_error && blank.content.contains("empty"), "{}", blank.content);

    // Another agent, another task, or a non-running task is refused.
    let wrong_agent = NarrowLease
        .call(
            &kit.ctx,
            &builder("builder-02", "T-001"),
            "e5",
            &json!({"task": "T-001", "lease_rev": 1, "files": ["docs/a.md"]}),
        )
        .await;
    assert!(
        wrong_agent.is_error && wrong_agent.content.contains("own running task's lease"),
        "{}",
        wrong_agent.content
    );
    let wrong_task = NarrowLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-404"),
            "e6",
            &json!({"task": "T-001", "lease_rev": 1, "files": ["docs/a.md"]}),
        )
        .await;
    assert!(wrong_task.is_error && wrong_task.content.contains("own running task's lease"), "{}", wrong_task.content);
    kit.ctx.store.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    let paused = NarrowLease
        .call(
            &kit.ctx,
            &builder("builder-01", "T-001"),
            "e7",
            &json!({"task": "T-001", "lease_rev": 1, "files": ["docs/a.md"]}),
        )
        .await;
    assert!(paused.is_error && paused.content.contains("own running task's lease"), "{}", paused.content);

    let stored = kit.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((stored.data.files.clone(), stored.data.lease_rev), (vec!["docs/a.md".to_owned()], 1));
}
