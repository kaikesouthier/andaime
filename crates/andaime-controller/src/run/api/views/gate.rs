//! The merge gate on the Tasks page: its line and what it checked last, one column for each check.

use crate::run::RunCtx;
use andaime_store::GateState;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Pass,
    Fail,
    Running,
    Waiting,
    Skipped,
    Queued,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateRow {
    pub task: String,
    pub title: String,
    /// One per column.
    pub checks: Vec<CheckState>,
    pub result: GateState,
    /// When it was merged, sent back or started.
    pub at: Option<i64>,
    /// Its place in line while queued, from 1.
    pub position: Option<u32>,
    /// Why it was sent back.
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GateView {
    /// The configured checks, then `Audit lens`.
    pub columns: Vec<String>,
    /// Newest first.
    pub rows: Vec<GateRow>,
    pub merged_today: u32,
    pub sent_back_today: u32,
}

fn check_state(text: &str) -> CheckState {
    match text {
        "pass" | "passed" | "ok" | "approve" | "approved" => CheckState::Pass,
        "fail" | "failed" | "error" | "send_back" => CheckState::Fail,
        "running" | "checking" => CheckState::Running,
        "skipped" | "skip" => CheckState::Skipped,
        "queued" => CheckState::Queued,
        _ => CheckState::Waiting,
    }
}

pub(super) fn gate_row(
    g: &andaime_store::GateRow,
    columns: &[String],
    titles: &HashMap<&str, &str>,
    line: &[andaime_store::GateRow],
) -> GateRow {
    let missing = match g.state {
        GateState::Queued => CheckState::Queued,
        GateState::Checking => CheckState::Waiting,
        GateState::Merged | GateState::SentBack => CheckState::Skipped,
    };
    let checks = columns
        .iter()
        .map(|col| g.checks.iter().find(|c| &c.name == col).map_or(missing, |c| check_state(&c.state)))
        .collect();
    let position = (g.state == GateState::Queued)
        .then(|| line.iter().filter(|q| q.state == GateState::Queued).position(|q| q.id == g.id))
        .flatten()
        .map(|i| u32::try_from(i + 1).unwrap_or(u32::MAX));
    GateRow {
        task: g.task_id.clone(),
        title: titles.get(g.task_id.as_str()).map_or_else(String::new, |t| (*t).to_owned()),
        checks,
        result: g.state,
        at: match g.state {
            GateState::Queued => None,
            GateState::Checking => g.started_at,
            GateState::Merged | GateState::SentBack => g.done_at,
        },
        position,
        reason: g.reason.clone(),
    }
}

pub(super) fn gate_columns(ctx: &RunCtx) -> Vec<String> {
    ctx.settings.checks.iter().map(|c| c.name.clone()).chain(std::iter::once("Audit lens".to_owned())).collect()
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
