//! What the gate does beside its work: settling when all is idle, old branches, its numbers.

use super::GateScheduler;
use super::wake::SettleEnd;
use crate::run::gate::GateError;
use crate::run::gate::metrics::{SlotTable, attempt_stats};
use crate::run::gate::settle::Settle;
use andaime_store::{AttemptState, GateAttemptRow, GateState};
use std::time::Duration;
use tokio::time::Instant;

/// How often the metrics are logged with the statistics of the last day's attempts; a change of
/// the metrics alone is logged at once.
pub(super) const METRICS_EVERY: Duration = Duration::from_secs(300);

impl GateScheduler {
    /// Finalizes books for legacy post-CAS `checking` entries (an older controller moved main
    /// and stopped before the books): no active attempt, `commit_sha` already on main. Runs under
    /// the landing lock so a concurrent pause write orders before or after the books.
    pub(super) async fn recover_legacy(&mut self) -> Result<(), GateError> {
        let _guard = self.gate.control.lock().await;
        if self.paused_now().await {
            return Ok(());
        }
        let run_id = self.gate.ctx.run_id;
        let waiting = self.gate.ctx.store.gate_waiting_entries(run_id).await?;
        for entry in waiting {
            if entry.state != GateState::Checking || entry.commit_sha.is_none() {
                continue;
            }
            let Some(task) = self.gate.ctx.store.task(&entry.task_id).await? else { continue };
            self.gate.recover_legacy_post_cas(&entry, &task).await?;
        }
        Ok(())
    }

    pub(super) async fn settle_if_idle(&mut self) -> Result<SettleEnd, GateError> {
        let run_id = self.gate.ctx.run_id;
        let open = self.gate.ctx.store.gate_open_entries(run_id).await?;
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await?;
        let active_batch = self.gate.ctx.store.active_gate_batch(run_id).await?;
        if !open.is_empty()
            || !active.is_empty()
            || active_batch.is_some()
            || !self.handles.is_empty()
            || !self.running.is_empty()
            || !self.batch_running.is_empty()
        {
            // Once it is idle again it settles at once, whatever an earlier try waited for.
            self.settle_wait = None;
            self.settle_due = true;
            return Ok(SettleEnd::Continue);
        }
        if !self.settle_due && self.settle_wait.is_none_or(|at| at > Instant::now()) {
            return Ok(SettleEnd::Continue);
        }
        self.settle_due = false;
        self.settle_wait = None;
        self.gate.metrics.record_settle_attempt();
        match self.gate.settle().await? {
            Settle::Done => Ok(SettleEnd::Done),
            Settle::Stopped => Ok(SettleEnd::Stopped),
            Settle::Idle => Ok(SettleEnd::Continue),
            Settle::Wait(why) => {
                tracing::info!(%why, "the check of main waits");
                self.settle_wait = Some(Instant::now() + crate::run::gate::RETRY_AFTER);
                Ok(SettleEnd::Continue)
            }
        }
    }

    pub(super) async fn maintenance(&mut self, _kill: bool) -> Result<(), GateError> {
        if self.gate.ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let run_id = self.gate.ctx.run_id;
        let project = self.gate.project().to_owned();
        if self.last_cleanup.elapsed() >= self.cleanup_every {
            self.last_cleanup = Instant::now();
            let cancel = self.gate.ctx.shutdown.clone();
            self.cleanup_dirs(&cancel, false).await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            self.cleanup_batch_dirs(&cancel, false).await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            self.cleanup_legacy_dirs(&cancel).await?;
        }
        if self.gate.ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let open = self.gate.ctx.store.gate_open_entries(run_id).await?;
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await?;
        let active_batch = self.gate.ctx.store.active_gate_batch(run_id).await?;
        let idle = open.is_empty()
            && active.is_empty()
            && active_batch.is_none()
            && self.handles.is_empty()
            && self.running.is_empty()
            && self.batch_running.is_empty();
        if self.last_gc.elapsed() >= self.gc_every || (idle && !self.gc_clean_idle) {
            self.last_gc = Instant::now();
            self.gc_branches(&project).await?;
            if idle {
                self.gc_clean_idle = true;
            }
        }
        if !idle {
            self.gc_clean_idle = false;
        }
        Ok(())
    }

    /// Deletes orphan gate branches: stale settle branches of runs without a stored check,
    /// batch step branches only when their batch row is terminal (or absent and their run is
    /// terminal), and attempt branches of any run of the project that no active attempt owns.
    /// Never deletes a branch an active attempt or an active batch owns (audit P2-6 / P0-11).
    async fn gc_branches(&mut self, project: &str) -> Result<(), GateError> {
        let branches = self.gate.ctx.repos.branches(project, "gate/").await?;
        let batch_prefix = format!("gate/batch.{project}.");
        for branch in branches {
            // Phase 2 short batch branch: gate/b.<batch_id>.<step>.<ulid>. Batch ids are global;
            // the batch row's state decides (missing row = orphan, safe to sweep).
            if let Some(rest) = branch.strip_prefix("gate/b.")
                && let Some(batch_id) = rest.split('.').next().and_then(|b| b.parse::<i64>().ok())
            {
                let keep = self.gate.ctx.store.gate_batch(batch_id).await?.is_some_and(|row| row.state.is_active());
                if !keep {
                    self.gate.delete_branch(&branch).await;
                }
                continue;
            }
            if branch.starts_with("gate/batch.") {
                if let Some(rest) = branch.strip_prefix(&batch_prefix)
                    && let Some(batch_run) = rest.split('.').next().and_then(|r| r.parse::<i64>().ok())
                {
                    // Blueprint-shaped batch branch: a known batch row's state decides; an
                    // unknown batch row is swept only when its run is terminal (done or ended).
                    let parts: Vec<&str> = rest.split('.').collect();
                    let row = match parts.get(1).and_then(|b| b.parse::<i64>().ok()) {
                        Some(batch_id) => self.gate.ctx.store.gate_batch(batch_id).await?,
                        None => None,
                    };
                    if let Some(row) = row {
                        if !row.state.is_active() {
                            self.gate.delete_branch(&branch).await;
                        }
                    } else {
                        let run = self.gate.ctx.store.run_by_id(batch_run).await?;
                        if run.is_some_and(|r| r.done_at.is_some() || r.ended_at.is_some()) {
                            self.gate.delete_branch(&branch).await;
                        }
                    }
                }
                continue;
            }
            if let Some(rest) = branch.strip_prefix("gate/main.") {
                let parts: Vec<&str> = rest.split('.').collect();
                let keep = match parts.first().and_then(|r| r.parse::<i64>().ok()) {
                    Some(run) => match self.gate.ctx.store.meta(&format!("main_check.{run}")).await? {
                        Some(text) => serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .and_then(|v| v.get("branch").and_then(|b| b.as_str()).map(|b| b == branch))
                            .unwrap_or(false),
                        None => false,
                    },
                    None => false,
                };
                if !keep {
                    self.gate.delete_branch(&branch).await;
                }
                continue;
            }
            let Some(rest) = branch.strip_prefix("gate/") else { continue };
            let parts: Vec<&str> = rest.split('.').collect();
            if parts.len() != 4 {
                continue;
            }
            let (Some(task_id), Some(entry_id)) = (parts.first(), parts.get(1).and_then(|p| p.parse::<i64>().ok()))
            else {
                continue;
            };
            let task_id = *task_id;
            let Some(row) = self.gate.ctx.store.gate_row(entry_id).await? else { continue };
            // Sweep terminal entries of older runs too (their scheduler exited); only a branch
            // whose entry names the parsed task is considered, and never while an attempt (of
            // any run) still owns the exact branch.
            if row.task_id != task_id {
                continue;
            }
            let active = self.gate.ctx.store.gate_attempt_branch_active(&branch).await?;
            if !active {
                self.gate.delete_branch(&branch).await;
            }
        }
        Ok(())
    }

    pub(super) async fn log_metrics(&mut self, kill: bool) {
        let eligible = self.eligible_count();
        let room = self.worker_room();
        let cap = Self::effective_cap_for(self.parallelism, room, kill);
        let effective_batch = if self.pooled(kill) { self.batch_size } else { 1 };
        self.gate.metrics.set_limits(self.parallelism, eligible, self.batch_size, effective_batch);
        let clamped = self.parallelism > Self::effective_cap_for(self.parallelism, room, false);
        if clamped && !self.warned_worker_clamp {
            tracing::warn!(
                configured_parallelism = self.parallelism,
                eligible_workers = eligible,
                per_worker = self.per_worker(),
                effective_cap = cap,
                "gate parallelism clamped to what the eligible workers can check"
            );
            self.warned_worker_clamp = true;
        } else if !clamped {
            self.warned_worker_clamp = false;
        }
        let version = self.gate.metrics.version();
        let due = self.last_metrics_log.elapsed() >= self.metrics_every;
        if version == self.last_metrics_version && !due {
            return;
        }
        if due {
            self.last_metrics_log = Instant::now();
        }
        self.last_metrics_version = version;
        let run_id = self.gate.ctx.run_id;
        let active = self.gate.ctx.store.active_gate_attempts(run_id).await.unwrap_or_default();
        let open = self.gate.ctx.store.gate_open_entries(run_id).await.unwrap_or_default();
        let queued = open.iter().filter(|g| g.state == GateState::Queued).count();
        let checking = open.iter().filter(|g| g.state == GateState::Checking).count();
        let ready_to_land =
            active.iter().filter(|a| matches!(a.state, AttemptState::Ready | AttemptState::Landing)).count();
        self.gate.metrics.set_gauges(queued, checking, ready_to_land);
        // Occupancy table counts running attempts only; ready attempts are reported separately.
        let running: Vec<GateAttemptRow> =
            active.iter().filter(|a| a.state == AttemptState::Running).cloned().collect();
        let table = SlotTable::from_active(&running, cap);
        let snapshot = self.gate.metrics.snapshot(&table);
        tracing::info!(metrics = ?snapshot, "gate tick");
        if due && let Ok(stats) = attempt_stats(&self.gate.ctx.store, run_id).await {
            tracing::info!(stats = ?stats, "gate attempt stats");
        }
    }
}
