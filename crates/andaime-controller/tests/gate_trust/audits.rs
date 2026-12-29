//! The audit reads a clean checkout of the merge commit, or none.

use crate::models::call;
use crate::worker::{PwdMode, worker};
use crate::world::world;
use andaime_controller::run::gate::{AUDIT_TRIES, GateWorker, HOLD_AFTER, Step};
use andaime_store::{GateState, TaskState};
use serde_json::json;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn the_audit_reads_a_clean_checkout_of_the_merge_commit() {
    let script = vec![
        call("c1", "read", &json!({"path": "marker.txt"})),
        call("c2", "verdict", &json!({"decision": "approve"})),
    ];
    let w = world(Some(script), Some("pytest -q"), Some(worker("boot-a", true)), false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
    let commit = w.main();
    let tree = w.ctx.repos.tree("demo", &commit).await.unwrap();
    let audit_dir = format!("gate-audit/demo/{}.0", w.gate_id);
    let prefix = format!("gate.T-001.{}.0.audit1.", w.gate_id);
    let ran = w.ran();
    let checkout = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "checkout_commit")
        .expect("the audit's checkout_commit ran");
    assert_eq!(
        checkout.input,
        json!({"action": "checkout_commit", "project": "demo", "dir": audit_dir, "commit": commit})
    );
    assert!(checkout.id.starts_with(&prefix) && checkout.id.ends_with(".checkout"), "{}", checkout.id);
    let verify = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "verify_checkout" && c.input["dir"] == audit_dir.as_str())
        .expect("the audit's verify_checkout ran");
    assert_eq!(verify.input, json!({"action": "verify_checkout", "dir": audit_dir, "commit": commit, "tree": tree}));
    assert!(verify.id.starts_with(&prefix) && verify.id.contains(".verify"), "{}", verify.id);
    assert!(verify.id.contains(".verify.e"), "the audit verify carries the env tag: {}", verify.id);
    let merge_call = ran.iter().find(|c| c.tool == "repo" && c.input["action"] == "merge").expect("the merge ran");
    let work_dir = merge_call.input["dir"].as_str().expect("merge names its checkout").to_owned();
    assert!(work_dir.starts_with("gate-attempts/demo/"), "{work_dir}");
    let project =
        ran.iter().find(|c| c.tool == "shell" && c.input["command"] == "pytest -q").expect("the project done-test ran");
    assert_eq!(project.cwd.as_deref(), Some(work_dir.as_str()), "the project done-test stays in the attempt checkout");
    let read = ran.iter().find(|c| c.tool == "read").expect("the audit read ran");
    assert_eq!(read.cwd.as_deref(), Some(audit_dir.as_str()), "the audit reads its own clean checkout");
    let out = w.fake.journal.lock().unwrap().get(&read.id).cloned().unwrap();
    assert_eq!(out.content, "print('b')", "the audit never sees the marker file the done-test wrote in gate/demo");
    let pwd = ran.iter().find(|c| c.tool == "shell" && c.input["command"] == "pwd").expect("pwd ran");
    assert_eq!(pwd.cwd.as_deref(), Some(audit_dir.as_str()));
    assert!(pwd.id.starts_with(&prefix) && pwd.id.ends_with(".pwd"), "{}", pwd.id);
}

#[tokio::test]
async fn the_audit_workspace_that_cannot_be_resolved_fails_closed() {
    for mode in [PwdMode::Error, PwdMode::Empty, PwdMode::Relative, PwdMode::Wrong] {
        let script = vec![
            call("c1", "read", &json!({"path": "app.py"})),
            call("c2", "verdict", &json!({"decision": "approve"})),
        ];
        let w = world(Some(script), None, Some(worker("boot-a", true)), false).await;
        *w.fake.pwd.lock().unwrap() = mode;
        let before = w.main();
        let mut gate = w.gate();
        assert_eq!(gate.step().await.unwrap(), Step::Done, "{mode:?}");
        assert_eq!(w.main(), before, "{mode:?}: nothing merged");
        assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Paused, "{mode:?}");
        let ran = w.ran();
        assert!(!ran.iter().any(|c| c.tool == "read"), "{mode:?}: no read reached the worker");
        for n in 1..=AUDIT_TRIES {
            let id = format!("gate.T-001.{}.0.audit{n}.pwd", w.gate_id);
            assert!(ran.iter().any(|c| c.id == id), "{mode:?}: missing {id}");
        }
    }
}

#[tokio::test]
async fn legacy_worker_keeps_auditing_in_the_gate_checkout() {
    let script =
        vec![call("c1", "read", &json!({"path": "app.py"})), call("c2", "verdict", &json!({"decision": "approve"}))];
    let legacy = GateWorker { checkout_commit: false, verify_checkout: false, ..worker("boot-a", true) };
    let w = world(Some(script), None, Some(legacy), false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let ran = w.ran();
    assert!(
        !ran.iter()
            .any(|c| c.tool == "repo"
                && matches!(c.input["action"].as_str(), Some("checkout_commit" | "verify_checkout"))),
        "no guarded checkout on a legacy worker"
    );
    let work_dir = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "merge")
        .and_then(|c| c.input["dir"].as_str())
        .expect("the merge ran")
        .to_owned();
    assert!(work_dir.starts_with("gate-attempts/demo/"), "{work_dir}");
    let read = ran.iter().find(|c| c.tool == "read").expect("the audit read ran");
    assert_eq!(read.cwd.as_deref(), Some(work_dir.as_str()), "a legacy worker audits inside the attempt checkout");
    let pwd = ran.iter().find(|c| c.tool == "shell" && c.input["command"] == "pwd").expect("pwd ran");
    assert_eq!(pwd.cwd.as_deref(), Some(work_dir.as_str()));
}

#[tokio::test]
async fn a_wrong_audit_checkout_never_reaches_the_audit_model() {
    let script = vec![call("c1", "verdict", &json!({"decision": "approve"}))];
    let w = world(Some(script), None, Some(worker("boot-a", true)), false).await;
    w.fake.wrong_checkout_tree.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(step, Step::Wait(_)), "{step:?}");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before);
    assert!(!w.ran().iter().any(|c| c.tool == "read"), "no audit read ran");
    let task = w.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::Paused, 0),
        "an audit checkout fault is infrastructure: held, never charged to the task"
    );
    let entry = w.ctx.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert_eq!(entry.state, GateState::SentBack);
}
