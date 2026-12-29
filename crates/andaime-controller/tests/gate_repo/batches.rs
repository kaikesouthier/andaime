//! A member of a batch that has nothing to merge.

use crate::world::{World, world};
use andaime_controller::run::gate::{
    BatchOutcome, Before, GateCommitter, GateControl, GateExec, GateMetrics, LandOutcome, run_batch,
};
use andaime_controller::run::repo;
use andaime_store::{AttemptCarry, AttemptTimings, BatchState, GateBatchRow, NewGateBatchEntry};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn batch_step_merge_no_op_is_a_member_failure_not_infra() {
    let w = world().await;
    let main = w.main();
    w.fake.lie_no_op.store(true, Ordering::SeqCst);
    let task_row = w.ctx.store.task("T-001").await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            w.gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old.0.0",
            &fp,
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let merged = w.bare.merge_commit(&main, &w.task_commit, "gate/T-001.old.0.0");
    let tree = w.bare.rev(&format!("{merged}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &main, &w.task_commit, &merged, &tree).await.unwrap());
    assert!(w.ctx.store.attempt_ready(attempt.id, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let ulid = repo::new_ulid();
    let entries =
        vec![NewGateBatchEntry { gate_id: w.gate_id, attempt_id: attempt.id, task_id: "T-001".into(), rank: 0 }];
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.ctx.run_id, &main, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries)
        .await
        .unwrap()
        .unwrap();
    let batch_entries = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    let metrics = Arc::new(GateMetrics::new());
    let outcome =
        run_batch(&w.ctx, &(Arc::clone(&w.fake) as Arc<dyn GateExec>), &metrics, batch, batch_entries, Before::Nothing)
            .await;
    match outcome {
        BatchOutcome::Failed { step, cause, reason } => {
            assert_eq!((step, cause), (Some(0), "no_op_member"), "{reason}");
            assert!(reason.contains("no-op"), "{reason}");
        }
        _ => panic!("a no-op batch step must fail over to serial landing, not infra-retry"),
    }
    assert!(w.ran().iter().any(|c| c.input["action"] == "merge"), "the merge step ran and was classified");
}

#[tokio::test]
async fn batch_member_already_contained_in_the_base_is_excluded_before_any_merge() {
    let w = world().await;
    let main = w.main();
    w.bare.git(&["update-ref", "refs/heads/task/T-001", &main]);
    let task_row = w.ctx.store.task("T-001").await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            w.gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old.0.0",
            &fp,
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let tree = w.bare.rev("refs/heads/main^{tree}");
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &main, &main, &main, &tree).await.unwrap());
    assert!(w.ctx.store.attempt_ready(attempt.id, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let ulid = repo::new_ulid();
    let entries =
        vec![NewGateBatchEntry { gate_id: w.gate_id, attempt_id: attempt.id, task_id: "T-001".into(), rank: 0 }];
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.ctx.run_id, &main, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries)
        .await
        .unwrap()
        .unwrap();
    let batch_entries = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    let metrics = Arc::new(GateMetrics::new());
    let outcome =
        run_batch(&w.ctx, &(Arc::clone(&w.fake) as Arc<dyn GateExec>), &metrics, batch, batch_entries, Before::Nothing)
            .await;
    match outcome {
        BatchOutcome::Failed { step, cause, reason } => {
            assert_eq!((step, cause), (Some(0), "no_op_member"), "{reason}");
            assert!(reason.contains("already contained"), "{reason}");
        }
        _ => panic!("an already-contained member must fail the batch over to serial landing"),
    }
    assert!(w.ran().is_empty(), "no merge ran for an already-contained member: {:?}", w.ran());
}

/// A batch of T-001 alone, which passed everything by itself.
async fn batch_of_one(w: &World) -> GateBatchRow {
    let (store, main) = (&w.ctx.store, w.main());
    let (dir, branch) = ("gate-attempts/demo/old", "gate/T-001.old.0.0");
    let fp = repo::plan_fingerprint(&w.ctx.settings, &store.task("T-001").await.unwrap().unwrap());
    let carry = AttemptCarry::default();
    let attempt = store.claim_gate_attempt(w.gate_id, 0, 0, "w-01", dir, branch, &fp, "", carry).await;
    let attempt = attempt.unwrap().unwrap().id;
    let merged = w.bare.merge_commit(&main, &w.task_commit, branch);
    let tree = w.bare.rev(&format!("{merged}^{{tree}}"));
    assert!(store.attempt_record_candidate(attempt, &main, &w.task_commit, &merged, &tree).await.unwrap());
    assert!(store.attempt_ready(attempt, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
    let entries = [NewGateBatchEntry { gate_id: w.gate_id, attempt_id: attempt, task_id: "T-001".into(), rank: 0 }];
    let (plan_fp, ulid) = (repo::batch_plan_fingerprint(&w.ctx.settings), repo::new_ulid());
    let batch = store.create_gate_batch(w.ctx.run_id, &main, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries);
    batch.await.unwrap().unwrap()
}

/// What a worker could not do is told with its step once.
#[tokio::test]
async fn a_batch_whose_merge_breaks_names_the_step_once() {
    let w = world().await;
    let batch = batch_of_one(&w).await;
    w.fake.merge_breaks.store(true, Ordering::SeqCst);
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let outcome = run_batch(&w.ctx, &exec, &Arc::new(GateMetrics::new()), batch, Vec::new(), Before::Nothing).await;
    let BatchOutcome::Infra(error) = outcome else { panic!("a merge that breaks is nobody's fault") };
    let error = error.to_string();
    assert!(error.contains("unrelated histories"), "{error}");
    assert_eq!(error.matches("repo merge:").count(), 1, "{error}");
}

#[tokio::test]
async fn the_time_a_landing_took_is_still_there_when_the_batch_has_landed() {
    let w = world().await;
    let batch = batch_of_one(&w).await;
    let id = batch.id;
    let (exec, metrics) = (Arc::clone(&w.fake) as Arc<dyn GateExec>, Arc::new(GateMetrics::new()));
    let outcome = run_batch(&w.ctx, &exec, &metrics, batch, Vec::new(), Before::Nothing).await;
    assert!(matches!(outcome, BatchOutcome::Ready { .. }), "nothing is wrong with it");
    let committer = GateCommitter::new(w.ctx.clone(), exec, Arc::new(GateControl::new()), metrics);
    let ready = w.ctx.store.gate_batch(id).await.unwrap().unwrap();
    let out = committer.land_batch(&ready, &[]).await.unwrap();
    assert!(matches!(out, LandOutcome::Merged { .. }), "{out:?}");
    let landed = w.ctx.store.gate_batch(id).await.unwrap().unwrap();
    assert_eq!(landed.state, BatchState::Merged);
    assert!(landed.timings.landing_ms > 0, "git moved main: {:?}", landed.timings);
}
