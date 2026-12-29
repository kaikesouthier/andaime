//! What the controller answers when it is asked for the status.

use crate::status::plain;
use serde::Deserialize;
use std::collections::BTreeMap;

/// `GET /api/status`.
#[derive(Deserialize)]
pub(super) struct StatusView {
    pub(super) project: String,
    pub(super) configured: bool,
    pub(super) run: Option<RunView>,
    #[serde(default)]
    pub(super) tasks: BTreeMap<String, u32>,
    #[serde(default)]
    pub(super) agents: BTreeMap<String, u32>,
    #[serde(default)]
    pub(super) gate: Vec<GateLineView>,
    /// Absent from older controllers.
    #[serde(default)]
    pub(super) health: HealthView,
    #[serde(default)]
    pub(super) spend: Vec<SpendView>,
    /// Left out by a controller with no usage today, or one from before roles were counted.
    #[serde(default)]
    pub(super) usage_by_role: Vec<RoleUsageView>,
}

/// The derived run health as `/api/status` sends it.
#[derive(Deserialize, Default)]
pub(super) struct HealthView {
    /// `ok`, `constrained`, `warn` or `bad`; empty from an older controller.
    #[serde(default)]
    pub(super) overall: String,
    #[serde(default)]
    pub(super) issues: Vec<HealthIssueView>,
    #[serde(default)]
    pub(super) gate: GateStatsView,
    #[serde(default)]
    pub(super) agents: AgentStatsView,
    #[serde(default)]
    pub(super) work: WorkStatsView,
}

#[derive(Deserialize, Default)]
pub(super) struct HealthIssueView {
    #[serde(default)]
    pub(super) severity: String,
    #[serde(default)]
    pub(super) title: String,
    #[serde(default)]
    pub(super) detail: String,
    /// The root cause in one phrase; absent from older controllers.
    #[serde(default)]
    pub(super) cause: String,
    /// The safe automatic and/or owner-confirmed remediation; absent from older controllers.
    #[serde(default)]
    pub(super) remediation: Option<RemediationView>,
}

#[derive(Deserialize)]
pub(super) struct RemediationView {
    #[serde(default)]
    id: String,
    #[serde(default)]
    automatic: Option<String>,
    #[serde(default)]
    owner: Option<String>,
}

impl RemediationView {
    /// A one-line label that keeps automatic and owner-confirmed actions apart.
    pub(super) fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(auto) = &self.automatic {
            parts.push(format!("automatic: {}", plain(auto)));
        }
        if let Some(owner) = &self.owner {
            parts.push(format!("owner: {}", plain(owner)));
        }
        if parts.is_empty() {
            return None;
        }
        let id = plain(&self.id);
        Some(if id.is_empty() { parts.join("; ") } else { format!("[{id}] {}", parts.join("; ")) })
    }
}

#[derive(Deserialize, Default)]
pub(super) struct GateStatsView {
    #[serde(default)]
    pub(super) queued: u32,
    #[serde(default)]
    pub(super) checking: u32,
    #[serde(default)]
    pub(super) active_attempts: u32,
    #[serde(default)]
    pub(super) cap: u32,
    /// Effective cap `min(cap, eligible workers)`; 0 from older controllers.
    #[serde(default)]
    pub(super) cap_effective: u32,
    #[serde(default)]
    pub(super) oldest_wait_ms: i64,
    #[serde(default)]
    pub(super) merged_today: u32,
    #[serde(default)]
    pub(super) sent_back_today: u32,
    #[serde(default)]
    pub(super) merges_15m: u32,
    #[serde(default)]
    pub(super) send_backs_15m: u32,
    #[serde(default)]
    pub(super) supersedes_15m: u32,
    #[serde(default)]
    pub(super) stalled: bool,
}

#[derive(Deserialize, Default)]
pub(super) struct AgentStatsView {
    #[serde(default)]
    pub(super) total: u32,
    #[serde(default)]
    pub(super) idle: u32,
    #[serde(default)]
    pub(super) stopped: u32,
    #[serde(default)]
    pub(super) stale_working: u32,
    #[serde(default)]
    pub(super) idle_with_task: u32,
    #[serde(default)]
    pub(super) orphaned_running: u32,
    #[serde(default)]
    pub(super) ghost_working: u32,
}

#[derive(Deserialize, Default)]
pub(super) struct WorkStatsView {
    #[serde(default)]
    pub(super) open_tasks: u32,
    #[serde(default)]
    pub(super) ready: u32,
    #[serde(default)]
    pub(super) running: u32,
    #[serde(default)]
    pub(super) gate: u32,
    #[serde(default)]
    pub(super) sent_back: u32,
}

#[derive(Deserialize)]
pub(super) struct RunView {
    pub(super) id: i64,
    pub(super) phase: String,
    pub(super) paused: bool,
    #[serde(default)]
    pub(super) done_at: Option<i64>,
    #[serde(default)]
    pub(super) done_commit: Option<String>,
    #[serde(default)]
    pub(super) done_summary: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct GateLineView {
    pub(super) task: String,
    pub(super) title: String,
    pub(super) state: String,
    /// When it entered the gate (or started checking).
    #[serde(default)]
    pub(super) since: i64,
    /// How long it has waited as of the controller's snapshot; absent from older controllers.
    #[serde(default)]
    pub(super) age_ms: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct SpendView {
    pub(super) provider: String,
    pub(super) dollars: f64,
    pub(super) target: f64,
    pub(super) cap: f64,
    /// The account's balance: shared with other users, never Andaime's spend.
    pub(super) balance: Option<f64>,
    /// Below this balance the status warns; left out when the alarm is off.
    #[serde(default)]
    pub(super) balance_floor: Option<f64>,
    /// `normal`, `warn` or `capped`.
    pub(super) state: String,
}

/// One role's tokens today (UTC).
#[derive(Deserialize)]
pub(super) struct RoleUsageView {
    pub(super) role: String,
    pub(super) requests: u64,
    pub(super) input: u64,
    pub(super) cached: u64,
    pub(super) output: u64,
    /// `None` when none of the role's providers has prices.
    pub(super) dollars: Option<f64>,
}
