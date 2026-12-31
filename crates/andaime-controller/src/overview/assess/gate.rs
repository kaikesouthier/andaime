//! What is wrong with the merge gate: nobody can run it, nothing goes through it, or it turns too much away.

mod turned_away;

use super::GateNow;
use crate::overview::inputs::{HealthInputs, Standstill};
use crate::overview::issue::{HealthIssue, IssueSeverity, Remediation, health_issue, how_long_ms};
use crate::overview::thresholds::{
    GATE_BACKLOG_FLOOR, GATE_BACKLOG_PER_SLOT, GATE_BACKLOG_WAIT_MS, GATE_NO_WORKER_AFTER_MS,
    GATE_NO_WORKER_BAD_WAIT_MS, GATE_SLOW_CHECK_MS, GATE_STANDSTILL_BAD_MS, GATE_STARVED_AFTER_MS,
    GATE_STARVED_BAD_WAIT_MS, GATE_STUCK_CHECK_MS,
};

/// What is wrong with the merge gate, as `now` says it stands.
pub(super) fn gate_issues(inputs: &HealthInputs, now: &GateNow, issues: &mut Vec<HealthIssue>) {
    let gate = Judged { inputs, now, evidence: evidence(inputs, now) };
    let found = [
        gate.at_rest(),
        gate.stuck_checking(),
        inputs.standstill.as_ref().map(|still| standstill(still, inputs.now)),
        gate.backlog(),
        gate.task_loop(),
        gate.send_back_storm(),
        gate.supersede_storm(),
    ];
    issues.extend(found.into_iter().flatten());
}

/// The gate as it stands, and what is shown for it.
struct Judged<'a> {
    inputs: &'a HealthInputs,
    now: &'a GateNow,
    evidence: Vec<String>,
}

fn evidence(inputs: &HealthInputs, now: &GateNow) -> Vec<String> {
    let gate = inputs.gate;
    let &GateNow { cap_configured, cap, .. } = now;
    vec![
        format!("queued={}", gate.queued),
        format!("checking={}", gate.checking),
        format!("active_attempts={}", gate.active_attempts),
        format!("cap={cap_configured}"),
        format!("cap_configured={cap_configured}"),
        format!("cap_effective={cap}"),
        format!("oldest_wait_ms={}", gate.oldest_wait_ms),
        format!("eligible_workers={}", inputs.workers.eligible),
        format!("slots_free={}", inputs.workers.slots_free),
        format!("merged_today={}", gate.merged_today),
        format!("sent_back_today={}", gate.sent_back_today),
        format!("merges_15m={}", gate.merges_15m),
        format!("send_backs_15m={}", gate.send_backs_15m),
        format!("holds_15m={}", gate.holds_15m),
        format!("supersedes_15m={}", gate.supersedes_15m),
        format!("batch={}", gate.batch),
    ]
}

fn bad_if(bad: bool) -> IssueSeverity {
    if bad { IssueSeverity::Bad } else { IssueSeverity::Warn }
}

impl Judged<'_> {
    /// Work waits, and the gate does none of it.
    fn at_rest(&self) -> Option<HealthIssue> {
        if self.now.open_gate == 0 || self.inputs.gate.active_attempts > 0 {
            None
        } else if self.inputs.workers.eligible == 0 {
            self.no_worker()
        } else {
            self.starved()
        }
    }

    fn no_worker(&self) -> Option<HealthIssue> {
        let gate = self.inputs.gate;
        let GateNow { open_gate, oldest, rates, .. } = self.now;
        if gate.oldest_wait_ms < GATE_NO_WORKER_AFTER_MS {
            return None;
        }
        Some(health_issue(
            "gate_no_worker",
            bad_if(gate.oldest_wait_ms >= GATE_NO_WORKER_BAD_WAIT_MS),
            "workers",
            "no eligible worker can run the merge gate",
            "No worker can run the merge gate",
            format!(
                "{open_gate} gate entries wait ({} queued, {} checking; oldest {oldest}) and no eligible \
                 worker is online ({rates}).",
                gate.queued, gate.checking
            ),
            self.inputs.gate_oldest_at,
            self.evidence.clone(),
            Some(("Open fleet", "/fleet")),
            Some(Remediation::owner(
                "fleet_add_gate_worker",
                "Open Fleet and enroll or undrain a gate-capable worker, or free room on the disk of a worker that is full.",
            )),
        ))
    }

    fn starved(&self) -> Option<HealthIssue> {
        let (gate, workers) = (self.inputs.gate, &self.inputs.workers);
        let GateNow { open_gate, cap, oldest, rates, .. } = self.now;
        if gate.oldest_wait_ms < GATE_STARVED_AFTER_MS {
            return None;
        }
        Some(health_issue(
            "gate_starved",
            bad_if(gate.oldest_wait_ms >= GATE_STARVED_BAD_WAIT_MS || gate.queued > *cap),
            "gate",
            "open gate entries with no active attempt",
            "The merge gate is stalled",
            format!(
                "{open_gate} gate entries wait ({} queued, {} checking) with 0 of {cap} attempts active; {} eligible \
                 worker(s) with {} slots free; oldest wait {oldest} ({rates}).",
                gate.queued, gate.checking, workers.eligible, workers.slots_free
            ),
            self.inputs.gate_oldest_at,
            self.evidence.clone(),
            Some(("Open tasks", "/tasks")),
            Some(Remediation::both(
                "gate_release_attempts",
                "the gate tries again to claim what waits, and lands what is ready, at each look.",
                "check a gate-capable worker is online and undrained on Fleet; if the queue stays stuck, \
                 restart the controller.",
            )),
        ))
    }

    fn stuck_checking(&self) -> Option<HealthIssue> {
        let (task, wait) = self.inputs.stuck_checking.as_ref().filter(|(_, wait)| *wait >= GATE_STUCK_CHECK_MS)?;
        Some(health_issue(
            "gate_stuck_checking",
            IssueSeverity::Warn,
            "gate",
            "gate entry checking with no active attempt",
            format!("Gate entry {task} is stuck checking"),
            format!("{task} has been checking for {} with no active attempt.", how_long_ms(*wait)),
            self.inputs.now.checked_sub(*wait),
            vec![
                format!("task={task}"),
                format!("wait_ms={wait}"),
                format!("active_attempts={}", self.inputs.gate.active_attempts),
            ],
            Some(("Open tasks", "/tasks")),
            Some(Remediation::owner(
                "gate_cancel_stale_attempt",
                "Open the task and its gate attempt; cancel the stale attempt so the task re-enters the queue.",
            )),
        ))
    }

    fn backlog(&self) -> Option<HealthIssue> {
        let gate = self.inputs.gate;
        let GateNow { open_gate, cap, oldest, rates, .. } = self.now;
        let backlog_limit = GATE_BACKLOG_FLOOR.max(GATE_BACKLOG_PER_SLOT.saturating_mul(*cap));
        // With nothing in line, what is there is being checked: that is slow at worst, no backlog.
        let most = if gate.queued > 0 { GATE_BACKLOG_WAIT_MS } else { GATE_SLOW_CHECK_MS };
        if *open_gate == 0 || (gate.queued <= backlog_limit && gate.oldest_wait_ms < most) {
            return None;
        }
        Some(health_issue(
            "gate_backlog",
            IssueSeverity::Warn,
            "gate",
            "gate queue exceeds effective capacity",
            if gate.queued > 0 { "The merge gate has a backlog" } else { "The merge gate is slow" },
            format!(
                "{open_gate} gate entries wait ({} queued, {} checking; {} of {cap} attempts active; oldest \
                 {oldest}); {rates}.",
                gate.queued, gate.checking, gate.active_attempts
            ),
            self.inputs.gate_oldest_at,
            self.evidence.clone(),
            Some(("Open tasks", "/tasks")),
            Some(Remediation::both(
                "increase_gate_capacity",
                "everything that passed lands together after one more run of the checks, and no new build \
                 work starts over the gate's cap.",
                self.more_capacity(),
            )),
        ))
    }

    /// How the owner lets the gate check more at once.
    fn more_capacity(&self) -> String {
        let &GateNow { cap_configured, cap, .. } = self.now;
        let (eligible, each) = (self.inputs.workers.eligible, self.inputs.gate.per_worker.max(1));
        // Past what the workers can check at once, more parallelism does nothing.
        if cap_configured < eligible.saturating_mul(each) {
            format!(
                "raise gate_parallelism (now {cap_configured}; {eligible} workers check {each} each at once), or add a \
                 gate-capable worker."
            )
        } else {
            format!(
                "add or undrain a gate-capable worker, or raise gate_per_worker if workers have cores to \
                 spare: more gate parallelism alone changes nothing (configured {cap_configured}, \
                 effective {cap})."
            )
        }
    }
}

fn standstill(still: &Standstill, now: i64) -> HealthIssue {
    health_issue(
        "gate_standstill",
        bad_if(still.ms >= GATE_STANDSTILL_BAD_MS),
        "gate",
        "all groups of changes fail",
        "Nothing lands any more",
        format!(
            "Nothing has landed for {}: {} groups of changes were checked since, and all failed, {}.",
            how_long_ms(still.ms),
            still.groups,
            still.named()
        ),
        now.checked_sub(still.ms),
        vec![format!("standstill_ms={}", still.ms), format!("failed_groups={}", still.groups)],
        Some(("Open tasks", "/tasks")),
        Some(Remediation::both(
            "gate_mend_what_all_fail_on",
            "a test that fails with everybody's work gets a task that repairs it, and is excused until then.",
            "a test that most groups fail on is hardly the fault of each change. See to it that one task repairs \
             it, before everything else: add one if none is open, or raise its priority. Do not send the \
             changes back for it.",
        )),
    )
}
