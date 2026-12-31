use super::*;
use crate::testing::store;
use crate::{EnrollOutcome, Enrollment, NewToken, RenewProblem};
use serde_json::json;
use std::time::Duration;

/// Enrolls a worker with fingerprint `fp-<id>` and returns its id.
pub(crate) async fn enrolled(s: &Store, name: &str) -> String {
    let token = format!("t-{name}");
    let new = NewToken { id: &token, secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
    s.create_token(new).await.unwrap();
    let req = Enrollment { token_id: token, secret: "s".into(), name: name.into(), capabilities: json!({"cpus": 4}) };
    match s.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap() {
        EnrollOutcome::Enrolled { worker_id, .. } => worker_id,
        EnrollOutcome::Refused(p) => panic!("refused: {p:?}"),
    }
}

#[tokio::test]
async fn a_worker_session_is_recorded() {
    let (_d, s) = store().await;
    let a = enrolled(&s, "vm-a").await;
    assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Offline);
    s.worker_connected(&a, "10.0.0.5:4000", &json!({"cpus": 8})).await.unwrap();
    s.worker_heartbeat(&a, &json!({"running": 1})).await.unwrap();
    let w = s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap();
    assert_eq!(w.state, WorkerState::Online);
    assert_eq!(w.address.as_deref(), Some("10.0.0.5:4000"));
    assert_eq!((w.capabilities["cpus"].as_i64(), w.load["running"].as_i64()), (Some(8), Some(1)));
    s.set_worker_drain(&a, true).await.unwrap();
    s.set_worker_state(&a, WorkerState::Draining).await.unwrap();
    assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Draining);
    s.set_worker_drain(&a, false).await.unwrap();
    s.set_worker_state(&a, WorkerState::Online).await.unwrap();
    // It finished its last call for the drain, and says so after it was put back to work.
    s.set_worker_state(&a, WorkerState::Drained).await.unwrap();
    assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Online);
    s.mark_all_workers_offline().await.unwrap();
    assert_eq!(s.worker(&a).await.unwrap().unwrap().state, WorkerState::Offline);
    assert!(s.worker("w-99").await.unwrap().is_none());
}

#[tokio::test]
async fn a_revoked_worker_stays_revoked() {
    let (_d, s) = store().await;
    let a = enrolled(&s, "a").await;
    assert!(!s.worker(&a).await.unwrap().unwrap().revoked);
    assert!(s.revoke_worker(&a).await.unwrap());
    assert!(!s.revoke_worker("w-99").await.unwrap());
    s.worker_connected(&a, "10.0.0.5:4000", &json!({})).await.unwrap();
    assert!(s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap().revoked);
}

#[tokio::test]
async fn a_renewed_certificate_is_accepted_beside_the_old_until_it_is_used() {
    let (_d, s) = store().await;
    let a = enrolled(&s, "a").await;
    let b = enrolled(&s, "b").await;
    assert_eq!(s.worker(&a).await.unwrap().unwrap().renewed_at, None);

    // Only from the current certificate, for the worker it belongs to.
    assert_eq!(s.record_renewal(&a, "fp-w-02", "fp-new").await.unwrap(), Some(RenewProblem::NotCurrent));
    assert_eq!(s.record_renewal("w-99", "fp-w-01", "fp-new").await.unwrap(), Some(RenewProblem::Unknown));
    assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-new").await.unwrap(), None);
    assert!(s.worker(&a).await.unwrap().unwrap().renewed_at.is_some());
    assert_eq!(s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap().id, a);
    assert_eq!(s.worker_by_fingerprint("fp-new").await.unwrap().unwrap().id, a);
    assert_eq!(s.worker_by_fingerprint("fp-w-02").await.unwrap().unwrap().id, b);

    // A renewal it never used is replaced by the next one.
    assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-newer").await.unwrap(), None);
    assert!(s.worker_by_fingerprint("fp-new").await.unwrap().is_none());
    assert!(!s.switch_to_renewed(&a, "fp-new").await.unwrap());

    // Used: it is the current one, and the old one belongs to nobody.
    assert!(s.switch_to_renewed(&a, "fp-newer").await.unwrap());
    assert!(!s.switch_to_renewed(&a, "fp-newer").await.unwrap(), "once");
    assert_eq!(s.worker(&a).await.unwrap().unwrap().cert_fingerprint, "fp-newer");
    assert!(s.worker_by_fingerprint("fp-w-01").await.unwrap().is_none());
    assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-x").await.unwrap(), Some(RenewProblem::NotCurrent));
}

#[tokio::test]
async fn a_revoked_worker_cannot_renew_or_switch() {
    let (_d, s) = store().await;
    let a = enrolled(&s, "a").await;
    assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-new").await.unwrap(), None);
    assert!(s.revoke_worker(&a).await.unwrap());
    assert_eq!(s.record_renewal(&a, "fp-w-01", "fp-newer").await.unwrap(), Some(RenewProblem::Revoked));
    assert!(!s.switch_to_renewed(&a, "fp-new").await.unwrap());
    // Both certificates still lead to the worker, which the hub refuses as revoked.
    assert!(s.worker_by_fingerprint("fp-new").await.unwrap().unwrap().revoked);
    assert!(s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap().revoked);
}

#[tokio::test]
async fn workers_are_listed_in_enrollment_order() {
    let (_d, s) = store().await;
    enrolled(&s, "a").await;
    enrolled(&s, "b").await;
    let ids: Vec<_> = s.list_workers().await.unwrap().into_iter().map(|w| w.id).collect();
    assert_eq!(ids, ["w-01", "w-02"]);
}

#[tokio::test]
async fn a_corrupt_json_column_is_an_error_not_a_null() {
    let (_d, s) = store().await;
    let a = enrolled(&s, "a").await;
    s.db.write(move |c| c.execute("UPDATE workers SET load = 'not json' WHERE id = ?1", [a]).ctx("corrupt").map(drop))
        .await
        .unwrap();
    assert!(s.list_workers().await.is_err());
}

#[tokio::test]
async fn worker_metadata_round_trips_faults_quarantine_doctor_version_and_operations() {
    let (_d, s) = store().await;
    let a = enrolled(&s, "a").await;
    // Faults are appended atomically and bounded, newest kept.
    for i in 0..5 {
        s.record_worker_fault(&a, &json!({"at": i, "code": "git_unreadable", "worker_fault": true}), 3).await.unwrap();
    }
    let faults = s.worker_faults(&a).await.unwrap();
    assert_eq!(faults.iter().map(|f| f["at"].as_i64().unwrap()).collect::<Vec<_>>(), [2, 3, 4]);
    s.clear_worker_faults(&a).await.unwrap();
    assert!(s.worker_faults(&a).await.unwrap().is_empty(), "an undrained worker starts with a fresh fault window");
    assert!(s.worker_faults("w-99").await.unwrap().is_empty());

    s.set_worker_quarantine(&a, Some(&json!({"until_ms": 123, "reason": "two faults"}))).await.unwrap();
    assert_eq!(s.worker_quarantine(&a).await.unwrap().unwrap()["reason"], "two faults");
    s.set_worker_quarantine(&a, None).await.unwrap();
    assert!(s.worker_quarantine(&a).await.unwrap().is_none());

    s.set_worker_doctor(&a, 456, &json!({"problems": ["agents/a/T-1: no usable git directory"]})).await.unwrap();
    let doctor = s.worker_doctor(&a).await.unwrap().unwrap();
    assert_eq!(
        (doctor["at"].as_i64(), doctor["report"]["problems"][0].as_str()),
        (Some(456), Some("agents/a/T-1: no usable git directory"))
    );

    assert!(s.worker_version(&a).await.unwrap().is_none());
    s.set_worker_version(&a, "0.1.0").await.unwrap();
    assert_eq!(s.worker_version(&a).await.unwrap().as_deref(), Some("0.1.0"));

    // Operations persist independently, are listed by worker and only active ones are selectable.
    let op = |id: &str, state: &str, started: i64| json!({"id": id, "state": state, "started_at": started, "kind": "repair"});
    s.put_worker_operation(&a, &op("op_1", "pending", 1)).await.unwrap();
    s.put_worker_operation(&a, &op("op_2", "done", 2)).await.unwrap();
    s.put_worker_operation(&a, &op("op_3", "running", 3)).await.unwrap();
    assert_eq!(s.worker_operations(&a).await.unwrap().len(), 3);
    assert_eq!(s.worker_operation("op_2").await.unwrap().unwrap().1["state"], "done");
    let active: Vec<String> = s
        .active_worker_operations()
        .await
        .unwrap()
        .into_iter()
        .map(|(_, op)| op["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(active, ["op_1", "op_3"]);
    // Replacing an operation keeps one row.
    s.put_worker_operation(&a, &op("op_1", "done", 1)).await.unwrap();
    assert_eq!(s.worker_operations(&a).await.unwrap().len(), 3);
    assert!(s.put_worker_operation(&a, &json!({"state": "done"})).await.is_err());
    s.close().await;
}

#[tokio::test]
async fn moving_an_agent_off_a_worker_keeps_its_task() {
    let (_d, s) = store().await;
    let run_id = s.current_run("demo").await.unwrap().id;
    s.ensure_configured_agent(crate::NewAgent {
        id: "builder-01".into(),
        run_id,
        cluster: "build".into(),
        role: "builder".into(),
    })
    .await
    .unwrap();
    // No task row is needed for this metadata update; the row starts with no worker.
    assert!(!s.set_agent_worker("nobody", Some("w-01")).await.unwrap());
    assert!(s.set_agent_worker("builder-01", Some("w-01")).await.unwrap());
    let row = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(row.worker_id.as_deref(), Some("w-01"));
    assert!(s.set_agent_worker("builder-01", None).await.unwrap());
    let row = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(row.worker_id, None);
    assert!(s.set_agent_worker("builder-01", Some("w-02")).await.unwrap());
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().worker_id.as_deref(), Some("w-02"));
}
