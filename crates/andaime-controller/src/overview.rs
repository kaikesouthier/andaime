//! The Overview page's data: one snapshot built from the store, the hub and the limiters, and
//! pushed to open panels every couple of seconds. [`demo`] is the mockup's sample run, for
//! comparing the real panel with the design (`/?demo`).
//!
//! The JSON shape here is the panel's contract (`panel/src/types.ts`): change both together.

mod assess;
mod attention;
mod demo;
mod desk;
mod health;
mod inputs;
mod issue;
mod pressure;
mod shape;
mod snapshot;
mod thresholds;

pub use assess::assess;
pub use demo::demo;
pub(crate) use desk::questions;
pub use health::{health_now, health_with_rows, load_run_health, status_contradicts_health};
pub use inputs::{AgentStats, GateSetup, GateStats, HealthInputs, PassedOver, Standstill, WorkStats, WorkerCapacity};
pub use issue::{HealthIssue, HealthOverall, IssueSeverity, Remediation, RunHealth, how_long_ms};
pub use pressure::{ProviderPressure, in_line, pressure_from_limiters, pressure_from_schedulers};
pub use shape::{
    Agents, At, Attention, Band, Card, CardOption, Chart, Cluster, ControllerInfo, Desk, Gate, Limit, Link, Mesh,
    MeshAgent, Overview, Own, Phase, PhaseState, Project, Review, Slots, Tests, Throughput, Workers,
};
pub(crate) use thresholds::IDLE_NO_WORK;
pub use thresholds::{
    AGENT_IDLE_WITH_TASK_MS, AGENT_STALE_MS, GATE_BACKLOG_FLOOR, GATE_BACKLOG_PER_SLOT, GATE_BACKLOG_WAIT_MS,
    GATE_NO_WORKER_AFTER_MS, GATE_NO_WORKER_BAD_WAIT_MS, GATE_RATE_WINDOW_MS, GATE_SEND_BACK_STORM, GATE_SLOW_CHECK_MS,
    GATE_STANDSTILL_BAD_MS, GATE_STANDSTILL_GROUPS, GATE_STANDSTILL_MS, GATE_STARVED_AFTER_MS,
    GATE_STARVED_BAD_WAIT_MS, GATE_STUCK_CHECK_MS, GATE_SUPERSEDE_STORM, GATE_TASK_LOOP, HEALTH_AGENT,
    HEALTH_CLEARED_PREFIX, HEALTH_EVENT_KIND, IDLE_BEHIND_GATE_AFTER_MS, IDLE_BEHIND_GATE_MIN, IDLE_RUNNABLE_AFTER_MS,
    NO_PROGRESS_MS, PLANNER_FEED_ASKS, PROVIDER_QUEUE_STALL_MS, STATUS_CARD_TTL_MS, TASK_ORPHANED_MS,
    WORKER_ERROR_SHARE_PCT, WORKER_ERROR_STORM,
};

use crate::config::{Config, ProjectConfig};
use crate::hub::Hub;
use crate::run::Spend;
use crate::run::prove::yours;
use crate::run::results::Results;
use crate::run::shots::{Shot, Shots};
use andaime_provider::{Limiter, LimiterSnapshot};
use andaime_store::{CardRow, Store, StoreError};
use snapshot::Moment;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Builds [`Overview`] snapshots. Keeps the last minute of limiter counters for the rates.
pub struct OverviewSource {
    config: Arc<Config>,
    store: Store,
    hub: Arc<Hub>,
    /// One per provider account.
    limiters: Vec<Arc<Limiter>>,
    /// (time ms, requests, tokens) per snapshot, for per-minute rates. Bounded by time.
    samples: Mutex<VecDeque<(i64, u64, u64)>>,
    shots: Shots,
    /// What was read of the projects' own numbers and findings.
    pub(crate) results: Results,
}

impl OverviewSource {
    #[must_use]
    pub fn new(config: Arc<Config>, store: Store, hub: Arc<Hub>, limiters: Vec<Arc<Limiter>>) -> Self {
        let (samples, shots, results) = (Mutex::new(VecDeque::new()), Shots::default(), Results::default());
        Self { config, store, hub, limiters, samples, shots, results }
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The provider limiters' snapshots now, for the status and health views.
    #[must_use]
    pub fn limiter_snapshots(&self) -> Vec<LimiterSnapshot> {
        self.limiters.iter().map(|l| l.snapshot()).collect()
    }

    /// The Overview as of now; `spend` is the budgeted accounts' day, which the desk's rules read.
    ///
    /// # Errors
    /// The store failed.
    pub async fn snapshot(&self, signed_in: &'static str, spend: Vec<Spend>) -> Result<Overview, StoreError> {
        let legacy = self.config.legacy_project_config();
        self.snapshot_for(&legacy, signed_in, spend).await
    }

    /// The Overview of `project` as of now, whole: [`Overview::with_spend`] adds the accounts'
    /// day, and [`Overview::seen_by`] takes out what a caller may not see.
    ///
    /// # Errors
    /// The store failed.
    pub async fn snapshot_for(
        &self,
        project: &ProjectConfig,
        signed_in: &'static str,
        spend: Vec<Spend>,
    ) -> Result<Overview, StoreError> {
        let moment = Moment::of(self, project).await?;
        let found = moment.look_up(spend).await?;
        let pictures = self.asked_about(project.id(), moment.run.id, &found.cards).await?;
        Ok(moment.overview(found, &pictures, signed_in))
    }

    /// The pictures for each of `cards` that asks how something looks, by the card's id.
    async fn asked_about(
        &self,
        project: &str,
        run_id: i64,
        cards: &[CardRow],
    ) -> Result<HashMap<i64, Vec<Shot>>, StoreError> {
        let asked: Vec<(i64, String)> = cards.iter().filter_map(|c| Some((c.id, yours::asked_by(c)?))).collect();
        if asked.is_empty() {
            return Ok(HashMap::new());
        }
        let shots = self.shots.of_main(&self.store, project, run_id).await?;
        let rows = self.store.outcomes(project).await?;
        let of = |id: &str| rows.iter().find(|r| r.id == id).map(|r| yours::pictures(&r.data, shots.clone()));
        Ok(asked.into_iter().filter_map(|(card, id)| Some((card, of(&id)?))).collect())
    }

    /// Requests and tokens per minute over the last minute of snapshots.
    fn throughput(&self, now: i64, limiters: &[LimiterSnapshot]) -> Throughput {
        let requests: u64 = limiters.iter().map(|s| s.requests).sum();
        let tokens: u64 = limiters.iter().map(|s| s.tokens_used).sum();
        let mut q = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        q.push_back((now, requests, tokens));
        while q.len() > 2 && q.front().is_some_and(|(t, _, _)| now - t > MINUTE_MS) {
            q.pop_front();
        }
        let Some(&(t0, r0, k0)) = q.front() else { return Throughput::default() };
        let span_ms = now - t0;
        if span_ms < 1000 {
            return Throughput::default();
        }
        let per_minute = |delta: u64| {
            let span = u64::try_from(span_ms).unwrap_or(1);
            delta.saturating_mul(60_000) / span
        };
        Throughput {
            turns_per_min: per_minute(requests.saturating_sub(r0)),
            tokens_per_min: per_minute(tokens.saturating_sub(k0)),
            cache_hit_pct: None,
        }
    }
}

fn slots(limiters: &[LimiterSnapshot]) -> Slots {
    let sum = |f: fn(&LimiterSnapshot) -> u32| limiters.iter().map(f).sum::<u32>();
    let (total, in_use) = (sum(|s| s.max_concurrency), sum(|s| s.in_use));
    let (control_total, control_in_use) = (sum(|s| s.reserve_for_control), sum(|s| s.in_use_control));
    Slots {
        in_use,
        total,
        bulk_in_use: in_use.saturating_sub(control_in_use),
        bulk_total: total.saturating_sub(control_total),
        control_in_use,
        control_total,
        providers: limiters.len(),
    }
}

fn phases(ids: &[String], current: usize) -> Vec<Phase> {
    ids.iter()
        .enumerate()
        .map(|(i, id)| Phase {
            id: id.clone(),
            label: phase_label(id),
            state: match i.cmp(&current) {
                std::cmp::Ordering::Less => PhaseState::Done,
                std::cmp::Ordering::Equal => PhaseState::Current,
                std::cmp::Ordering::Greater => PhaseState::Next,
            },
        })
        .collect()
}

fn phase_label(id: &str) -> String {
    match id {
        "run" => "Run and improve".into(),
        other => {
            let mut chars = other.chars();
            chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
        }
    }
}

#[allow(clippy::cast_precision_loss)] // hours on a chart: f64 is more than precise enough
fn hours(ms: i64) -> f64 {
    ms as f64 / HOUR_MS as f64
}

/// Total memory in GB, rounded; `None` where `/proc/meminfo` cannot be read (not Linux).
fn memory_gb() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb =
        meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok())?;
    Some((kb + 512 * 1024) / (1024 * 1024))
}

#[cfg(test)]
mod tests;
