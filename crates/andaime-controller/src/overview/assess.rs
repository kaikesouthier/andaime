//! The judgement: from the numbers of a run to the list of what is wrong with it.

mod agents;
mod gate;
mod provider;
mod work;

use super::inputs::HealthInputs;
use super::issue::{HealthIssue, HealthOverall, IssueSeverity, RunHealth, how_long_ms};
use agents::{idle_issues, state_issues};
use gate::gate_issues;
use provider::{answer_issues, limit_issues, queue_issues};
use work::{progress_issues, worker_issues};

/// How the merge gate stands, in the words several judgements use.
struct GateNow {
    /// The entries that wait or are checked.
    open_gate: u32,
    cap_configured: u32,
    /// The attempts it can run at once now.
    cap: u32,
    /// How long the oldest entry waits.
    oldest: String,
    /// What it landed and turned away lately.
    rates: String,
}

impl GateNow {
    fn of(inputs: &HealthInputs) -> Self {
        let gate = inputs.gate;
        let open_gate = gate.queued.saturating_add(gate.checking);
        let cap_configured = gate.cap.max(1);
        let cap = gate.effective_cap().max(1);
        let oldest = how_long_ms(gate.oldest_wait_ms);
        let rates = format!(
            "merges 15m {}, send-backs 15m {}, holds 15m {}, supersedes 15m {}; today {} merged, {} sent back",
            gate.merges_15m,
            gate.send_backs_15m,
            gate.holds_15m,
            gate.supersedes_15m,
            gate.merged_today,
            gate.sent_back_today
        );
        Self { open_gate, cap_configured, cap, oldest, rates }
    }
}

/// Derives the run health from durable facts and injected thresholds. Pure: the clock and all
/// counts come in through [`HealthInputs`].
#[must_use]
pub fn assess(inputs: &HealthInputs) -> RunHealth {
    let mut issues: Vec<HealthIssue> = Vec::new();
    if !inputs.paused && !inputs.done {
        let now = GateNow::of(inputs);
        gate_issues(inputs, &now, &mut issues);
        idle_issues(inputs, &now, &mut issues);
        state_issues(inputs, &mut issues);
        progress_issues(inputs, &now, &mut issues);
        worker_issues(inputs, &mut issues);
        answer_issues(inputs, &mut issues);
    }
    limit_issues(inputs, &mut issues);
    queue_issues(inputs, &mut issues);
    issues.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| a.id.cmp(&b.id)));
    let overall = issues.first().map_or(HealthOverall::Ok, |i| match i.severity {
        IssueSeverity::Constrained => HealthOverall::Constrained,
        IssueSeverity::Warn => HealthOverall::Warn,
        IssueSeverity::Bad => HealthOverall::Bad,
    });
    let mut gate = inputs.gate;
    gate.stalled = issues.iter().any(|i| matches!(i.id.as_str(), "gate_starved" | "gate_no_worker"));
    RunHealth { overall, issues, gate, agents: inputs.agents, work: inputs.work }
}

#[cfg(test)]
#[path = "assess_tests.rs"]
mod tests;
