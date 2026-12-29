//! A checkout that is broken is mended, one that cannot be seen is left alone.

use super::*;
use crate::run::supervisor::setup::testkit::{SetupLink, setup_world};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[test]
fn pwd_errors_classify_missing_vs_transient_and_retry_suffixes_are_fresh() {
    assert_eq!(classify_pwd_error("Error: the working directory agents/a/T-1 does not exist."), Probe::Missing);
    assert_eq!(classify_pwd_error("`agents/a/T-1` is not a checkout on this worker"), Probe::Missing);
    assert!(matches!(classify_pwd_error("Error: the worker is busy"), Probe::Transient(_)));
    assert_eq!(setup_retry_suffix(0), "");
    assert_eq!(setup_retry_suffix(1), ".r1");
    assert_eq!(setup_retry_suffix(2), ".r2");
}

#[tokio::test]
async fn ensure_checkout_recovers_a_held_checkout_instead_of_rechecking_out() {
    let link = SetupLink::new();
    *link.status.lock().unwrap() =
        Some(json!({"dir": "agents/builder-01/T-001", "exists": false, "git_dir": false, "held": true}));
    *link.recover.lock().unwrap() =
        Some(json!({"dir": "agents/builder-01/T-001", "restored": 1, "exists": true, "held": false}));
    link.pwd_missing_once.store(true, Ordering::SeqCst);
    let w = setup_world(Arc::clone(&link)).await;
    let ctl = Ctl::default();
    let ws = w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("checkout recovered");
    assert_eq!(ws.as_deref(), Some("/work/agents/builder-01/T-001"));
    let calls = link.calls.lock().unwrap().clone();
    let actions: Vec<String> = calls
        .iter()
        .map(|c| c.input.get("action").and_then(Value::as_str).map_or_else(|| c.tool.clone(), str::to_owned))
        .collect();
    assert_eq!(actions, ["shell", "checkout_status", "recover_checkout", "shell"], "{actions:?}");
    let ids: Vec<String> = calls.iter().map(|c| c.id.clone().unwrap_or_default()).collect();
    assert!(ids[0].ends_with(".probe.pwd"), "{ids:?}");
    assert!(ids[1].ends_with(".status"), "{ids:?}");
    assert!(ids[2].ends_with(".recover"), "{ids:?}");
    assert!(ids[3].ends_with(".probe3.pwd"), "{ids:?}");
}

#[tokio::test]
async fn ensure_checkout_leaves_the_checkout_alone_on_a_transient_probe_failure() {
    let link = SetupLink::new();
    *link.pwd_always_error.lock().unwrap() = Some("Error: the worker is busy".into());
    let w = setup_world(Arc::clone(&link)).await;
    let ctl = Ctl::default();
    let ws = w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("no error");
    assert_eq!(ws, None, "an unknown workspace path is not treated as a missing checkout");
    let calls = link.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3, "pwd retried twice with fresh ids");
    let ids: Vec<String> = calls.iter().map(|c| c.id.clone().unwrap_or_default()).collect();
    assert!(ids[0].ends_with(".probe.pwd"), "{ids:?}");
    assert!(ids[1].ends_with(".probe.r1.pwd"), "{ids:?}");
    assert!(ids[2].ends_with(".probe.r2.pwd"), "{ids:?}");
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c.input.get("action").and_then(Value::as_str), Some("checkout" | "checkout_status"))),
        "a transient probe failure must not re-checkout over the agent's files"
    );
}

#[tokio::test]
async fn ensure_checkout_repairs_a_corrupt_checkout_and_records_the_worker_fault() {
    let link = SetupLink::new();
    {
        let mut seq = link.status_seq.lock().unwrap();
        seq.push_back(json!({
            "dir": "agents/builder-01/T-001", "exists": true, "git_dir": true, "held": false,
            "problem": "the git directory has a broken reflog (`logs/HEAD` is not a readable file)",
        }));
        seq.push_back(json!({
            "dir": "agents/builder-01/T-001", "exists": true, "git_dir": true, "held": false,
            "head": "abc", "tree": "def", "branch": "task/T-001", "clean": false,
        }));
    }
    link.pwd_missing_once.store(true, Ordering::SeqCst);
    let w = setup_world(Arc::clone(&link)).await;
    let ctl = Ctl::default();
    let ws =
        w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("the corrupt checkout is repaired");
    assert_eq!(ws.as_deref(), Some("/work/agents/builder-01/T-001"));
    let calls = link.calls.lock().unwrap().clone();
    let actions: Vec<String> = calls
        .iter()
        .map(|c| c.input.get("action").and_then(Value::as_str).map_or_else(|| c.tool.clone(), str::to_owned))
        .collect();
    assert!(actions.iter().any(|a| a == "repair_workspace"), "{actions:?}");
    assert!(!actions.iter().any(|a| a == "checkout"), "no fresh checkout overwrites the agent's files: {actions:?}");
    let faults = w.store.worker_faults("w-1").await.unwrap();
    assert_eq!(faults.len(), 1);
    assert_eq!((faults[0]["code"].as_str(), faults[0]["worker_fault"].as_bool()), (Some("git_unreadable"), Some(true)));
}
