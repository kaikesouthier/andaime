//! Durable worker lifecycle operations and maintenance calls: `doctor`, `drain` (finish or
//! evacuate), `repair` (drain → evacuate → repair workspace → verify → undrain) and `undrain`.
//!
//! Operations are stored as JSON rows in the store (`worker.op.<id>`) so an interrupted
//! operation resumes after a controller restart. A single background pass in the hub runs
//! pending operations for connected workers, one step at a time, recording each step's outcome.
//! Maintenance calls are `repo` execs with `requested_by = "controller"`; the hub dispatches
//! them even to a draining or quarantined worker, and the worker accepts the read-only
//! `doctor`/`repair_workspace` actions while draining.
//!
//! An update is an operation too, so that no other starts meanwhile, but [`super::update`] runs it.
//!
//! A repair the hub queued itself is tried again after a pause when it fails: nobody asked for
//! it, so nobody would ask again, and the worker would stay drained.

mod doctor;
mod leftovers;
mod repair;
mod supervisors;

pub(super) use doctor::Findings;
pub(crate) use doctor::doctor_loop;
pub(crate) use leftovers::leftovers_loop;
pub(super) use repair::AUTO_REPAIR;

use super::update::UPDATE;
use super::{Hub, HubEvent};
use andaime_store::{Level, NewEvent, NewExec, StoreError, now_ms};
use doctor::first_problems;
use repair::next_try;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

/// Why a worker operation or maintenance call failed.
#[derive(Debug, thiserror::Error)]
pub enum WorkerOpError {
    #[error("there is no worker {0}")]
    NoSuchWorker(String),
    #[error("worker {0} was revoked")]
    Revoked(String),
    #[error("worker {0} is not connected")]
    NotConnected(String),
    #[error("{0}")]
    Failed(String),
    /// The projects named here were being stopped at that moment, or started anew: soon it works.
    #[error("{0} was being stopped or started again")]
    Restarting(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<super::HubError> for WorkerOpError {
    fn from(e: super::HubError) -> Self {
        match e {
            super::HubError::NoSuchWorker(id) => Self::NoSuchWorker(id),
            super::HubError::Revoked(id) => Self::Revoked(id),
            super::HubError::NotConnected(id) => Self::NotConnected(id),
            super::HubError::Store(e) => Self::Store(e),
            other @ super::HubError::CannotRenew(_) => Self::Failed(other.to_string()),
        }
    }
}

fn new_op_id() -> String {
    format!("wop_{}", ulid::Ulid::new().to_string().to_ascii_lowercase())
}

/// A pending operation. Its `attempt` counts from 1; it does not start before `not_before`.
pub(super) fn new_op(
    worker_id: &str,
    kind: &str,
    detail: &str,
    params: &Value,
    attempt: u64,
    not_before: i64,
) -> Value {
    let now = now_ms();
    json!({
        "id": new_op_id(),
        "worker": worker_id,
        "kind": kind,
        "state": "pending",
        "step": "queued",
        "detail": detail,
        "params": params,
        "attempt": attempt,
        "not_before": not_before,
        "started_at": now,
        "updated_at": now,
        "steps": [],
    })
}

/// Whether `op` is a later try still waiting for its pause to end.
fn is_waiting(op: &Value) -> bool {
    op.get("not_before").and_then(Value::as_i64).is_some_and(|at| at > now_ms())
}

pub(super) fn op_update(op: &mut Value, state: Option<&str>, step: Option<&str>, detail: Option<String>) {
    let Some(obj) = op.as_object_mut() else { return };
    if let Some(state) = state {
        obj.insert("state".to_owned(), json!(state));
    }
    if let Some(step) = step {
        obj.insert("step".to_owned(), json!(step));
    }
    if let Some(detail) = detail {
        obj.insert("detail".to_owned(), json!(detail.chars().take(400).collect::<String>()));
    }
    obj.insert("updated_at".to_owned(), json!(now_ms()));
}

fn op_step(op: &mut Value, step: &str, state: &str, detail: String) {
    let short: String = detail.chars().take(200).collect();
    op_update(op, None, Some(step), Some(detail));
    if let Some(obj) = op.as_object_mut() {
        let steps = obj.entry("steps").or_insert_with(|| json!([]));
        if !steps.is_array() {
            *steps = json!([]);
        }
        if let Some(arr) = steps.as_array_mut() {
            arr.push(json!({"step": step, "state": state, "detail": short}));
        }
    }
}

/// The workers that one of the operations `active` drains, repairs or updates. A doctor only looks.
pub(super) fn seen_to(active: &[(String, Value)]) -> BTreeSet<String> {
    let looks = |op: &Value| op.get("kind").and_then(Value::as_str) == Some("doctor");
    active.iter().filter(|(_, op)| !looks(op)).map(|(worker, _)| worker.clone()).collect()
}

impl Hub {
    pub(crate) fn is_connected(&self, worker_id: &str) -> bool {
        self.conns().get(worker_id).is_some_and(|c| c.tx.is_some())
    }

    async fn save_op(&self, worker_id: &str, op: &mut Value) -> Result<(), WorkerOpError> {
        op_update(op, None, None, None);
        self.store.put_worker_operation(worker_id, op).await?;
        Ok(())
    }

    /// Requests a durable worker operation (`drain` with mode `finish`/`evacuate`, `repair`,
    /// `doctor` or `undrain`). Returns the pending operation row. When the worker already has an
    /// active operation, that one is returned (operations are serialized per worker), unless it
    /// is an automatic repair waiting for its next try: this one takes its place.
    ///
    /// # Errors
    /// The worker is unknown or revoked, the operation is not known, or the store failed.
    pub async fn request_worker_operation(
        &self,
        worker_id: &str,
        kind: &str,
        params: Value,
    ) -> Result<Value, WorkerOpError> {
        let worker =
            self.store.worker(worker_id).await?.ok_or_else(|| WorkerOpError::NoSuchWorker(worker_id.to_owned()))?;
        if worker.revoked {
            return Err(WorkerOpError::Revoked(worker_id.to_owned()));
        }
        if !matches!(kind, "drain" | "repair" | "doctor" | "undrain") {
            return Err(WorkerOpError::Failed(format!("`{kind}` is not a worker operation")));
        }
        if kind == "drain"
            && let Some(mode) = params.get("mode").and_then(Value::as_str)
            && !matches!(mode, "finish" | "evacuate")
        {
            return Err(WorkerOpError::Failed(format!("`{mode}` is not a drain mode (use finish or evacuate)")));
        }
        let active = self.store.active_worker_operations().await?;
        if let Some((_, mut op)) = active.into_iter().find(|(w, _)| w == worker_id) {
            if op.get("kind").and_then(Value::as_str) == Some(UPDATE) {
                return Err(WorkerOpError::Failed(format!(
                    "worker {worker_id} is being updated: wait for that to end"
                )));
            }
            if !is_waiting(&op) {
                return Ok(op);
            }
            op_update(&mut op, Some("failed"), None, Some(format!("replaced by a requested {kind}")));
            self.save_op(worker_id, &mut op).await?;
        }
        let op = new_op(worker_id, kind, "", &params, 1, 0);
        self.store.put_worker_operation(worker_id, &op).await?;
        self.emit(HubEvent::Workers);
        self.ops_wake.notify_waiters();
        Ok(op)
    }

    /// Every stored operation of `worker_id`, oldest first.
    ///
    /// # Errors
    /// The store failed.
    pub async fn worker_operations(&self, worker_id: &str) -> Result<Vec<Value>, WorkerOpError> {
        Ok(self.store.worker_operations(worker_id).await?.into_iter().map(|(_, op)| op).collect())
    }

    /// One stored operation by id.
    ///
    /// # Errors
    /// The store failed.
    pub async fn worker_operation(&self, op_id: &str) -> Result<Option<Value>, WorkerOpError> {
        Ok(self.store.worker_operation(op_id).await?.map(|(_, op)| op))
    }

    /// Runs the shortest maintenance `repo` action on `worker_id` and returns its JSON answer.
    pub(crate) async fn maintenance_repo(
        self: &std::sync::Arc<Self>,
        worker_id: &str,
        input: Value,
        timeout_secs: u32,
    ) -> Result<Value, WorkerOpError> {
        let action = input.get("action").and_then(Value::as_str).unwrap_or("repo").to_owned();
        let exec_id = format!("controller.repo.{}.{action}", ulid::Ulid::new().to_string().to_ascii_lowercase());
        let new = NewExec {
            id: Some(exec_id.clone()),
            worker_id: worker_id.to_owned(),
            tool: "repo".into(),
            input,
            cwd: None,
            timeout_secs,
            requested_by: "controller".into(),
        };
        let row = self.exec_in(new, None).await.map_err(WorkerOpError::from)?;
        let done = if row.is_open() {
            let wait = Duration::from_secs(u64::from(timeout_secs) + 10);
            if let Some(done) = self.wait_exec(&exec_id, wait).await.map_err(WorkerOpError::from)? {
                done
            } else {
                let _ = self.cancel_exec(&exec_id).await;
                return Err(WorkerOpError::Failed(format!(
                    "worker {worker_id} did not answer repo {action} within {} s",
                    u64::from(timeout_secs) + 10
                )));
            }
        } else {
            row
        };
        let output = done.output.ok_or_else(|| WorkerOpError::Failed(format!("repo {action} gave no output")))?;
        if output.is_error {
            return Err(WorkerOpError::Failed(format!(
                "repo {action}: {}",
                super::faults::informative_line(&output.content)
            )));
        }
        serde_json::from_str(&output.content)
            .map_err(|e| WorkerOpError::Failed(format!("repo {action} answered with bad JSON: {e}")))
    }

    /// Runs one pass over pending/running worker operations. Called by the hub's background
    /// loop; also safe to call directly in tests.
    pub async fn process_worker_operations(self: &std::sync::Arc<Self>) {
        let active = match self.store.active_worker_operations().await {
            Ok(active) => active,
            Err(e) => {
                tracing::warn!(error = %e, "could not read worker operations");
                return;
            }
        };
        for (worker, mut op) in active {
            if self.ops_stop.is_cancelled() {
                return;
            }
            // An operation for an offline worker waits for its reconnect.
            if !self.is_connected(&worker) || is_waiting(&op) {
                continue;
            }
            if op.get("state").and_then(Value::as_str) == Some("done") {
                continue;
            }
            let kind = op.get("kind").and_then(Value::as_str).unwrap_or_default().to_owned();
            if kind == UPDATE {
                continue;
            }
            let result = match kind.as_str() {
                "drain" => self.run_drain_op(&worker, &mut op).await,
                "repair" => self.run_repair_op(&worker, &mut op).await,
                "doctor" => self.run_doctor_op(&worker, &mut op).await,
                "undrain" => self.run_undrain_op(&worker, &mut op).await,
                other => Err(WorkerOpError::Failed(format!("unknown worker operation `{other}`"))),
            };
            let final_result = match result {
                Ok(state) => Ok(state),
                Err(e) => {
                    let detail = e.to_string();
                    op_update(&mut op, Some("failed"), None, Some(detail.clone()));
                    tracing::warn!(worker = %worker, kind, error = %detail, "worker operation failed");
                    Err(())
                }
            };
            let _ = self.save_op(&worker, &mut op).await;
            if final_result.is_err() {
                let mut detail = op.get("detail").and_then(Value::as_str).unwrap_or_default().to_owned();
                let mut level = Level::Warn;
                if let Some(next) = next_try(&worker, &op) {
                    match self.store.put_worker_operation(&worker, &next).await {
                        Ok(()) => {
                            level = Level::Note;
                            let plan = next.get("detail").and_then(Value::as_str).unwrap_or_default();
                            detail = format!("{detail}. Next: {plan}.");
                        }
                        Err(e) => tracing::warn!(worker = %worker, error = %e, "could not queue the next repair try"),
                    }
                }
                self.event(NewEvent {
                    level,
                    kind: "worker",
                    subject: worker.clone(),
                    title: format!("Worker {worker} {kind} did not finish"),
                    detail,
                    link: "fleet",
                })
                .await;
            }
            self.emit(HubEvent::Workers);
        }
    }

    async fn run_drain_op(&self, worker: &str, op: &mut Value) -> Result<(), WorkerOpError> {
        op_update(op, Some("running"), Some("drain"), Some("draining".into()));
        self.save_op(worker, op).await?;
        let mode = op.get("params").and_then(|p| p.get("mode")).and_then(Value::as_str).unwrap_or("finish").to_owned();
        self.drain(worker, true).await.map_err(WorkerOpError::from)?;
        op_step(op, "drain", "done", format!("draining ({mode})"));
        self.save_op(worker, op).await?;
        let mut detail = format!("drained ({mode})");
        if mode == "evacuate" {
            let summary = self.evacuate(worker).await?;
            op_step(op, "evacuate", "done", summary.clone());
            detail = format!("{detail}; {summary}");
        }
        op_update(op, Some("done"), Some("done"), Some(detail));
        Ok(())
    }

    async fn run_doctor_op(self: &std::sync::Arc<Self>, worker: &str, op: &mut Value) -> Result<(), WorkerOpError> {
        op_update(op, Some("running"), Some("doctor"), Some("running the workspace doctor".into()));
        self.save_op(worker, op).await?;
        let report = self.worker_doctor(worker).await?;
        let problems = report.get("problem_count").and_then(Value::as_u64).unwrap_or(0);
        let detail = if problems == 0 {
            "doctor is healthy".to_owned()
        } else {
            format!("doctor found {problems} problem(s): {}", first_problems(&report))
        };
        op_step(op, "doctor", if problems == 0 { "done" } else { "failed" }, detail.clone());
        op_update(op, Some(if problems == 0 { "done" } else { "failed" }), Some("doctor"), Some(detail));
        Ok(())
    }

    async fn run_undrain_op(self: &std::sync::Arc<Self>, worker: &str, op: &mut Value) -> Result<(), WorkerOpError> {
        op_update(op, Some("running"), Some("verify"), Some("verifying the workspace before undraining".into()));
        self.save_op(worker, op).await?;
        let known = op.pointer("/params/known").and_then(|k| Findings::deserialize(k).ok()).unwrap_or_default();
        self.undrain_as_before(worker, &known).await?;
        op_step(op, "verify", "done", "doctor is healthy".into());
        op_step(op, "undrain", "done", "worker takes work again".into());
        op_update(op, Some("done"), Some("done"), Some("verified and undrained".into()));
        Ok(())
    }
}
