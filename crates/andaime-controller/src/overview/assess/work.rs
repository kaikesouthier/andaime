//! What is wrong with the work itself: it stands still, piles up, or fails on the workers.

use super::GateNow;
use crate::overview::MINUTE_MS;
use crate::overview::inputs::HealthInputs;
use crate::overview::issue::{HealthIssue, IssueSeverity, Remediation, health_issue, how_long_ms};
use crate::overview::thresholds::{
    GATE_RATE_WINDOW_MS, NO_PROGRESS_MS, PLANNER_FEED_ASKS, WORKER_ERROR_SHARE_PCT, WORKER_ERROR_STORM,
};

/// No task moves, or the planner adds work that cannot go through.
pub(super) fn progress_issues(inputs: &HealthInputs, now: &GateNow, issues: &mut Vec<HealthIssue>) {
    let gate = inputs.gate;
    let &GateNow { open_gate, ref rates, .. } = now;
    if inputs.work.open_tasks > 0
        && inputs.work.running == 0
        && open_gate == 0
        && gate.active_attempts == 0
        && gate.merges_30m == 0
        && inputs.last_task_change_ms >= NO_PROGRESS_MS
    {
        issues.push(health_issue(
            "no_progress",
            IssueSeverity::Warn,
            "gate",
            "no running work, no gate activity and no task change",
            "The run has made no progress",
            format!(
                "{} open tasks ({} ready, {} waiting, {} paused, {} sent back) and no active gate attempt; no \
                 merge landed and no task changed for {}.",
                inputs.work.open_tasks,
                inputs.work.ready,
                inputs.work.waiting,
                inputs.work.paused,
                inputs.work.sent_back,
                how_long_ms(inputs.last_task_change_ms)
            ),
            inputs.now.checked_sub(inputs.last_task_change_ms),
            vec![
                format!("open_tasks={}", inputs.work.open_tasks),
                format!("running={}", inputs.work.running),
                format!("merges_30m={}", gate.merges_30m),
                format!("last_task_change_ms={}", inputs.last_task_change_ms),
            ],
            Some(("Open tasks", "/tasks")),
            Some(Remediation::owner(
                "run_no_progress",
                "open the run: resume paused tasks or agents, or add a repair task; check the overseer's last \
                 review.",
            )),
        ));
    }
    let saturated = inputs.gate_full || gate.queued > 0;
    if inputs.feeder_asks_15m >= PLANNER_FEED_ASKS && saturated && gate.merges_15m == 0 {
        issues.push(health_issue(
            "planner_inflation",
            IssueSeverity::Warn,
            "planner",
            "the planner adds work while the gate is saturated",
            "The planner is adding work to a saturated gate",
            format!(
                "The feeder asked for more build work {} times in the last {} minutes while {open_gate} gate entries \
                 wait and nothing merged ({rates}).",
                inputs.feeder_asks_15m,
                GATE_RATE_WINDOW_MS / MINUTE_MS
            ),
            None,
            vec![
                format!("feeder_asks_15m={}", inputs.feeder_asks_15m),
                format!("gate_open={open_gate}"),
                format!("merges_15m={}", gate.merges_15m),
            ],
            Some(("Open tasks", "/tasks")),
            Some(Remediation::both(
                "feeder_backoff",
                "flow limits back off the feeder and gate WIP admission refuses new build work over the cap.",
                "let the gate drain or raise gate capacity before asking for new scope.",
            )),
        ));
    }
}

/// The workers' tool calls fail, or a disk is nearly full.
pub(super) fn worker_issues(inputs: &HealthInputs, issues: &mut Vec<HealthIssue>) {
    let failed_share = u64::from(inputs.exec_failures_15m) * 100;
    if inputs.exec_failures_15m >= WORKER_ERROR_STORM
        && failed_share >= u64::from(inputs.execs_15m) * u64::from(WORKER_ERROR_SHARE_PCT)
    {
        issues.push(health_issue(
            "worker_error_storm",
            IssueSeverity::Warn,
            "workers",
            "failed tool calls across workers",
            "Tool calls are failing across the run",
            format!(
                "{} of {} tool calls failed in the last {} minutes.",
                inputs.exec_failures_15m,
                inputs.execs_15m.max(inputs.exec_failures_15m),
                GATE_RATE_WINDOW_MS / MINUTE_MS
            ),
            None,
            vec![format!("exec_failures_15m={}", inputs.exec_failures_15m), format!("execs_15m={}", inputs.execs_15m)],
            Some(("Open fleet", "/fleet")),
            Some(Remediation::owner(
                "fleet_worker_doctor",
                "open Fleet, inspect the worker's doctor report and check its checkouts and toolchains.",
            )),
        ));
    }
    if !inputs.workers.short_of_disk.is_empty() {
        issues.push(health_issue(
            "worker_disk_low",
            IssueSeverity::Warn,
            "workers",
            "a worker's disk is nearly full",
            "A worker is running out of disk space",
            format!("{}. New work goes to the others.", inputs.workers.short_of_disk.join(", ")),
            None,
            Vec::new(),
            Some(("Open fleet", "/fleet")),
            Some(Remediation::both(
                "worker_disk_low",
                "the folders of finished tasks are cleared away sooner.",
                "if it stays full, give the machine a larger disk or look for what else fills it.",
            )),
        ));
    }
}
