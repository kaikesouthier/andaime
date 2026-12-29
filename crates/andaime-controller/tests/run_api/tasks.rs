//! The owner changes tasks: each change is stored, recorded and announced.

use crate::rig::{PATIENCE, Rig};
use andaime_controller::run::RunEvent;
use andaime_store::{AgentState, NewTask, TaskData, TaskState};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::broadcast;

/// The next event, or a failure after [`PATIENCE`].
async fn next(rx: &mut broadcast::Receiver<RunEvent>) -> RunEvent {
    tokio::time::timeout(PATIENCE, rx.recv()).await.expect("an event").unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_changes_are_stored_recorded_and_announced() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut rx = rig.events.subscribe();
    let store = &rig.store;
    let agent = |id: &'static str| async move { store.agent(id).await.unwrap().unwrap() };

    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Agent { id: "builder-01".into() });
    let a = agent("builder-01").await;
    assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "Paused by the owner."));
    assert_eq!(rig.ok("/api/agents/builder-01").await["paused_reason"], "Paused by the owner.");
    rig.post("/api/agents/builder-01/resume", json!(null)).await;
    assert_eq!(next(&mut rx).await, RunEvent::Agent { id: "builder-01".into() });
    assert_eq!(agent("builder-01").await.state, AgentState::Idle);
    rig.post("/api/agents/builder-01/stop", json!(null)).await;
    next(&mut rx).await;
    assert_eq!(agent("builder-01").await.state, AgentState::Stopped);
    assert_eq!(rig.post("/api/agents/nobody/pause", json!(null)).await.0, 404);

    let (code, _) = rig.post("/api/agents/overseer/message", json!({"text": "  focus on checkout  "})).await;
    assert_eq!(code, 200);
    let reason = "The owner writes: focus on checkout".to_owned();
    assert_eq!(next(&mut rx).await, RunEvent::Escalation { agent: "owner".into(), reason }, "the overseer reviews it");
    assert_eq!(next(&mut rx).await, RunEvent::Agent { id: "overseer".into() });
    assert_eq!(rig.post("/api/agents/overseer/message", json!({"text": " "})).await.0, 400);
    let (code, _) = rig.post("/api/agents/builder-01/message", json!({"text": "hello"})).await;
    assert_eq!(code, 400, "no session runs to read it");

    assert_eq!(rig.post("/api/tasks/T-002/priority", json!({"priority": "path"})).await.0, 200);
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-002".into() });
    assert_eq!(rig.store.task("T-002").await.unwrap().unwrap().priority, "path");
    let bad = rig.post("/api/tasks/T-002/priority", json!({"priority": "urgent"})).await.0;
    assert!((400..500).contains(&bad), "an unknown priority is refused: {bad}");
    assert_eq!(rig.post("/api/tasks/T-404/priority", json!({"priority": "path"})).await.0, 404);

    let (code, added) = rig
        .post(
            "/api/tasks",
            json!({"title": "Search", "description": "", "cluster": "store", "done_test": "pytest", "files": ["src/search/**"], "deps": ["T-001"]}),
        )
        .await;
    assert_eq!((code, &added), (200, &json!({"id": "T-004"})));
    assert_eq!(next(&mut rx).await, RunEvent::Plan);
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-004".into() });
    let unknown = json!({"title": "x", "cluster": "store", "deps": ["T-999"]});
    assert_eq!(rig.post("/api/tasks", unknown).await.0, 400);

    assert_eq!(rig.post("/api/tasks/T-001/reassign", json!({"agent": ""})).await.0, 200);
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (andaime_store::TaskState::Ready, None));
    assert_eq!(agent("builder-01").await.task_id, None);
    assert_eq!(rig.post("/api/tasks/T-003/reassign", json!({"agent": ""})).await.0, 400, "a task in the gate stays");
    // One that waits for a planner's repair goes on without it.
    assert!(store.set_task_repair_pending("T-001", true).await.unwrap());
    store.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    assert_eq!(rig.post("/api/tasks/T-001/reassign", json!({"agent": ""})).await.0, 200);
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.data.repair_pending), (TaskState::Ready, false));

    let (code, made) = rig.post("/api/agents", json!({"cluster": "store"})).await;
    assert_eq!((code, &made), (200, &json!({"id": "builder-02"})));
    assert_eq!(rig.post("/api/clusters/store/pause", json!({"paused": true})).await.0, 200);
    assert_eq!(agent("builder-02").await.state, AgentState::Paused);
    assert_eq!(agent("builder-01").await.state, AgentState::Stopped, "a stopped agent stays stopped");
    rig.post("/api/clusters/store/pause", json!({"paused": false})).await;
    assert_eq!(agent("builder-02").await.state, AgentState::Idle);

    let mut rx = rig.events.subscribe();
    rig.post("/api/tasks/T-002/split", json!({"instructions": "API and UI apart"})).await;
    assert!(matches!(next(&mut rx).await, RunEvent::Escalation { reason, .. } if reason.contains("API and UI apart")));
    rig.post("/api/run/pause", json!({"paused": true})).await;
    assert_eq!(next(&mut rx).await, RunEvent::Run);
    assert_eq!(rig.ok("/api/status").await["run"]["paused"], true);

    let titles: Vec<String> = rig
        .ok("/api/events")
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap().to_owned())
        .collect();
    for t in ["The owner paused builder-01", "The owner set the priority of T-002 to path", "The owner added T-004"] {
        assert!(titles.iter().any(|x| x == t), "{t} is recorded: {titles:?}");
    }
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_retires_ready_and_gate_queued_tasks_and_refuses_a_live_gate_attempt() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let run = rig.store.current_run("demo").await.unwrap().id;
    let new_task = |key: &str, deps: &[&str]| NewTask {
        key: key.into(),
        cluster: "store".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { files: vec!["src/retire/**".into()], ..TaskData::default() },
    };
    let ids =
        rig.store.add_tasks(run, vec![new_task("ready", &[]), new_task("after", &["ready"])]).await.unwrap().unwrap();
    let (ready, after) = (ids[0].clone(), ids[1].clone());
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Waiting);

    // A ready task retires over HTTP: its waiting dependent is released and the events announce it.
    let mut rx = rig.events.subscribe();
    let (code, body) = rig.post(&format!("/api/tasks/{ready}/retire"), json!({"reason": "duplicate of T-001"})).await;
    assert_eq!((code, body), (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: ready.clone() });
    assert_eq!(next(&mut rx).await, RunEvent::Plan);
    let t = rig.store.task(&ready).await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    let after_row = rig.store.task(&after).await.unwrap().unwrap();
    assert_eq!((after_row.state, after_row.deps), (TaskState::Ready, Vec::new()));
    let event = rig
        .store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "task" && e.subject == ready && e.title == format!("The owner retired {ready}"))
        .expect("the owner's retirement note");
    assert_eq!(event.detail, "duplicate of T-001");
    let audit = rig.store.audit_for_project("demo", 100).await.unwrap();
    assert!(
        audit.iter().any(|r| r.action == "task.retire"
            && r.target == ready
            && r.outcome == andaime_store::AuditOutcome::Ok
            && r.detail == "duplicate of T-001"),
        "{audit:?}"
    );
    assert_eq!(rig.get(&format!("/api/tasks/{ready}")).await.0, 404, "a retired task left the graph");
    assert_eq!(rig.post("/api/tasks/T-404/retire", json!({"reason": "x"})).await.0, 404);
    let bad = rig.post(&format!("/api/tasks/{after}/retire"), json!({"reason": "x", "extra": true})).await.0;
    assert!((400..500).contains(&bad), "unknown fields are refused: {bad}");
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Ready, "the bad request wrote nothing");

    // A gate entry with an active attempt refuses the retirement, leaving the attempt and entry alone.
    let gate = rig.store.gate_open_entries(run).await.unwrap().into_iter().find(|g| g.task_id == "T-003").unwrap();
    let no = rig.store.gate_attempt_next_no(gate.id).await.unwrap();
    let attempt = rig
        .store
        .claim_gate_attempt(
            gate.id,
            no,
            0,
            "w-02",
            "gate-attempts/demo/check",
            "gate/T-003",
            "fp",
            "",
            andaime_store::AttemptCarry::default(),
        )
        .await
        .unwrap()
        .expect("the gate attempt is claimed");
    let (code, body) = rig.post("/api/tasks/T-003/retire", json!({"reason": "stale"})).await;
    assert_eq!(code, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("checking it now"), "{body}");
    assert_eq!(rig.store.task("T-003").await.unwrap().unwrap().state, TaskState::Gate);
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.done_at), (andaime_store::GateState::Checking, None));
    assert_eq!(
        rig.store.gate_attempt(attempt.id).await.unwrap().unwrap().state,
        andaime_store::AttemptState::Running,
        "the live attempt is not cancelled"
    );
    assert_eq!(rig.store.gate_open_entries(run).await.unwrap().len(), 1);

    // Once the attempt is over, the project-scoped route withdraws the entry and keeps its history.
    assert!(rig.store.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    let mut rx = rig.events.subscribe();
    let (code, body) = rig.post("/api/projects/demo/tasks/T-003/retire", json!({"reason": "stale gate entry"})).await;
    assert_eq!((code, body), (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-003".into() });
    assert_eq!(next(&mut rx).await, RunEvent::Plan);
    let t = rig.store.task("T-003").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!(row.state, andaime_store::GateState::SentBack);
    assert!(row.done_at.is_some());
    assert!(row.reason.contains("retired by owner") && row.reason.contains("stale gate entry"), "{}", row.reason);
    assert!(rig.store.gate_open_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_waiting_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_next(run).await.unwrap().is_none());
    let history = rig.store.gate_attempts(gate.id).await.unwrap();
    assert_eq!(history.len(), 1, "gate attempt history is kept");
    assert_eq!(history[0].state, andaime_store::AttemptState::Superseded);
    rig.stop().await;
}

/// Runs git in `dir` with an empty HOME, as the repository test harnesses do.
fn git_cli(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_force_retires_a_gate_task_with_a_live_attempt() {
    use andaime_store::{AttemptCarry, AttemptState, EnrollOutcome, Enrollment, GateState, NewExec, NewToken};

    let rig = Rig::start(true).await;
    rig.seed().await;
    let run = rig.store.current_run("demo").await.unwrap().id;

    // T-003 is in the gate's line; add a task that waits on it.
    let after = rig
        .store
        .add_tasks(
            run,
            vec![NewTask {
                key: "after".into(),
                cluster: "store".into(),
                title: "After T-003".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: vec!["T-003".into()],
                data: TaskData { files: vec!["src/after/**".into()], ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Waiting);

    // A real repository with the task's branch and the gate attempt's branch.
    let src_dir = tempfile::tempdir().unwrap();
    let git_home = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    git_cli(&src, git_home.path(), &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    git_cli(&src, git_home.path(), &["add", "."]);
    git_cli(&src, git_home.path(), &["commit", "--quiet", "-m", "first"]);
    rig.ctx.repos.init("demo").await.unwrap();
    let main = rig.ctx.repos.import("demo", &src).await.unwrap();
    let bare = rig.ctx.repos.path("demo").unwrap();
    let bare_home = bare.parent().unwrap().join(".home");

    // An enrolled worker, a live gate attempt and one of its open gate execs.
    rig.store
        .create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 4, ttl: Duration::from_secs(600) })
        .await
        .unwrap();
    let enrolled = rig
        .store
        .enroll_worker(
            Enrollment {
                token_id: "t1".into(),
                secret: "s".into(),
                name: "gate-worker".into(),
                capabilities: json!({}),
            },
            |id| Ok((String::new(), format!("fp-{id}"))),
        )
        .await
        .unwrap();
    let EnrollOutcome::Enrolled { worker_id, .. } = enrolled else { panic!("the worker enrolled") };
    let gate = rig.store.gate_open_entries(run).await.unwrap().into_iter().find(|g| g.task_id == "T-003").unwrap();
    let no = rig.store.gate_attempt_next_no(gate.id).await.unwrap();
    let gate_branch = format!("gate/T-003.{}.{}.test", gate.id, no);
    git_cli(&bare, &bare_home, &["update-ref", "refs/heads/task/T-003", main.as_str()]);
    git_cli(&bare, &bare_home, &["update-ref", &format!("refs/heads/{gate_branch}"), main.as_str()]);
    let attempt = rig
        .store
        .claim_gate_attempt(
            gate.id,
            no,
            0,
            &worker_id,
            "gate-attempts/demo/1.0.dir",
            &gate_branch,
            "fp",
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .expect("the gate attempt is claimed");
    let exec_id = format!("gate.T-003.{}.{}.check0", gate.id, no);
    let (exec, created) = rig
        .store
        .create_exec(NewExec {
            id: Some(exec_id.clone()),
            worker_id: worker_id.clone(),
            tool: "shell".into(),
            input: json!({"command": "cargo test"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "gate".into(),
        })
        .await
        .unwrap();
    assert!(created, "{}", exec.id);
    rig.store.set_meta(&format!("gate_progress.{}", gate.id), "{}").await.unwrap();

    // Unknown fields are still refused, even with force, and write nothing.
    let bad = rig.post("/api/tasks/T-003/retire", json!({"reason": "x", "force": true, "extra": true})).await;
    assert!((400..500).contains(&bad.0), "unknown fields are refused: {bad:?}");
    assert_eq!(rig.store.task("T-003").await.unwrap().unwrap().state, TaskState::Gate);
    assert_eq!(rig.store.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Running);

    // Without force, a live gate attempt still refuses the retirement without mutation.
    let (code, body) = rig.post("/api/tasks/T-003/retire", json!({"reason": "stale", "force": false})).await;
    assert_eq!(code, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("checking it now"), "{body}");
    assert_eq!(rig.store.task("T-003").await.unwrap().unwrap().state, TaskState::Gate);
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.done_at), (GateState::Checking, None));
    assert_eq!(rig.store.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Running);
    assert!(rig.store.exec(&exec_id).await.unwrap().unwrap().is_open(), "the gate exec is still open");
    assert_eq!(rig.ctx.repos.rev("demo", &gate_branch).await.unwrap().as_deref(), Some(main.as_str()));
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Waiting);
    assert_eq!(rig.store.meta(&format!("gate_progress.{}", gate.id)).await.unwrap().as_deref(), Some("{}"));

    // force=true retires it: the attempt is superseded, its exec abandoned and its gate branch
    // deleted (the task branch stays), the entry is closed and the dependent is released.
    let mut rx = rig.events.subscribe();
    let (code, body) = rig.post("/api/tasks/T-003/retire", json!({"reason": "audit stuck", "force": true})).await;
    assert_eq!((code, body), (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-003".into() });
    assert_eq!(next(&mut rx).await, RunEvent::Gate);
    assert_eq!(next(&mut rx).await, RunEvent::Plan);

    let t = rig.store.task("T-003").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    assert_eq!(t.data.files, ["src/**"], "task data is kept");
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!(row.state, GateState::SentBack);
    assert!(row.done_at.is_some());
    assert!(row.reason.contains("retired by owner") && row.reason.contains("audit stuck"), "{}", row.reason);
    assert_eq!(rig.store.meta(&format!("gate_progress.{}", gate.id)).await.unwrap(), None);
    assert!(rig.store.gate_open_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_waiting_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_next(run).await.unwrap().is_none());

    let attempt_row = rig.store.gate_attempt(attempt.id).await.unwrap().unwrap();
    assert_eq!(attempt_row.state, AttemptState::Superseded);
    assert_eq!(attempt_row.cause, "retired");
    assert!(
        attempt_row.reason.contains("retired by owner") && attempt_row.reason.contains("audit stuck"),
        "{}",
        attempt_row.reason
    );
    assert!(attempt_row.ended_at.is_some());
    assert!(!attempt_row.dir_clean, "cleanup still owns the attempt's directory");
    let history = rig.store.gate_attempts(gate.id).await.unwrap();
    assert_eq!(history.len(), 1, "gate attempt history is kept");

    let exec = rig.store.exec(&exec_id).await.unwrap().unwrap();
    assert!(!exec.is_open(), "the live gate exec was abandoned");
    let out = exec.output.expect("the abandoned exec has an error output");
    assert!(
        out.is_error && out.content.contains("retired by owner") && out.content.contains("audit stuck"),
        "{}",
        out.content
    );

    assert_eq!(rig.ctx.repos.rev("demo", &gate_branch).await.unwrap(), None, "the gate branch was deleted");
    assert_eq!(
        rig.ctx.repos.rev("demo", "task/T-003").await.unwrap().as_deref(),
        Some(main.as_str()),
        "the task branch is kept"
    );
    assert_eq!(rig.ctx.repos.rev("demo", "main").await.unwrap().as_deref(), Some(main.as_str()), "main did not move");

    let after_row = rig.store.task(&after).await.unwrap().unwrap();
    assert_eq!((after_row.state, after_row.deps), (TaskState::Ready, Vec::new()));

    let note = rig
        .store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "task" && e.subject == "T-003" && e.title == "The owner retired T-003")
        .expect("the owner's retirement note");
    assert!(note.detail.contains("force=true") && note.detail.contains("audit stuck"), "{}", note.detail);
    let audit = rig.store.audit_for_project("demo", 100).await.unwrap();
    assert!(
        audit.iter().any(|r| r.action == "task.retire"
            && r.target == "T-003"
            && r.outcome == andaime_store::AuditOutcome::Ok
            && r.detail.contains("force=true")
            && r.detail.contains("audit stuck")),
        "{audit:?}"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_narrows_and_releases_leases_and_adds_leased_tasks() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut rx = rig.events.subscribe();

    // Narrow T-001's lease (currently src/**) to two concrete files.
    let long_reason = format!("smaller\n{}", "x".repeat(1500));
    let narrow = |body: Value| rig.post("/api/tasks/T-001/lease/narrow", body);
    let (code, ok_body) =
        narrow(json!({"lease_rev": 0, "files": ["src/a.rs", "src/b.rs"], "reason": long_reason})).await;
    assert_eq!((code, ok_body), (200, json!({"ok": true})));
    let mut got = vec![next(&mut rx).await, next(&mut rx).await];
    assert!(got.contains(&RunEvent::Task { id: "T-001".into() }) && got.contains(&RunEvent::Gate), "{got:?}");
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.data.files.clone(), t.data.lease_rev), (vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()], 1));
    let recent = rig.store.recent_events(20).await.unwrap();
    let lease_events: Vec<_> = recent.iter().filter(|e| e.kind == "lease").collect();
    assert_eq!(lease_events.len(), 1);
    assert_eq!(lease_events[0].title, "T-001's lease narrowed");
    assert!(lease_events[0].detail.contains("by owner"), "{}", lease_events[0].detail);
    for event in recent.iter().filter(|e| e.title.contains("narrowed")) {
        assert!(event.detail.chars().filter(|c| *c == 'x').count() <= 500, "bounded reason: {}", event.detail.len());
        assert!(!event.detail.contains('\n'), "flattened reason: {:?}", event.detail);
    }

    // Stale revision is a conflict; a non-subset is a bad request; unknown task is 404.
    assert_eq!(narrow(json!({"lease_rev": 0, "files": ["src/a.rs"]})).await.0, 409);
    assert_eq!(narrow(json!({"lease_rev": 1, "files": ["docs/x.md"]})).await.0, 400);
    assert_eq!(rig.post("/api/tasks/T-404/lease/narrow", json!({"lease_rev": 0, "reads": []})).await.0, 404);
    // A task in the merge gate holds its lease.
    assert_eq!(rig.post("/api/tasks/T-003/lease/narrow", json!({"lease_rev": 0, "files": ["src/c.rs"]})).await.0, 409);

    // Release one file, then refuse releasing the last build file.
    assert_eq!(rig.post("/api/tasks/T-001/lease/release", json!({"lease_rev": 1, "files": ["src/a.rs"]})).await.0, 200);
    got = vec![next(&mut rx).await, next(&mut rx).await];
    assert!(got.contains(&RunEvent::Task { id: "T-001".into() }) && got.contains(&RunEvent::Gate), "{got:?}");
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.data.files.clone(), t.data.lease_rev), (vec!["src/b.rs".to_owned()], 2));
    assert_eq!(rig.post("/api/tasks/T-001/lease/release", json!({"lease_rev": 2, "files": ["src/b.rs"]})).await.0, 400);
    // Project-scoped alias works with the current revision.
    assert_eq!(
        rig.post("/api/projects/demo/tasks/T-001/lease/narrow", json!({"lease_rev": 2, "reads": []})).await.0,
        200
    );
    let _ = rx.try_recv();

    // The owner's add_task accepts reads, exclusive and lease_mode.
    let (code, added) = rig
        .post(
            "/api/tasks",
            json!({
                "title": "Refund page", "description": "", "cluster": "store", "done_test": "pytest",
                "files": ["src/refund/**"], "reads": ["docs/refund.md"],
                "exclusive": ["resource:payments", "migrations/**"], "lease_mode": "optimistic"
            }),
        )
        .await;
    assert_eq!(code, 200, "{added}");
    let id = added["id"].as_str().unwrap();
    let added_task = rig.store.task(id).await.unwrap().unwrap();
    assert_eq!(added_task.data.reads, ["docs/refund.md"]);
    assert_eq!(added_task.data.exclusive, ["resource:payments", "migrations/**"]);
    assert_eq!(added_task.data.lease_mode, andaime_store::LeaseMode::Optimistic);
    rig.stop().await;
}
