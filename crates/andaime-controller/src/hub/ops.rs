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

use super::update::UPDATE;
use super::{Hub, HubEvent};
use crate::run::supervisor::{Evacuation, Supervisor, SupervisorError};
use andaime_store::{Level, NewEvent, NewExec, StoreError, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// What a worker's doctor finds wrong with its folders.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Findings {
    /// The first of them, a line each.
    problems: Vec<String>,
    count: u64,
}

impl Findings {
    fn of(report: &Value) -> Self {
        let problems: Vec<String> = report
            .get("problems")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(|p| p.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let listed = u64::try_from(problems.len()).unwrap_or(u64::MAX);
        Self { count: report.get("problem_count").and_then(Value::as_u64).unwrap_or(0).max(listed), problems }
    }

    /// Whether nothing is wrong that was not wrong before.
    fn all_in(&self, before: &Self) -> bool {
        self.count <= before.count && self.problems.iter().all(|p| before.problems.contains(p))
    }
}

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

/// How long a worker workspace doctor may take, in seconds.
const DOCTOR_TIMEOUT_SECS: u32 = 60;
/// How long a workspace repair may take, in seconds.
const REPAIR_TIMEOUT_SECS: u32 = 600;
/// The reason of the repairs the hub queues itself, for a worker it quarantined.
pub(super) const AUTO_REPAIR: &str = "auto-quarantine";
/// How often an automatic repair is tried in all, and the pause between two tries.
const AUTO_REPAIR_TRIES: u64 = 3;
const AUTO_REPAIR_PAUSE_MS: i64 = 2 * 60_000;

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

/// The operation that tries `failed` again, if it is an automatic repair with tries left.
fn next_try(worker_id: &str, failed: &Value) -> Option<Value> {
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

/// How often connected workers get a scheduled workspace doctor.
const DOCTOR_EVERY: Duration = Duration::from_secs(900);
/// The delay before the first scheduled doctor, so a fresh controller has workers connected.
const DOCTOR_DELAY: Duration = Duration::from_secs(30);

/// The scheduled workspace doctor on every connected worker with the repo tool, until `stop`: one
/// for the controller, whichever projects run. Results are stored on the worker and worker health
/// events are recorded on changes; the same doctor the worker repair lifecycle verifies with.
pub(crate) async fn doctor_loop(hub: Arc<Hub>, stop: CancellationToken) {
    let mut next = tokio::time::Instant::now() + DOCTOR_DELAY;
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep_until(next) => {}
        }
        next = tokio::time::Instant::now() + DOCTOR_EVERY;
        for worker in hub.live_workers() {
            if stop.is_cancelled() {
                return;
            }
            if !worker.capabilities.tools.iter().any(|t| t == "repo") {
                continue;
            }
            if let Err(e) = hub.worker_doctor(&worker.id).await {
                tracing::debug!(worker = %worker.id, error = %e, "scheduled worker doctor did not run");
            }
        }
    }
}

impl Hub {
    /// Makes a run's supervisor known, so its agents on a worker are moved and carried on with
    /// those of the others, and count as that worker's load.
    pub fn attach_supervisor(&self, supervisor: Supervisor) {
        self.attached().insert(supervisor.run_id(), supervisor);
    }

    /// Forgets the supervisor of a run that ended.
    pub fn detach_supervisor(&self, run_id: i64) {
        self.attached().remove(&run_id);
    }

    /// The runs place their agents one after another: all of them hear of a worker at once, and
    /// each would otherwise move its idle agents to the same empty one.
    pub(crate) async fn placing(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.placing.lock().await
    }

    /// The runs' pools grow one after another, each until its new agents are placed: the model's
    /// streams and the workers' room are one for all of them, and what is left is what the agents of
    /// every run leave. Taken before [`placing`](Self::placing), never while holding it.
    pub(crate) async fn scaling(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.scaling.lock().await
    }

    /// The supervisor of every run at work.
    #[must_use]
    pub fn supervisors(&self) -> Vec<Supervisor> {
        self.attached().values().cloned().collect()
    }

    /// The runs at work now.
    #[must_use]
    pub fn runs_at_work(&self) -> Vec<i64> {
        self.attached().keys().copied().collect()
    }

    fn attached(&self) -> MutexGuard<'_, BTreeMap<i64, Supervisor>> {
        self.supervisors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the agents of every run go on that were held because no other worker could take them
    /// from `worker`.
    async fn resume_evacuated(&self, worker: &str) {
        for supervisor in self.supervisors() {
            if let Err(e) = supervisor.resume_evacuation_paused(worker).await {
                tracing::warn!(%worker, run = supervisor.run_id(), error = %e, "could not resume evacuation-paused agents");
            }
        }
    }

    pub(crate) fn is_connected(&self, worker_id: &str) -> bool {
        self.conns().get(worker_id).is_some_and(|c| c.tx.is_some())
    }

    async fn save_op(&self, worker_id: &str, op: &mut Value) -> Result<(), WorkerOpError> {
        op_update(op, None, None, None);
        self.store.put_worker_operation(worker_id, op).await?;
        Ok(())
    }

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

    /// Runs the worker's read-only workspace doctor, stores the report, and records a worker
    /// event when its health changes. Returns the report.
    ///
    /// # Errors
    /// The worker is unknown/revoked/offline, the call failed, or the store failed.
    pub async fn worker_doctor(self: &std::sync::Arc<Self>, worker_id: &str) -> Result<Value, WorkerOpError> {
        let worker =
            self.store.worker(worker_id).await?.ok_or_else(|| WorkerOpError::NoSuchWorker(worker_id.to_owned()))?;
        if worker.revoked {
            return Err(WorkerOpError::Revoked(worker_id.to_owned()));
        }
        if !self.is_connected(worker_id) {
            return Err(WorkerOpError::NotConnected(worker_id.to_owned()));
        }
        let report = self.maintenance_repo(worker_id, json!({"action": "doctor"}), DOCTOR_TIMEOUT_SECS).await?;
        let problems: Vec<String> = report
            .get("problems")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(|p| p.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let ok = report.get("workspace").and_then(Value::as_bool).unwrap_or(false)
            && report.get("ok").and_then(Value::as_bool).unwrap_or(problems.is_empty())
            && problems.is_empty();
        let previous_ok = self
            .store
            .worker_doctor(worker_id)
            .await
            .ok()
            .flatten()
            .and_then(|d| d.get("report").and_then(|r| r.get("ok")).and_then(Value::as_bool));
        self.store.set_worker_doctor(worker_id, now_ms(), &report).await?;
        match (previous_ok, ok) {
            (Some(true) | None, false) => {
                self.event(NewEvent {
                    level: Level::Warn,
                    kind: "worker",
                    subject: worker_id.to_owned(),
                    title: format!("Worker {worker_id} has workspace problems"),
                    detail: problems.iter().take(3).cloned().collect::<Vec<_>>().join("; "),
                    link: "fleet",
                })
                .await;
            }
            (Some(false), true) => {
                self.event(NewEvent {
                    level: Level::Info,
                    kind: "worker",
                    subject: worker_id.to_owned(),
                    title: format!("Worker {worker_id} doctor is healthy"),
                    detail: "The workspace checks passed.".into(),
                    link: "fleet",
                })
                .await;
            }
            _ => {}
        }
        Ok(report)
    }

    /// What `worker_id`'s doctor finds wrong now; nothing if it does not answer, so that whatever
    /// it finds later counts as new.
    pub(super) async fn findings(self: &std::sync::Arc<Self>, worker_id: &str) -> Findings {
        match self.worker_doctor(worker_id).await {
            Ok(report) => Findings::of(&report),
            Err(e) => {
                tracing::warn!(worker = %worker_id, error = %e, "the doctor did not answer");
                Findings::default()
            }
        }
    }

    /// The report of `worker_id`'s doctor, if that finds nothing wrong that is not in `known`.
    ///
    /// # Errors
    /// The worker is unknown/revoked/offline, the doctor reports problems, or the store failed.
    pub(super) async fn healthy(
        self: &std::sync::Arc<Self>,
        worker_id: &str,
        known: &Findings,
    ) -> Result<Value, WorkerOpError> {
        let report = self.worker_doctor(worker_id).await?;
        let found = Findings::of(&report);
        let says_ok = report.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let ok = report.get("workspace").and_then(Value::as_bool).unwrap_or(false)
            && (says_ok || found.count > 0)
            && found.all_in(known);
        if !ok {
            let new = found.problems.iter().filter(|p| !known.problems.contains(p)).take(3);
            return Err(WorkerOpError::Failed(format!(
                "worker {worker_id} is not healthy yet: {}",
                new.map(String::as_str).collect::<Vec<_>>().join("; ")
            )));
        }
        Ok(report)
    }

    /// Verifies `worker_id` is healthy and undrains it. Refuses while the doctor still reports
    /// problems, so an owner undrain cannot put broken work back into service silently.
    ///
    /// # Errors
    /// The worker is unknown/revoked/offline, the doctor reports problems, or the store failed.
    pub async fn verified_undrain(self: &std::sync::Arc<Self>, worker_id: &str) -> Result<Value, WorkerOpError> {
        self.undrain_as_before(worker_id, &Findings::default()).await
    }

    /// [`Self::verified_undrain`] for a worker that was at work with the problems in `known`.
    pub(super) async fn undrain_as_before(
        self: &std::sync::Arc<Self>,
        worker_id: &str,
        known: &Findings,
    ) -> Result<Value, WorkerOpError> {
        let report = self.healthy(worker_id, known).await?;
        self.clear_worker_quarantine(worker_id, "owner undrain after a healthy doctor").await;
        let connected = self.drain(worker_id, false).await.map_err(WorkerOpError::from)?;
        self.resume_evacuated(worker_id).await;
        Ok(json!({"ok": true, "connected": connected, "doctor": report}))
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

    /// Moves the agents off a worker the owner just drained, in the background: their next calls
    /// would wait there until it takes work again. With no other worker to go to they do wait.
    pub(crate) fn free_drained(self: &std::sync::Arc<Self>, worker: &str) {
        if !self.live_workers().iter().any(|w| w.id != worker && !w.draining) {
            return;
        }
        let (hub, worker) = (std::sync::Arc::clone(self), worker.to_owned());
        tokio::spawn(async move {
            match hub.evacuate(&worker).await {
                Ok(summary) => tracing::info!(worker, summary, "a drained worker's agents go on elsewhere"),
                Err(error) => tracing::warn!(worker, %error, "a drained worker's agents could not all be moved"),
            }
        });
    }

    /// Moves the agents of every run at work off `worker`. One run that cannot does not keep the
    /// others' agents there, but the worker is not free then.
    pub(crate) async fn evacuate(&self, worker: &str) -> Result<String, WorkerOpError> {
        self.evacuate_all_but(worker, &BTreeSet::new()).await
    }

    /// The same for all but the agents of `busy`, who stay with what they run there.
    pub(crate) async fn evacuate_all_but(
        &self,
        worker: &str,
        busy: &BTreeSet<String>,
    ) -> Result<String, WorkerOpError> {
        let supervisors = self.supervisors();
        if supervisors.is_empty() {
            let agents = self.store.agents_on_workers(None).await?.get(worker).map_or(0, |on| on.agents);
            if agents > 0 {
                return Err(WorkerOpError::Failed(format!(
                    "{agents} agent(s) are assigned to {worker} but no run supervisor is attached to evacuate them"
                )));
            }
            return Ok("no agents to evacuate".into());
        }
        let mut report = Evacuation::default();
        let mut failed = Vec::new();
        for supervisor in supervisors {
            match supervisor.evacuate_all_but(worker, busy).await {
                Ok(of_run) => report.add(of_run),
                // Its project was stopped meanwhile: nobody waits for its agents.
                Err(SupervisorError::Stopped)
                    if self.supervisors().iter().all(|s| s.run_id() != supervisor.run_id()) => {}
                Err(e) => failed.push(format!("{}: {e}", supervisor.project())),
            }
        }
        if !failed.is_empty() {
            return Err(WorkerOpError::Failed(failed.join("; ")));
        }
        let summary = format!(
            "moved {}, paused {}, skipped {}, no alternative {}",
            report.moved, report.paused, report.skipped, report.no_alternative
        );
        if !report.errors.is_empty() {
            tracing::warn!(worker, errors = ?report.errors, "some agents could not be evacuated");
        }
        Ok(summary)
    }

    async fn run_repair_op(self: &std::sync::Arc<Self>, worker: &str, op: &mut Value) -> Result<(), WorkerOpError> {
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

fn first_problems(report: &Value) -> String {
    let list: Vec<&str> = report
        .get("problems")
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(Value::as_str).take(3).collect())
        .unwrap_or_default();
    if list.is_empty() { "no details".to_owned() } else { list.join("; ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_problems_that_were_not_there_before_count_as_new() {
        let found =
            |problems: &[&str], count: u64| Findings::of(&json!({"problems": problems, "problem_count": count}));
        let before = found(&["a: broken", "b: broken"], 2);
        assert!(before.all_in(&before) && found(&["b: broken"], 1).all_in(&before) && found(&[], 0).all_in(&before));
        assert!(!found(&["b: broken", "c: broken"], 2).all_in(&before), "another one");
        assert!(!found(&["a: broken", "b: broken"], 3).all_in(&before), "one more than the report lists");
        assert!(!before.all_in(&Findings::default()));
        assert_eq!(Findings::of(&json!({"ok": true})), Findings::default());
    }
}
