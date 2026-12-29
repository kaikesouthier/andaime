//! What the merge gate turns away: one task over and over, or many of them.

use super::Judged;
use crate::overview::MINUTE_MS;
use crate::overview::issue::{HealthIssue, IssueSeverity, Remediation, health_issue};
use crate::overview::thresholds::{GATE_RATE_WINDOW_MS, GATE_SEND_BACK_STORM, GATE_SUPERSEDE_STORM, GATE_TASK_LOOP};

/// How far back the rates look.
const MINUTES: i64 = GATE_RATE_WINDOW_MS / MINUTE_MS;

impl Judged<'_> {
    pub(super) fn task_loop(&self) -> Option<HealthIssue> {
        let (task, n) = self.inputs.task_loop.as_ref().filter(|(_, n)| *n >= GATE_TASK_LOOP)?;
        let rates = &self.now.rates;
        Some(health_issue(
            "gate_task_loop",
            IssueSeverity::Warn,
            "gate",
            "task repeatedly sent back, held or superseded",
            format!("Task {task} is looping through the gate"),
            format!("{task} was sent back, held or superseded {n} times in the last {MINUTES} minutes ({rates})."),
            None,
            vec![format!("task={task}"), format!("loops={n}")],
            Some(("Open tasks", "/tasks")),
            Some(Remediation::owner(
                "gate_inspect_task_loop",
                "open the task's history, fix its packet or contract, and reissue it once the cause is clear.",
            )),
        ))
    }

    pub(super) fn send_back_storm(&self) -> Option<HealthIssue> {
        let (gate, rates) = (self.inputs.gate, &self.now.rates);
        if gate.send_backs_15m.saturating_add(gate.holds_15m) < GATE_SEND_BACK_STORM {
            return None;
        }
        Some(health_issue(
            "gate_sendback_storm",
            IssueSeverity::Warn,
            "gate",
            "many gate send-backs and holds in the window",
            "Gate send-backs are storming",
            format!(
                "{} send-backs and {} holds in the last {MINUTES} minutes ({rates}).",
                gate.send_backs_15m, gate.holds_15m
            ),
            None,
            self.evidence.clone(),
            Some(("Open tasks", "/tasks")),
            Some(Remediation::both(
                "gate_review_sendbacks",
                "the overseer reviews the gate send-backs on its next pass.",
                "open Tasks, group the send-backs by cause and repair the packet or baseline before reissuing.",
            )),
        ))
    }

    pub(super) fn supersede_storm(&self) -> Option<HealthIssue> {
        let (gate, rates) = (self.inputs.gate, &self.now.rates);
        if gate.supersedes_15m < GATE_SUPERSEDE_STORM || gate.supersedes_15m <= gate.merges_15m {
            return None;
        }
        let (cause, remediation) = superseded(gate.batch > 1);
        Some(health_issue(
            "gate_supersede_storm",
            IssueSeverity::Warn,
            "gate",
            cause,
            "Gate attempts are being superseded repeatedly",
            format!("{} gate attempts were superseded in the last {MINUTES} minutes ({rates}).", gate.supersedes_15m),
            None,
            self.evidence.clone(),
            Some(("Open tasks", "/tasks")),
            Some(remediation),
        ))
    }
}

/// Why attempts are superseded, and what helps, where they land together (`batching`) or one by one.
fn superseded(batching: bool) -> (&'static str, Remediation) {
    if batching {
        // A landing costs no other attempt its checks here, so something else does.
        let remediation = Remediation::both(
            "gate_superseded_causes",
            "each of them starts again by itself.",
            "open the tasks in the gate for the reason: a worker that goes away, branches that move after \
             finish, or commits on main that are not from this run.",
        );
        ("attempts end before they get a verdict", remediation)
    } else {
        let remediation = Remediation::owner(
            "gate_batch_on_base",
            "set gate_batch_size above 1: then what passed stays passed when another task lands first.",
        );
        ("main moved while attempts waited on an old base", remediation)
    }
}
