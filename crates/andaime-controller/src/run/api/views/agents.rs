//! The Agents page: every agent in a line, and one of them in detail.

use super::{cluster_name, cluster_of, parse_role, pools, role_label, state_rank};
use crate::panel::{PanelState, day_start};
use crate::run::RunCtx;
use crate::run::api::OUTPUT_LINES;
use andaime_agent::{BadKind, LayerSizes, Playbook, Role, SchedulerSnapshot};
use andaime_store::{AgentState, StoreError, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One agent in the list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentRow {
    pub id: String,
    /// `Builder`, `Overseer`, `Plan master`.
    pub role: String,
    /// The cluster's display name; `Center` for the center.
    pub cluster: String,
    pub cluster_id: String,
    pub state: AgentState,
    /// What it does now; empty when idle.
    pub doing: String,
    /// The worker it works on; `control` for agents that run only in the controller.
    pub worker: Option<String>,
    /// The network profile's name.
    pub network: String,
    pub turns: u32,
    pub task: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AgentCounts {
    pub all: u32,
    pub thinking: u32,
    pub tool: u32,
    pub queued: u32,
    pub paused: u32,
    pub idle: u32,
}

/// API streams over every pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Streams {
    pub in_use: u32,
    pub total: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AgentsPage {
    pub counts: AgentCounts,
    pub streams: Streams,
    /// Workers online.
    pub workers: usize,
    /// By state (busiest first), then cluster.
    pub agents: Vec<AgentRow>,
}

/// An agent's last status block.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StatusBlock {
    /// The goal.
    pub summary: String,
    pub done: String,
    pub next: String,
    pub blockers: String,
    /// `high`, `medium` or `low`.
    pub confidence: Option<String>,
    /// `11 passed, 1 failed`, or empty.
    pub tests: String,
}

/// One of the five context layers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Layer {
    pub name: String,
    pub note: String,
    pub tokens: u32,
}

/// The agent's last tool call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastCall {
    pub tool: String,
    pub command: String,
    /// The last lines of its output.
    pub output: String,
    pub exit_code: Option<i64>,
    pub is_error: bool,
    pub running: bool,
    pub worker: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BadKindCount {
    pub label: String,
    pub n: u32,
}

/// Today's thrown-away turns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct BadTurns {
    pub today: u32,
    pub kinds: Vec<BadKindCount>,
    /// Fixed by a retry, the fallback, a compaction or the rescue model.
    pub fixed: u32,
    pub parked: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentDetail {
    #[serde(flatten)]
    pub row: AgentRow,
    pub model: String,
    /// The banner text while paused, else empty.
    pub paused_reason: String,
    pub status: Option<StatusBlock>,
    /// Always five, most shared first.
    pub layers: Vec<Layer>,
    pub context_window: u64,
    pub last_call: Option<LastCall>,
    pub network_detail: String,
    pub bad_turns: BadTurns,
}

fn agent_row(ctx: &RunCtx, a: &andaime_store::AgentRow) -> AgentRow {
    let network = cluster_of(ctx, &a.cluster).map_or_else(|| "direct".to_owned(), |c| c.network_profile.clone());
    let worker =
        a.worker_id.clone().or_else(|| (parse_role(&a.role) == Some(Role::Overseer)).then(|| "control".into()));
    AgentRow {
        id: a.id.clone(),
        role: role_label(&a.role),
        cluster: cluster_name(&a.cluster),
        cluster_id: a.cluster.clone(),
        state: a.state,
        doing: a.doing.clone(),
        worker,
        network,
        turns: a.turns,
        task: a.task_id.clone(),
    }
}

fn agents_view(
    ctx: &RunCtx,
    stored: &[andaime_store::AgentRow],
    workers: usize,
    pools: &[SchedulerSnapshot],
) -> AgentsPage {
    let mut agents: Vec<AgentRow> = stored.iter().map(|a| agent_row(ctx, a)).collect();
    agents.sort_by(|a, b| (state_rank(a.state), &a.cluster, &a.id).cmp(&(state_rank(b.state), &b.cluster, &b.id)));
    let mut counts = AgentCounts::default();
    for a in &agents {
        counts.all += 1;
        match a.state {
            AgentState::Thinking => counts.thinking += 1,
            AgentState::Tool => counts.tool += 1,
            AgentState::Queued => counts.queued += 1,
            AgentState::Paused => counts.paused += 1,
            AgentState::Idle => counts.idle += 1,
            AgentState::Stopped => {}
        }
    }
    let streams = if pools.is_empty() {
        Streams { in_use: counts.thinking, total: 0 }
    } else {
        Streams { in_use: pools.iter().map(|p| p.in_use).sum(), total: pools.iter().map(|p| p.total).sum() }
    };
    AgentsPage { counts, streams, workers, agents }
}

/// The Agents page now, without the agents that retired.
///
/// # Errors
/// The store failed.
pub async fn agents_page(st: &PanelState, project: &str) -> Result<AgentsPage, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(AgentsPage::default()) };
    let mut stored = ctx.store.agents(ctx.run_id).await?;
    stored.retain(|a| !a.is_retired());
    Ok(agents_view(&ctx, &stored, st.hub.live_workers().len(), &pools(st, project)))
}

/// A status block as an agent reported it, read leniently.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawStatus {
    #[serde(alias = "goal")]
    summary: String,
    done: String,
    next: String,
    blockers: String,
    confidence: Option<String>,
    tests: Value,
}

pub(super) fn status_block(v: Option<&Value>) -> Option<StatusBlock> {
    let raw: RawStatus = serde_json::from_value(v.filter(|v| v.is_object())?.clone()).ok()?;
    let tests = match &raw.tests {
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            let n = |k: &str| o.get(k).and_then(Value::as_u64).unwrap_or(0);
            format!("{} passed, {} failed", n("passed"), n("failed"))
        }
        _ => String::new(),
    };
    let confidence =
        raw.confidence.map(|c| c.to_ascii_lowercase()).filter(|c| matches!(c.as_str(), "high" | "medium" | "low"));
    Some(StatusBlock {
        summary: raw.summary,
        done: raw.done,
        next: raw.next,
        blockers: raw.blockers,
        confidence,
        tests,
    })
}

fn layers(role: Option<Role>, playbook: Option<&Playbook>, task: Option<&str>, data: &Value) -> Vec<Layer> {
    let sizes = data
        .get("layers")
        .and_then(|v| serde_json::from_value::<LayerSizes>(v.clone()).ok())
        .or_else(|| role.map(|r| LayerSizes::fixed(r, playbook)))
        .unwrap_or_default();
    let layer = |name: String, note: &str, tokens| Layer { name, note: note.to_owned(), tokens };
    let (playbook_name, playbook_note) = playbook.map_or_else(
        || ("Playbook".to_owned(), "none".to_owned()),
        |p| (format!("Playbook {}", p.name), format!("version {} · cached", p.version())),
    );
    vec![
        layer("Machine charter".into(), "same for all agents · cached", sizes.charter),
        layer(format!("Role card: {}", role.map_or("agent", Role::label)), "cached", sizes.role),
        Layer { name: playbook_name, note: playbook_note, tokens: sizes.playbook },
        layer(
            task.map_or_else(|| "Task packet".to_owned(), |t| format!("Task packet {t}")),
            "contract, done-test, files",
            sizes.packet,
        ),
        layer("Live turns".into(), "compacted when long", sizes.live),
    ]
}

fn last_call(v: Option<&Value>) -> Option<LastCall> {
    let mut call: LastCall = serde_json::from_value(v.filter(|v| v.is_object())?.clone()).ok()?;
    let lines: Vec<&str> = call.output.lines().collect();
    if lines.len() > OUTPUT_LINES {
        call.output = lines.iter().skip(lines.len() - OUTPUT_LINES).copied().collect::<Vec<_>>().join("\n");
    }
    Some(call)
}

/// Today's thrown-away turns by kind: an agent's own on its detail, every agent's on the
/// Providers page.
pub(crate) fn bad_turns(counts: &[andaime_store::BadTurnCount]) -> BadTurns {
    let mut by_label: Vec<BadKindCount> = Vec::new();
    let mut out = BadTurns::default();
    for c in counts {
        out.today += c.n;
        if c.resolution == "parked" {
            out.parked += c.n;
        } else {
            out.fixed += c.n;
        }
        let label = serde_json::from_value::<BadKind>(Value::String(c.kind.clone()))
            .map_or_else(|_| c.kind.replace('_', " "), |k| k.label().to_owned());
        match by_label.iter_mut().find(|k| k.label == label) {
            Some(k) => k.n += c.n,
            None => by_label.push(BadKindCount { label, n: c.n }),
        }
    }
    by_label.sort_by(|a, b| b.n.cmp(&a.n).then_with(|| a.label.cmp(&b.label)));
    out.kinds = by_label;
    out
}

/// One agent's detail now; `None` if the run has no such agent.
///
/// # Errors
/// The store failed.
pub async fn agent_detail(st: &PanelState, project: &str, id: &str) -> Result<Option<AgentDetail>, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(None) };
    let Some(a) = ctx.agent_called(id).await? else { return Ok(None) };
    let counts = ctx.store.bad_turn_counts(&a.id, day_start(now_ms())).await?;
    let cluster = cluster_of(&ctx, &a.cluster);
    let row = agent_row(&ctx, &a);
    let sites = st.projects.project_config(project).map(|c| c.project.sites.clone()).unwrap_or_default();
    let network_detail = network_detail(st.overview.config(), &sites, &row.network);
    let model = a.data.get("model").and_then(Value::as_str).unwrap_or_default().to_owned();
    let context_window = a.data.get("context_window").and_then(Value::as_u64).unwrap_or(0);
    Ok(Some(AgentDetail {
        layers: layers(parse_role(&a.role), cluster.map(|c| &c.playbook), a.task_id.as_deref(), &a.data),
        status: status_block(a.told()),
        last_call: last_call(a.data.get("last_call")),
        paused_reason: if a.state == AgentState::Paused { a.paused_reason.clone() } else { String::new() },
        bad_turns: bad_turns(&counts),
        row,
        model,
        context_window,
        network_detail,
    }))
}

/// What the network profile lets through, as the agent's detail shows it after the profile's
/// name: empty for a direct profile, so the line does not repeat itself.
fn network_detail(config: &crate::config::Config, sites: &[String], profile: &str) -> String {
    if profile == crate::sandbox::OWN_SITES {
        return format!("allows only {}", sites.join(", "));
    }
    if profile == crate::pages::network::DIRECT {
        return String::new();
    }
    if profile == crate::pages::network::OFFLINE {
        return "no network at all".to_owned();
    }
    match config.network.profiles.get(profile) {
        Some(p) if p.kind == crate::config::ProfileKind::Offline => "no network at all".to_owned(),
        Some(p) if p.kind == crate::config::ProfileKind::Allowlist => {
            if p.hosts.is_empty() {
                "allows no host yet".to_owned()
            } else {
                format!("allows only {}", p.hosts.join(", "))
            }
        }
        Some(_) | None => String::new(),
    }
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
