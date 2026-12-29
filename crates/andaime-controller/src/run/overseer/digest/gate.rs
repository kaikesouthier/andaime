//! The merge gate in the digest: who waits there, and how well its checks go.

use super::MAX_LISTED;
use crate::run::RunCtx;
use andaime_store::{GateRow, GateState, PreflightState, StoreError, TaskRow};
use std::fmt::Write as _;

/// Most gate rows read for the gate queue metrics.
const GATE_ROWS: u32 = 200;

/// Queue depth and waiting time of the merge gate, for the unblocker hints.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GateQueue {
    pub(super) queued: usize,
    pub(super) checking: usize,
    pub(super) oldest_wait_ms: u64,
    pub(super) oldest_task: Option<String>,
    pub(super) max_rounds: u32,
}

impl GateQueue {
    fn of(waiting: &[&GateRow], progress: &[Option<u32>], now: i64) -> Self {
        let mut queue = Self {
            queued: waiting.iter().filter(|g| g.state == GateState::Queued).count(),
            checking: waiting.iter().filter(|g| g.state == GateState::Checking).count(),
            ..Self::default()
        };
        let oldest = waiting.iter().enumerate().min_by_key(|(i, g)| (g.entered_at, g.task_id.as_str(), *i));
        if let Some((_, g)) = oldest {
            queue.oldest_task = Some(g.task_id.clone());
            queue.oldest_wait_ms = u64::try_from(now.saturating_sub(g.entered_at).max(0)).unwrap_or(0);
        }
        for round in progress.iter().flatten() {
            queue.max_rounds = queue.max_rounds.max(*round);
        }
        queue
    }

    pub(super) fn waiting(&self) -> usize {
        self.queued + self.checking
    }
}

/// The gate's latest rows.
pub(super) struct Gate {
    rows: Vec<GateRow>,
    pub(super) queue: GateQueue,
}

fn waiting(rows: &[GateRow]) -> Vec<&GateRow> {
    rows.iter().filter(|g| matches!(g.state, GateState::Queued | GateState::Checking)).collect()
}

impl Gate {
    pub(super) async fn of(ctx: &RunCtx, now: i64) -> Result<Self, StoreError> {
        let rows = ctx.store.gate_rows(ctx.run_id, GATE_ROWS).await?;
        let waiting = waiting(&rows);
        let mut rounds = Vec::with_capacity(waiting.len());
        for g in &waiting {
            let round = match ctx.store.latest_gate_attempt(g.id).await? {
                Some(attempt) => Some(attempt.attempt_no.saturating_add(1)),
                None => ctx.store.gate_progress(g.id).await?.map(|p| p.round),
            };
            rounds.push(round);
        }
        let queue = GateQueue::of(&waiting, &rounds, now);
        Ok(Self { rows, queue })
    }

    pub(super) fn section(&self, tasks: &[TaskRow]) -> String {
        let waiting = waiting(&self.rows);
        let mut d = "\n## Merge gate\n\n".to_owned();
        if waiting.is_empty() {
            d.push_str("Empty.\n");
        }
        for g in waiting.iter().rev().take(MAX_LISTED) {
            let _ = writeln!(d, "- {} [{}]", g.task_id, g.state);
        }
        if waiting.len() > MAX_LISTED {
            let _ = writeln!(d, "- ... and {} more waiting entries", waiting.len() - MAX_LISTED);
        }
        d + &self.saved(tasks)
    }

    /// What the gate's cache and the checks at `finish` spared or found early; empty when nothing.
    fn saved(&self, tasks: &[TaskRow]) -> String {
        let cached = self.rows.iter().flat_map(|g| g.checks.iter()).filter(|c| c.cached).count();
        let total: usize = self.rows.iter().map(|g| g.checks.len()).sum();
        let found = |state: PreflightState| {
            let open = tasks.iter().filter(|t| t.state.is_open());
            open.filter(|t| t.data.preflight.as_ref().is_some_and(|p| p.state == state)).count()
        };
        let (passed, failed) = (found(PreflightState::Passed), found(PreflightState::Failed));
        let unknown = found(PreflightState::Unknown);
        if cached == 0 && passed + failed + unknown == 0 {
            return String::new();
        }
        format!(
            "- Gate cache: {cached} cached passes of {total} checks; preflight: {passed} passed, {failed} failed, \
             {unknown} unknown.\n"
        )
    }
}
