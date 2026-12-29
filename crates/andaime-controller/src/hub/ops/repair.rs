//! The repair of a worker: drained, freed of its agents, mended, looked at and put back to work.

use super::doctor::first_problems;
use super::{WorkerOpError, new_op, op_step, op_update};
use crate::hub::Hub;
use andaime_store::now_ms;
use serde_json::{Value, json};

/// How long a workspace repair may take, in seconds.
const REPAIR_TIMEOUT_SECS: u32 = 600;
/// The reason of the repairs the hub queues itself, for a worker it quarantined.
pub(in crate::hub) const AUTO_REPAIR: &str = "auto-quarantine";
/// How often an automatic repair is tried in all, and the pause between two tries.
const AUTO_REPAIR_TRIES: u64 = 3;
const AUTO_REPAIR_PAUSE_MS: i64 = 2 * 60_000;

/// The operation that tries `failed` again, if it is an automatic repair with tries left.
pub(super) fn next_try(worker_id: &str, failed: &Value) -> Option<Value> {
    let attempt = attempt_of(failed);
    let params = failed.get("params")?;
    let automatic = failed.get("kind").and_then(Value::as_str) == Some("repair")
        && params.get("reason").and_then(Value::as_str) == Some(AUTO_REPAIR);
    if !automatic || attempt >= AUTO_REPAIR_TRIES {
        return None;
    }
    let next = attempt + 1;
    let detail = format!("try {next} of {AUTO_REPAIR_TRIES}, after a pause");
    Some(new_op(worker_id, "repair", &detail, params, next, now_ms().saturating_add(AUTO_REPAIR_PAUSE_MS)))
}

fn attempt_of(op: &Value) -> u64 {
    op.get("attempt").and_then(Value::as_u64).unwrap_or(1)
}

impl Hub {
    /// Queues a pending repair operation for `worker_id` unless it already has an active one.
    /// Returns whether a new operation was queued.
    pub async fn ensure_repair_operation(&self, worker_id: &str, why: &str) -> Result<bool, WorkerOpError> {
        let active = self.store.active_worker_operations().await?;
        if active.iter().any(|(w, _)| w == worker_id) {
            return Ok(false);
        }
        // The worker may be offline: the operation still waits for it to connect.
        let op = new_op(worker_id, "repair", &format!("queued: {why}"), &json!({"reason": why}), 1, 0);
        self.store.put_worker_operation(worker_id, &op).await?;
        self.ops_wake.notify_waiters();
        Ok(true)
    }

    pub(super) async fn run_repair_op(
        self: &std::sync::Arc<Self>,
        worker: &str,
        op: &mut Value,
    ) -> Result<(), WorkerOpError> {
        // The owner may have put the worker back to work in the pause before this try.
        if attempt_of(op) > 1 && self.store.worker(worker).await?.is_some_and(|w| !w.draining) {
            op_update(op, Some("done"), Some("done"), Some("the worker was undrained before this try".into()));
            return Ok(());
        }
        op_update(op, Some("running"), Some("drain"), Some("draining for repair".into()));
        self.save_op(worker, op).await?;
        self.drain(worker, true).await.map_err(WorkerOpError::from)?;
        op_step(op, "drain", "done", "draining".into());
        self.save_op(worker, op).await?;

        op_update(op, None, Some("evacuate"), Some("evacuating agents".into()));
        self.save_op(worker, op).await?;
        let summary = self.evacuate(worker).await?;
        op_step(op, "evacuate", "done", summary);
        self.save_op(worker, op).await?;

        op_update(op, None, Some("repair_workspace"), Some("quarantining bad checkouts and repairing".into()));
        self.save_op(worker, op).await?;
        match self.maintenance_repo(worker, json!({"action": "repair_workspace"}), REPAIR_TIMEOUT_SECS).await {
            Ok(repaired) => {
                let detail = format!(
                    "quarantined {}, masters removed {}, skipped {}",
                    repaired.get("quarantined").and_then(Value::as_u64).unwrap_or(0),
                    repaired.get("masters_removed").and_then(Value::as_u64).unwrap_or(0),
                    repaired.get("skipped").and_then(Value::as_u64).unwrap_or(0),
                );
                op_step(op, "repair_workspace", "done", detail);
            }
            // An older worker without the guarded repair action still gets doctor verification
            // and undrain; the skipped step is recorded explicitly.
            Err(WorkerOpError::Failed(message))
                if message.to_ascii_lowercase().contains("bad repo input")
                    || message.contains("unknown variant `repair_workspace`") =>
            {
                op_step(op, "repair_workspace", "skipped", "this worker does not support repair_workspace".into());
            }
            Err(e) => return Err(e),
        }
        self.save_op(worker, op).await?;

        op_update(op, None, Some("verify"), Some("verifying the repaired workspace".into()));
        self.save_op(worker, op).await?;
        let report = self.worker_doctor(worker).await?;
        let problems = report.get("problem_count").and_then(Value::as_u64).unwrap_or(0);
        let ok = report.get("workspace").and_then(Value::as_bool).unwrap_or(false)
            && report.get("ok").and_then(Value::as_bool).unwrap_or(problems == 0)
            && problems == 0;
        if !ok {
            let detail = format!("doctor still reports {problems} problem(s): {}", first_problems(&report));
            op_step(op, "verify", "failed", detail.clone());
            return Err(WorkerOpError::Failed(detail));
        }
        op_step(op, "verify", "done", "doctor is healthy".into());
        self.clear_worker_quarantine(worker, "workspace repaired and verified by doctor").await;
        self.save_op(worker, op).await?;

        op_update(op, None, Some("undrain"), Some("undraining the repaired worker".into()));
        self.save_op(worker, op).await?;
        self.drain(worker, false).await.map_err(WorkerOpError::from)?;
        self.resume_evacuated(worker).await;
        op_step(op, "undrain", "done", "worker takes work again".into());
        op_update(op, Some("done"), Some("done"), Some("repaired, verified and undrained".into()));
        Ok(())
    }
}
