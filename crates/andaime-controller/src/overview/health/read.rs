//! What is read of a run for its health, beside the rows that a caller has.

use super::RunRows;
use super::gate::GATE_RATES_LOOK_BACK_MS;
use crate::overview::DAY_MS;
use crate::overview::inputs::Standstill;
use crate::overview::thresholds::{GATE_RATE_WINDOW_MS, GATE_STANDSTILL_LOOK_BACK_MS};
use crate::run::prove::{ahead, has_outcomes};
use crate::run::seats::{self, Seats};
use andaime_store::{BadTurnCount, EndedAttempt, GateAttemptRow, GateRow, Level, Store, StoreError};
use futures::try_join;
use std::collections::HashSet;

/// The counts of events, calls and turns are those of the last [`GATE_RATE_WINDOW_MS`].
pub(super) struct Read {
    /// Outcomes steer the run.
    pub(super) steered: bool,
    /// The gate's open entries, without those that are not its to check yet.
    pub(super) gate_open: Vec<GateRow>,
    pub(super) active_attempts: Vec<GateAttemptRow>,
    /// The attempts that ended lately.
    pub(super) ended: Vec<EndedAttempt>,
    /// What the gate merged and sent back today.
    pub(super) today: (u32, u32),
    pub(super) standstill: Option<Standstill>,
    pub(super) exec_failures: Vec<(Level, u32)>,
    pub(super) execs: u32,
    turns: Vec<BadTurnCount>,
    pub(super) feeder_asks: u32,
    /// The agents that wait for a call that runs.
    pub(super) askers: HashSet<String>,
    /// Too many agents are free for too long, and since when.
    pub(super) idle: Option<(Seats, i64)>,
}

/// Turns in which an agent did nothing of use.
#[derive(Default)]
pub(super) struct BadTurns {
    pub(super) all: u32,
    pub(super) lazy: u32,
    pub(super) truncated: u32,
}

impl Read {
    pub(super) async fn of(store: &Store, rows: RunRows<'_>, now: i64) -> Result<Self, StoreError> {
        let RunRows { run_id, run, open_tasks: tasks, agents } = rows;
        let steered = async {
            match run {
                Some(r) => has_outcomes(store, &r.project).await,
                None => Ok(false),
            }
        };
        let midnight = now - now.rem_euclid(DAY_MS);
        let (steered, mut gate_open, active_attempts, ended, today) = try_join!(
            steered,
            store.gate_open_entries(run_id),
            store.active_gate_attempts(run_id),
            store.attempts_ended_since(run_id, now - GATE_RATES_LOOK_BACK_MS),
            store.gate_counts(run_id, midnight),
        )?;
        let (landed, failed) = store.failed_since_landing(run_id, now - GATE_STANDSTILL_LOOK_BACK_MS).await?;
        let cutoff = now - GATE_RATE_WINDOW_MS;
        let (exec_failures, execs, turns, feeder_asks) = try_join!(
            store.event_counts("exec", cutoff),
            store.exec_count(cutoff),
            store.run_bad_turn_counts(run_id, cutoff),
            store.notable_events_titled("plan", cutoff, crate::run::feed::ASKED_FOR_BUILDS),
        )?;
        // What waits for the piece it builds on is not the gate's to check yet.
        gate_open.retain(|g| !tasks.iter().any(|t| t.id == g.task_id && ahead::waits(t, tasks)));
        let standstill = Standstill::of(landed, &failed, now);
        let askers = store.askers_of_open_execs().await?;
        let idle = if rows.paused() || rows.done() { None } else { seats::fault(store, run_id, agents, now).await? };
        Ok(Self {
            steered,
            gate_open,
            active_attempts,
            ended,
            today,
            standstill,
            exec_failures,
            execs,
            turns,
            feeder_asks,
            askers,
            idle,
        })
    }

    pub(super) fn bad_turns(&self) -> BadTurns {
        let mut bad = BadTurns::default();
        for c in &self.turns {
            bad.all = bad.all.saturating_add(c.n);
            match c.kind.as_str() {
                "lazy" => bad.lazy = bad.lazy.saturating_add(c.n),
                "truncated" => bad.truncated = bad.truncated.saturating_add(c.n),
                _ => {}
            }
        }
        bad
    }
}
