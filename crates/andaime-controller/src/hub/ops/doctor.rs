//! The doctor of a worker's workspace: asked by the clock, by the owner, and before a worker takes work again.

use super::WorkerOpError;
use crate::hub::Hub;
use andaime_store::{Level, NewEvent, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// What a worker's doctor finds wrong with its folders.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::hub) struct Findings {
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

/// How long a worker workspace doctor may take, in seconds.
const DOCTOR_TIMEOUT_SECS: u32 = 60;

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
    pub(in crate::hub) async fn findings(self: &std::sync::Arc<Self>, worker_id: &str) -> Findings {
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
    pub(in crate::hub) async fn healthy(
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
    pub(in crate::hub) async fn undrain_as_before(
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
}

pub(super) fn first_problems(report: &Value) -> String {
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
