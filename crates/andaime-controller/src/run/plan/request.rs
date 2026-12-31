//! What a planner is asked for: the kinds of requests, their order, and how they are written down.

use crate::run::RunCtx;
use crate::run::control::control_priority;
use crate::run::flow::FlowLimits;
use andaime_agent::Priority;
use serde::{Deserialize, Serialize};

/// Prefix of a [`PlanRequest`] kept with its session (a plain string is an overseer's re-plan).
const PLAN_REQUEST_PREFIX: &str = "[andaime-plan]";
/// Store meta prefix holding the encoded plan request for one `(agent, session)`.
const PLAN_REQUEST_KEY_PREFIX: &str = "plan_request.";

/// What a plan request asks for; the tool enforces the kind's budget and `replaces` rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanKind {
    /// The first plan of an empty run.
    Initial,
    /// A re-plan the overseer asked for.
    OverseerReplan,
    /// Split one task into pieces: only `replaces == target` is allowed.
    Split { target: String },
    /// Repair/reissue one or more paused, stuck or sent-back tasks: `add_tasks` may replace
    /// targets from this list (and `amend_task` may amend them in place).
    Reissue { targets: Vec<String> },
    /// Unblock a cluster's lease-blocked work: `add_tasks` is refused.
    Unblock { cluster: String },
    /// Fill genuinely empty idle capacity with a bounded, mostly-`improve` batch.
    Fill { cluster: String },
}

impl PlanKind {
    /// Scheduling rank: Unblock and Fill come after everything else.
    #[must_use]
    pub fn rank(&self) -> u8 {
        match self {
            Self::Initial | Self::Split { .. } | Self::Reissue { .. } | Self::OverseerReplan => 0,
            Self::Unblock { .. } => 1,
            Self::Fill { .. } => 2,
        }
    }

    #[must_use]
    pub fn is_fill(&self) -> bool {
        matches!(self, Self::Fill { .. })
    }

    #[must_use]
    pub fn is_unblock(&self) -> bool {
        matches!(self, Self::Unblock { .. })
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Initial => "Initial",
            Self::OverseerReplan => "OverseerReplan",
            Self::Split { .. } => "Split",
            Self::Reissue { .. } => "Reissue",
            Self::Unblock { .. } => "Unblock",
            Self::Fill { .. } => "Fill",
        }
    }
}

/// A structured, budgeted request to the planner pool, sent to it as a [`PlanAsk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    pub kind: PlanKind,
    pub reason: String,
    pub cluster: Option<String>,
    /// Maximum tasks this session may add in total; 0 means no limit. Fill sets it.
    pub max_tasks: usize,
    /// Maximum `path`/`normal` tasks this Fill session may add; `usize::MAX` means no limit.
    pub max_non_improve: usize,
    /// Default priority for tasks that omit it (`improve` for Fill).
    pub default_priority: Option<String>,
    /// Expiry for queued Fill/Unblock requests, in milliseconds since the epoch.
    pub expires_at: Option<i64>,
    /// Requested planner turn ceiling (clamped by the run's `max_turns`).
    pub max_turns: Option<u32>,
    pub created_at: i64,
}

impl PlanRequest {
    /// An unrestricted request, as the overseer makes it.
    #[must_use]
    pub fn overseer(reason: impl Into<String>) -> Self {
        Self {
            kind: PlanKind::OverseerReplan,
            reason: reason.into(),
            cluster: None,
            max_tasks: 0,
            max_non_improve: usize::MAX,
            default_priority: None,
            expires_at: None,
            max_turns: None,
            created_at: 0,
        }
    }

    /// The first plan of an empty run.
    #[must_use]
    pub fn initial(reason: impl Into<String>) -> Self {
        Self { kind: PlanKind::Initial, ..Self::overseer(reason) }
    }

    /// A split request for one task.
    #[must_use]
    pub fn split(target: &str, reason: impl Into<String>) -> Self {
        Self { kind: PlanKind::Split { target: target.to_owned() }, ..Self::overseer(reason) }
    }

    /// A reissue/repair request for one or more paused/stuck/sent-back tasks.
    #[must_use]
    pub fn reissue<S: AsRef<str>>(targets: &[S], reason: impl Into<String>) -> Self {
        Self {
            kind: PlanKind::Reissue {
                targets: targets.iter().map(|t| t.as_ref().trim().to_owned()).filter(|t| !t.is_empty()).collect(),
            },
            ..Self::overseer(reason)
        }
    }

    /// A bounded Fill request from the feeder: mostly `improve`, no `replaces`, expires if queued.
    #[must_use]
    pub fn fill(
        cluster: &str,
        reason: impl Into<String>,
        max_tasks: usize,
        max_non_improve: usize,
        limits: &FlowLimits,
        now: i64,
    ) -> Self {
        Self {
            kind: PlanKind::Fill { cluster: cluster.to_owned() },
            reason: reason.into(),
            cluster: Some(cluster.to_owned()),
            max_tasks,
            max_non_improve,
            default_priority: Some("improve".to_owned()),
            expires_at: Some(now.saturating_add(limits.plan_fill_expires_ms)),
            max_turns: Some(limits.plan_max_turns),
            created_at: now,
        }
    }

    /// An Unblock request from the feeder: no task additions allowed.
    #[must_use]
    pub fn unblock(cluster: &str, reason: impl Into<String>, limits: &FlowLimits, now: i64) -> Self {
        Self {
            kind: PlanKind::Unblock { cluster: cluster.to_owned() },
            reason: reason.into(),
            cluster: Some(cluster.to_owned()),
            max_tasks: 0,
            max_non_improve: usize::MAX,
            default_priority: None,
            expires_at: Some(now.saturating_add(limits.plan_fill_expires_ms)),
            max_turns: Some(limits.plan_max_turns),
            created_at: now,
        }
    }

    /// Encodes the request for the row kept with its session.
    #[must_use]
    pub fn encode(&self) -> String {
        match serde_json::to_string(self) {
            Ok(body) => format!("{PLAN_REQUEST_PREFIX}{body}"),
            Err(_) => self.reason.clone(),
        }
    }

    /// Parses an encoded request; a plain string is an overseer re-plan.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        if let Some(body) = raw.strip_prefix(PLAN_REQUEST_PREFIX)
            && let Ok(req) = serde_json::from_str::<Self>(body)
        {
            return req;
        }
        Self::overseer(raw)
    }

    #[must_use]
    pub fn is_fill(&self) -> bool {
        self.kind.is_fill()
    }

    #[must_use]
    pub fn is_unblock(&self) -> bool {
        self.kind.is_unblock()
    }

    #[must_use]
    pub fn cluster_name(&self) -> Option<&str> {
        match &self.kind {
            PlanKind::Fill { cluster } | PlanKind::Unblock { cluster } => Some(cluster),
            _ => self.cluster.as_deref(),
        }
    }

    #[must_use]
    pub fn replace_target(&self) -> Option<&str> {
        match &self.kind {
            PlanKind::Split { target } => Some(target),
            _ => None,
        }
    }

    /// Every task a Split/Reissue request asks the planner to repair/replace; empty for other
    /// request kinds.
    #[must_use]
    pub fn replace_targets(&self) -> Vec<String> {
        match &self.kind {
            PlanKind::Split { target } => vec![target.clone()],
            PlanKind::Reissue { targets } => targets.clone(),
            _ => Vec::new(),
        }
    }

    /// Whether the request is a repair request (Split or Reissue) with target tasks.
    #[must_use]
    pub fn is_repair(&self) -> bool {
        matches!(self.kind, PlanKind::Split { .. } | PlanKind::Reissue { .. })
    }

    /// Whether this request may still be planned at `now`.
    #[must_use]
    pub fn is_expired(&self, now: i64) -> bool {
        (self.is_fill() || self.is_unblock()) && self.expires_at.is_some_and(|at| at < now)
    }

    /// The reason shown at the top of the packet, including the enforced budget. A reason longer
    /// than [`REASON_CHARS`] is cut there; the structured request that follows it stays whole.
    #[must_use]
    pub fn display_reason(&self) -> String {
        let reason = bounded_reason(self.reason.trim());
        match &self.kind {
            PlanKind::Fill { cluster } => format!(
                "{reason}\n\nStructured plan request: Fill for cluster `{cluster}`. Your request budget: add at \
                 most {} task(s) in this session and at most {} of them with priority `path` or `normal` (the rest \
                 default to `improve`). Do not use `replaces`.",
                self.max_tasks, self.max_non_improve
            ),
            PlanKind::Unblock { cluster } => format!(
                "{reason}\n\nStructured plan request: Unblock for cluster `{cluster}`. Do not call `add_tasks`: use \
                 `narrow_lease`, `release_lease` or `finish`.",
            ),
            PlanKind::Split { target } => format!(
                "{reason}\n\nStructured plan request: Split `{target}`. `add_tasks` may only be called with \
                 `replaces` = \"{target}\" (all pieces in one call); `amend_task` may also amend `{target}` in place.",
            ),
            PlanKind::Reissue { targets } => format!(
                "{reason}\n\nStructured plan request: Reissue/repair {}. Use `amend_task` to repair a task's packet in \
                 place (done_test/files/deps/description) or `add_tasks` with `replaces` naming only tasks from that \
                 list; do not replace any other task. Do not pause the task first: it is replaced only when the batch \
                 is accepted.{}",
                targets.join(", "),
                if targets.len() > 1 {
                    " Repair each on its own: one `add_tasks` call for each task replaced."
                } else {
                    ""
                }
            ),
            PlanKind::OverseerReplan if self.max_tasks > 0 => {
                format!("{reason}\n\nAdd at most {} task(s) for it in this session.", self.max_tasks)
            }
            PlanKind::Initial | PlanKind::OverseerReplan => reason,
        }
    }
}

/// The most characters of a request's reason that a packet shows; the structured request that
/// follows it always stays whole.
pub(super) const REASON_CHARS: usize = 4_000;
/// What stands where the rest of a longer reason was.
const REASON_LEFT_OUT: &str = "\n… (the rest of the request is left out)";

/// `reason` in at most [`REASON_CHARS`] characters, so a long request cannot grow the packet
/// past its budget.
fn bounded_reason(reason: &str) -> String {
    if reason.chars().count() <= REASON_CHARS {
        return reason.to_owned();
    }
    let mut out: String = reason.chars().take(REASON_CHARS).collect();
    out.push_str(REASON_LEFT_OUT);
    out
}

/// The planner's turn priority: audits/overseer keep Control while healthy; Fill/Unblock
/// planners yield to them at Improve (which ages up in the scheduler), and capped masters fall
/// behind the workers as before.
#[must_use]
pub(crate) fn planner_priority(models: &dyn crate::run::Models, kind: &PlanKind) -> Priority {
    if models.masters_moved() || kind.is_fill() || kind.is_unblock() {
        Priority::Improve
    } else {
        control_priority(models)
    }
}

pub(super) fn request_key(agent: &str, session: u32) -> String {
    format!("{PLAN_REQUEST_KEY_PREFIX}{agent}.{session}")
}

pub(super) async fn stored_request(ctx: &RunCtx, agent: &str, session: u32) -> Option<PlanRequest> {
    match ctx.store.meta(&request_key(agent, session)).await {
        Ok(Some(raw)) => Some(PlanRequest::parse(&raw)),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(%agent, session, error = %e, "could not read the plan request of a session");
            None
        }
    }
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
