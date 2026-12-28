//! The panel's views: the JSON shapes the panel reads and the builders that fill them.

use super::super::plan::CONTROL_CLUSTER;
use super::super::usage::{self, RoleUsage};
use super::super::{RunCtx, Spend};
use super::{GATE_ROWS, HISTORY, OUTPUT_LINES, TASK_PAGE};
use crate::overview::{
    GateSetup, RunHealth, WorkerCapacity, load_run_health, pressure_from_limiters, pressure_from_schedulers,
};
use crate::panel::{PanelState, day_start};
use andaime_agent::{BadKind, LayerSizes, Playbook, Priority, Role, SchedulerSnapshot};
use andaime_store::{AgentState, GateState, StoreError, TaskState, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

// ---- the Agents page ---------------------------------------------------------------------------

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

// ---- the Tasks page ----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Build,
    Research,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub cluster: String,
    /// At most six characters, for graph nodes.
    pub cluster_short: String,
    pub kind: TaskKind,
    pub state: TaskState,
    pub priority: Priority,
    pub owner: Option<String>,
    pub deps: Vec<String>,
    /// Tasks not merged yet that wait on it, directly or not.
    pub unblocks: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TaskCounts {
    pub total: u32,
    pub merged: u32,
    pub running: u32,
    pub ready: u32,
    pub gate: u32,
    pub waiting: u32,
    /// Paused by the owner or the overseer, or sent back by the gate.
    pub held: u32,
}

/// The request rate on the bulk provider.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Rate {
    pub provider: String,
    pub rps: f64,
    pub max_rps: f64,
}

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

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TasksPage {
    pub counts: TaskCounts,
    pub tasks: Vec<TaskRow>,
    pub queue: Vec<SchedulerSnapshot>,
    pub rate: Option<Rate>,
    pub gate: GateView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HistoryLine {
    pub at: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HelperRef {
    pub id: String,
    pub title: String,
    pub state: TaskState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub row: TaskRow,
    pub description: String,
    pub contract: String,
    pub done_test: String,
    /// The file lease (`files` globs).
    pub files: Vec<String>,
    /// How the task's `files` are enforced: `serial` (legacy) or `optimistic`.
    pub lease_mode: andaime_store::LeaseMode,
    /// Advisory read intent.
    pub reads: Vec<String>,
    /// Scopes (path globs or `resource:<name>`) that always serialize.
    pub exclusive: Vec<String>,
    /// Files the committed branch actually changed.
    pub actual_files: Vec<String>,
    /// Bumped on every lease change for compare-and-set.
    pub lease_rev: u64,
    /// Commit the task branch was based on, when claimed.
    pub base_sha: String,
    /// `task/T-188 on w-02`, or empty.
    pub worktree: String,
    pub history: Vec<HistoryLine>,
    pub result: Option<StatusBlock>,
    pub tests: Option<andaime_store::TestCounts>,
    /// The task's last finish-time preflight, when it ran; left out when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preflight: Option<andaime_store::Preflight>,
    /// The task that delegated this helper, or empty.
    pub parent: String,
    /// Child helper tasks that have not been replaced (like the Tasks page, replaced rows are
    /// left out), in sequence order.
    pub helpers: Vec<HelperRef>,
}

// ---- `andaime status` --------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunStatus {
    pub id: i64,
    pub phase: String,
    pub paused: bool,
    pub started_at: i64,
    /// When the run was done; absent while it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<i64>,
    /// Main's commit when the run was done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_commit: Option<String>,
    /// Why it is done: `17 tests passed`, or the overseer's summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_summary: Option<String>,
}

/// One entry of the gate's line, in serving order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateLine {
    pub task: String,
    pub title: String,
    /// `checking` or `queued`.
    pub state: GateState,
    pub since: i64,
    /// How long it has been waiting as of the snapshot, in milliseconds.
    pub age_ms: i64,
}

/// Everything `andaime status` prints.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Status {
    pub project: String,
    /// Whether a run is configured.
    pub configured: bool,
    pub run: Option<RunStatus>,
    /// Tasks by state.
    pub tasks: BTreeMap<String, u32>,
    /// Agents by state.
    pub agents: BTreeMap<String, u32>,
    pub gate: Vec<GateLine>,
    /// Derived run health: overall, issues, gate queue/attempts/rates, agents and open work.
    pub health: RunHealth,
    /// Today's spend of each paid provider.
    pub spend: Vec<Spend>,
    /// Today's (UTC) usage per role; left out when nothing was used.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_by_role: Vec<RoleUsage>,
}

// ---- building the views ------------------------------------------------------------------------

/// `store-front` as `Store front`.
fn title_case(id: &str) -> String {
    let spaced = id.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

pub(super) fn cluster_name(id: &str) -> String {
    if id == CONTROL_CLUSTER { "Center".to_owned() } else { title_case(id) }
}

pub(crate) fn parse_role(role: &str) -> Option<Role> {
    serde_json::from_value(Value::String(role.to_owned())).ok()
}

pub(crate) fn role_label(role: &str) -> String {
    parse_role(role).map_or_else(|| title_case(role), |r| r.label().to_owned())
}

fn priority(text: &str) -> Priority {
    serde_json::from_value(Value::String(text.to_owned())).unwrap_or(Priority::Normal)
}

/// Busiest first: the order of the Agents list.
pub(crate) fn state_rank(state: AgentState) -> u8 {
    match state {
        AgentState::Thinking => 0,
        AgentState::Tool => 1,
        AgentState::Queued => 2,
        AgentState::Paused => 3,
        AgentState::Idle => 4,
        AgentState::Stopped => 5,
    }
}

/// The scheduler's pools, one per provider account. Without the run's providers (in tests)
/// the queue is empty and the streams count the agents a model is answering.
fn pools(st: &PanelState, project: &str) -> Vec<SchedulerSnapshot> {
    st.projects.models(project).map(|m| m.schedulers()).unwrap_or_default()
}

pub(crate) fn cluster_of<'a>(ctx: &'a RunCtx, id: &str) -> Option<&'a super::super::Cluster> {
    ctx.settings.clusters.iter().find(|c| c.id == id)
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

fn status_block(v: Option<&Value>) -> Option<StatusBlock> {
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
        status: status_block(a.data.get("status")),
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

/// Whether a task still has work ahead of it: not merged and not replaced by other tasks.
fn open(t: &andaime_store::TaskRow) -> bool {
    t.state.is_open()
}

/// How many open tasks wait on each of `tasks`, directly or not. Closed tasks wait on nothing, so
/// the open tasks and the ones asked about are enough. One pass over the graph, dependents
/// first: each task's waiting tasks are a bit set, the union of its dependents' sets and the
/// dependents themselves, so a task reached along two paths counts once.
fn unblocks<'a>(tasks: impl IntoIterator<Item = &'a andaime_store::TaskRow>) -> HashMap<String, u32> {
    let tasks: Vec<&andaime_store::TaskRow> = tasks.into_iter().collect();
    let index: HashMap<&str, usize> = tasks.iter().enumerate().map(|(i, t)| (t.id.as_str(), i)).collect();
    // dependents[i]: the open tasks that wait on task i directly.
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); tasks.len()];
    for (i, t) in tasks.iter().enumerate().filter(|(_, t)| open(t)) {
        for d in &t.deps {
            if let Some(list) = index.get(d.as_str()).and_then(|&j| dependents.get_mut(j)) {
                list.push(i);
            }
        }
    }
    // Kahn's order with every task's dependents before it.
    let mut left: Vec<usize> = dependents.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..tasks.len()).filter(|&i| left.get(i) == Some(&0)).collect();
    let words = tasks.len().div_ceil(64);
    let mut below: Vec<Vec<u64>> = vec![Vec::new(); tasks.len()];
    while let Some(i) = ready.pop() {
        let mut set = vec![0u64; words];
        for &d in dependents.get(i).map(Vec::as_slice).unwrap_or_default() {
            if let Some(word) = set.get_mut(d / 64) {
                *word |= 1 << (d % 64);
            }
            for (w, b) in set.iter_mut().zip(below.get(d).map(Vec::as_slice).unwrap_or_default()) {
                *w |= b;
            }
        }
        if let Some(slot) = below.get_mut(i) {
            *slot = set;
        }
        for d in tasks.get(i).map(|t| t.deps.as_slice()).unwrap_or_default() {
            // Only edges from open tasks were counted.
            if tasks.get(i).is_some_and(|t| open(t))
                && let Some(&j) = index.get(d.as_str())
                && let Some(n) = left.get_mut(j)
            {
                *n -= 1;
                if *n == 0 {
                    ready.push(j);
                }
            }
        }
    }
    tasks
        .iter()
        .zip(&below)
        .map(|(t, set)| {
            let n: u32 = set.iter().map(|w| w.count_ones()).sum();
            (t.id.clone(), n)
        })
        .collect()
}

fn task_row(t: &andaime_store::TaskRow, unblocks: &HashMap<String, u32>) -> TaskRow {
    let cluster = cluster_name(&t.cluster);
    TaskRow {
        id: t.id.clone(),
        title: t.title.clone(),
        cluster_short: cluster.chars().take(6).collect::<String>().trim_end().to_owned(),
        cluster,
        kind: if t.kind == "research" { TaskKind::Research } else { TaskKind::Build },
        state: t.state,
        priority: priority(&t.priority),
        owner: t.owner.clone(),
        deps: t.deps.clone(),
        unblocks: unblocks.get(&t.id).copied().unwrap_or(0),
    }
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

fn gate_row(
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

fn gate_columns(ctx: &RunCtx) -> Vec<String> {
    ctx.settings.checks.iter().map(|c| c.name.clone()).chain(std::iter::once("Audit lens".to_owned())).collect()
}

/// Which tasks a page holds, counting the open ones in plan order and then the merged ones, the
/// last merged first: `offset` tasks skipped, at most `limit` (and [`TASK_PAGE`]). Without a
/// `limit` it holds every open task left, however many: work in hand is never off the page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskPage {
    pub offset: usize,
    pub limit: Option<usize>,
}

/// The tasks a page and the selected task's detail are built from, read once for both.
pub(super) struct TaskList {
    /// Every open task, in plan order.
    open: Vec<andaime_store::TaskRow>,
    /// The merged tasks on the page, the last merged first.
    merged: Vec<andaime_store::TaskRow>,
    /// How many of the page's tasks to pass over, and how many to list.
    skip: usize,
    take: usize,
    /// How many open tasks wait on each of these.
    unblocks: HashMap<String, u32>,
}

impl TaskList {
    pub(super) async fn read(ctx: &RunCtx, page: TaskPage) -> Result<Self, StoreError> {
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        let left = open.len().saturating_sub(page.offset);
        let take = page.limit.map_or(TASK_PAGE.max(left), |l| l.min(TASK_PAGE));
        let merged = match take.saturating_sub(left) {
            0 => Vec::new(),
            n => {
                let past = page.offset.saturating_sub(open.len());
                let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
                ctx.store.merged_tasks(ctx.run_id, count(past), count(n)).await?
            }
        };
        let unblocks = unblocks(open.iter().chain(&merged));
        Ok(Self { open, merged, skip: page.offset, take, unblocks })
    }

    /// The page's tasks, in plan order: the graph draws each column in the order they come, so a
    /// task that merges keeps its place in it.
    fn listed(&self) -> Vec<&andaime_store::TaskRow> {
        let mut listed: Vec<_> = self.open.iter().skip(self.skip).take(self.take).chain(&self.merged).collect();
        listed.sort_by_key(|t| t.seq);
        listed
    }

    fn row(&self, t: &andaime_store::TaskRow) -> TaskRow {
        if self.unblocks.contains_key(&t.id) {
            return task_row(t, &self.unblocks);
        }
        // A task merged long ago, selected but not on the page.
        task_row(t, &unblocks(self.open.iter().chain([t])))
    }
}

/// The run's tasks by state. Replaced tasks left the graph: they are not counted.
fn task_counts(states: Vec<(String, u32)>) -> TaskCounts {
    let mut counts = TaskCounts::default();
    for (state, n) in states {
        match state.parse() {
            Ok(TaskState::Merged) => counts.merged += n,
            Ok(TaskState::Running) => counts.running += n,
            Ok(TaskState::Ready) => counts.ready += n,
            Ok(TaskState::Gate) => counts.gate += n,
            Ok(TaskState::Waiting) => counts.waiting += n,
            Ok(TaskState::Paused | TaskState::SentBack) => counts.held += n,
            Ok(TaskState::Replaced) | Err(_) => continue,
        }
        counts.total += n;
    }
    counts
}

/// The Tasks page now, its first page of tasks.
///
/// # Errors
/// The store failed.
pub async fn tasks_page(st: &PanelState, project: &str) -> Result<TasksPage, StoreError> {
    tasks_page_at(st, project, TaskPage::default()).await
}

/// The Tasks page now, with the tasks of `page`. The counts are the whole run's. Replaced tasks
/// left the graph: they are not listed.
///
/// # Errors
/// The store failed.
pub async fn tasks_page_at(st: &PanelState, project: &str, page: TaskPage) -> Result<TasksPage, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(TasksPage::default()) };
    let list = TaskList::read(&ctx, page).await?;
    tasks_page_of(st, project, &ctx, &list).await
}

/// The Tasks page now, of tasks already read.
pub(super) async fn tasks_page_of(
    st: &PanelState,
    project: &str,
    ctx: &RunCtx,
    list: &TaskList,
) -> Result<TasksPage, StoreError> {
    let counts = task_counts(ctx.store.task_counts(ctx.run_id).await?);
    let gate_rows = ctx.store.gate_rows(ctx.run_id, GATE_ROWS).await?;
    let line = ctx.store.gate_queue(ctx.run_id).await?;
    let (merged_today, sent_back_today) = ctx.store.gate_counts(ctx.run_id, day_start(now_ms())).await?;
    // The gate's last rows can name a task that was not read above: a replaced one, say.
    let mut others = Vec::new();
    for g in gate_rows.iter().filter(|g| !list.unblocks.contains_key(&g.task_id)) {
        others.extend(ctx.store.task(&g.task_id).await?);
    }
    let titles: HashMap<&str, &str> =
        list.open.iter().chain(&list.merged).chain(&others).map(|t| (t.id.as_str(), t.title.as_str())).collect();
    let columns = gate_columns(ctx);
    let rows = gate_rows.iter().map(|g| gate_row(g, &columns, &titles, &line)).collect();
    Ok(TasksPage {
        counts,
        tasks: list.listed().into_iter().map(|t| list.row(t)).collect(),
        queue: pools(st, project),
        rate: None,
        gate: GateView { columns, rows, merged_today, sent_back_today },
    })
}

/// One task's detail now; `None` if the run has no such task, or it was replaced (it left the
/// graph; its history stays in the events).
///
/// # Errors
/// The store failed.
pub async fn task_detail(st: &PanelState, project: &str, id: &str) -> Result<Option<TaskDetail>, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(None) };
    // The open tasks are enough: they are the ones that can wait on it.
    let list = TaskList::read(&ctx, TaskPage { offset: 0, limit: Some(0) }).await?;
    task_detail_of(&ctx, &list, id).await
}

/// One task's detail now, its place in the graph from tasks already read.
pub(super) async fn task_detail_of(ctx: &RunCtx, list: &TaskList, id: &str) -> Result<Option<TaskDetail>, StoreError> {
    let Some(t) = ctx.store.task(id).await?.filter(|t| t.run_id == ctx.run_id && t.state != TaskState::Replaced) else {
        return Ok(None);
    };
    let history = ctx
        .store
        .subject_events(id, HISTORY)
        .await?
        .into_iter()
        .map(|e| HistoryLine {
            at: e.at,
            text: if e.detail.is_empty() { e.title } else { format!("{}: {}", e.title, e.detail) },
        })
        .collect();
    let worktree = match (t.data.branch.as_str(), &t.data.worker) {
        ("", _) => String::new(),
        (branch, Some(worker)) => format!("{branch} on {worker}"),
        (branch, None) => branch.to_owned(),
    };
    let helpers: Vec<HelperRef> = ctx
        .store
        .children(ctx.run_id, id)
        .await?
        .into_iter()
        .filter(|c| c.state != TaskState::Replaced)
        .map(|c| HelperRef { id: c.id, title: c.title, state: c.state })
        .collect();
    Ok(Some(TaskDetail {
        row: list.row(&t),
        description: t.data.description.clone(),
        contract: t.data.contract.clone(),
        done_test: t.data.done_test.clone(),
        files: t.data.files.clone(),
        lease_mode: t.data.lease_mode,
        reads: t.data.reads.clone(),
        exclusive: t.data.exclusive.clone(),
        actual_files: t.data.actual_files.clone(),
        lease_rev: t.data.lease_rev,
        base_sha: t.data.base_sha.clone(),
        worktree,
        history,
        result: status_block(t.data.result.as_ref()),
        tests: t.data.tests,
        preflight: t.data.preflight.clone(),
        parent: t.data.parent.clone().unwrap_or_default(),
        helpers,
    }))
}

/// What `andaime status` prints, now.
///
/// # Errors
/// The store failed.
pub async fn status_now(st: &PanelState, project: &str) -> Result<Status, StoreError> {
    let project_id = project.to_owned();
    let Some(ctx) = st.projects.run_ctx(project) else {
        return Ok(Status { project: project_id, ..Status::default() });
    };
    let run = ctx.store.run_by_id(ctx.run_id).await?.map(|r| RunStatus {
        id: r.id,
        phase: r.phase,
        paused: r.paused,
        started_at: r.started_at,
        done_at: r.done_at,
        done_commit: r.done_commit,
        done_summary: r.done_summary,
    });
    let tasks: BTreeMap<String, u32> = ctx.store.task_counts(ctx.run_id).await?.into_iter().collect();
    let mut agents: BTreeMap<String, u32> = BTreeMap::new();
    for c in ctx.store.agent_counts(ctx.run_id).await? {
        *agents.entry(c.state).or_default() += c.n;
    }
    let now = now_ms();
    let stored = ctx.store.tasks(ctx.run_id).await?;
    let titles: HashMap<&str, &str> = stored.iter().map(|t| (t.id.as_str(), t.title.as_str())).collect();
    let gate = ctx
        .store
        .gate_queue(ctx.run_id)
        .await?
        .into_iter()
        .map(|g| {
            let since = g.started_at.unwrap_or(g.entered_at);
            GateLine {
                title: titles.get(g.task_id.as_str()).map_or_else(String::new, |t| (*t).to_owned()),
                task: g.task_id,
                state: g.state,
                since,
                age_ms: now.saturating_sub(since).max(0),
            }
        })
        .collect();
    let live = st.hub.live_workers();
    let capacity = WorkerCapacity::of(&live, &ctx.settings.exclude_workers);
    let mut pressure = pressure_from_limiters(&ctx.models.limiter_snapshots(), None);
    pressure.apply_telemetry(&ctx.models.limit_telemetry());
    pressure.merge(&pressure_from_schedulers(&ctx.models.schedulers()));
    let health =
        load_run_health(&ctx.store, ctx.run_id, GateSetup::of(&ctx.settings), capacity, &pressure, now).await?;
    let usage_by_role = usage::today(&ctx.store, st.overview.config()).await?;
    Ok(Status {
        project: project_id,
        configured: true,
        run,
        tasks,
        agents,
        gate,
        health,
        spend: ctx.models.spend(),
        usage_by_role,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{BadTurnCount, GateCheck, TaskData};
    use serde_json::json;

    fn task(id: &str, state: TaskState, deps: &[&str]) -> andaime_store::TaskRow {
        andaime_store::TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 0,
            cluster: "store".into(),
            title: id.into(),
            kind: "build".into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            data: TaskData::default(),
        }
    }

    #[test]
    fn unblocks_counts_open_dependents_directly_or_not() {
        let tasks = [
            task("T-001", TaskState::Merged, &[]),
            task("T-002", TaskState::Running, &["T-001"]),
            task("T-003", TaskState::Waiting, &["T-002"]),
            task("T-004", TaskState::Waiting, &["T-002", "T-003"]),
            task("T-005", TaskState::Merged, &["T-001"]),
        ];
        let n = unblocks(&tasks);
        assert_eq!((n["T-001"], n["T-002"], n["T-003"], n["T-004"]), (3, 2, 1, 0));
    }

    #[test]
    fn unblocks_counts_a_task_reached_twice_once_and_leaves_out_replaced_ones() {
        let tasks = [
            task("T-001", TaskState::Ready, &[]),
            task("T-002", TaskState::Waiting, &["T-001"]),
            task("T-003", TaskState::Waiting, &["T-001"]),
            task("T-004", TaskState::Waiting, &["T-002", "T-003"]),
            task("T-005", TaskState::Replaced, &["T-001"]),
            task("T-006", TaskState::Waiting, &["T-404"]),
        ];
        let n = unblocks(&tasks);
        let got: Vec<u32> = tasks.iter().map(|t| n[&t.id]).collect();
        assert_eq!(got, [3, 1, 1, 0, 0, 0]);
        // A long chain is one pass, not one walk per task.
        let chain: Vec<_> = (0..2000)
            .map(|i| {
                let mut t = task(&format!("T-{i:04}"), TaskState::Waiting, &[]);
                if i > 0 {
                    t.deps.push(format!("T-{:04}", i - 1));
                }
                t
            })
            .collect();
        assert_eq!(unblocks(&chain)["T-0000"], 1999);
    }

    #[test]
    fn names_read_well_on_the_page() {
        assert_eq!(cluster_name("store-front"), "Store front");
        assert_eq!(cluster_name("center"), "Center");
        assert_eq!(role_label("builder"), "Builder");
        assert_eq!(role_label("planner"), "Plan master");
        assert_eq!(role_label("odd_one"), "Odd one");
        assert_eq!(priority("path"), Priority::Path);
        assert_eq!(priority("nonsense"), Priority::Normal);
        assert_eq!(day_start(crate::panel::DAY_MS * 3 + 5), crate::panel::DAY_MS * 3);
    }

    #[test]
    fn status_blocks_are_read_leniently() {
        let v = json!({"goal": "ship", "done": "a", "confidence": "HIGH", "tests": {"passed": 11, "failed": 1}});
        let s = status_block(Some(&v)).unwrap();
        assert_eq!(
            (s.summary.as_str(), s.confidence.as_deref(), s.tests.as_str()),
            ("ship", Some("high"), "11 passed, 1 failed")
        );
        let odd = status_block(Some(&json!({"confidence": "sure", "tests": "3 passed"}))).unwrap();
        assert_eq!((odd.confidence, odd.tests.as_str()), (None, "3 passed"));
        assert_eq!(status_block(Some(&json!("text"))), None);
        assert_eq!(status_block(None), None);
    }

    #[test]
    fn there_are_always_five_layers() {
        let pb = Playbook { name: "build-web".into(), text: "be careful".into() };
        let data = json!({"layers": {"charter": 100, "role": 20, "playbook": 3, "packet": 40, "live": 900}});
        let l = layers(Some(Role::Builder), Some(&pb), Some("T-188"), &data);
        let names: Vec<&str> = l.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            ["Machine charter", "Role card: Builder", "Playbook build-web", "Task packet T-188", "Live turns"]
        );
        assert_eq!(l[4].tokens, 900);
        assert!(l[2].note.starts_with("version ") && l[2].note.ends_with(" · cached"));
        let fixed = layers(Some(Role::Overseer), None, None, &json!({}));
        assert_eq!(fixed.len(), 5);
        assert!(fixed[0].tokens > 0, "without sizes, the fixed layers are measured");
        assert_eq!((fixed[2].name.as_str(), fixed[3].name.as_str()), ("Playbook", "Task packet"));
    }

    #[test]
    fn the_last_call_keeps_the_end_of_its_output() {
        let output: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        let v = json!({"tool": "shell", "command": "pytest", "output": output.join("\n"), "exit_code": 1});
        let c = last_call(Some(&v)).unwrap();
        assert_eq!(c.output.lines().count(), OUTPUT_LINES);
        assert!(c.output.starts_with("line 9") && c.output.ends_with("line 20"));
        assert_eq!((c.exit_code, c.running), (Some(1), false));
    }

    #[test]
    fn bad_turns_are_labelled_and_split_into_fixed_and_parked() {
        let count =
            |kind: &str, resolution: &str, n| BadTurnCount { kind: kind.into(), resolution: resolution.into(), n };
        let b = bad_turns(&[
            count("lazy", "retry", 3),
            count("filtered", "rescue", 1),
            count("lazy", "parked", 1),
            count("weird_kind", "retry", 1),
        ]);
        assert_eq!((b.today, b.fixed, b.parked), (6, 5, 1));
        assert_eq!(b.kinds[0], BadKindCount { label: "asked instead of acting".into(), n: 4 });
        assert!(b.kinds.iter().any(|k| k.label == "blocked by the content filter"));
        assert!(b.kinds.iter().any(|k| k.label == "weird kind"));
    }

    #[test]
    fn gate_rows_fill_every_column_and_number_the_line() {
        let row = |id, task: &str, state, checks: Vec<GateCheck>| andaime_store::GateRow {
            id,
            run_id: 1,
            task_id: task.into(),
            entered_at: 10,
            started_at: Some(20),
            done_at: Some(30),
            state,
            checks,
            reason: String::new(),
            commit_sha: None,
            checks_commit_sha: None,
            checks_tree_sha: None,
        };
        let check =
            |name: &str, state: &str| GateCheck { name: name.into(), state: state.into(), ..GateCheck::default() };
        let columns = vec!["Build".to_owned(), "Unit".to_owned(), "Audit lens".to_owned()];
        let titles: HashMap<&str, &str> = [("T-001", "Checkout")].into_iter().collect();
        let checking = row(1, "T-001", GateState::Checking, vec![check("Build", "pass"), check("Unit", "running")]);
        let first = row(2, "T-002", GateState::Queued, vec![]);
        let second = row(3, "T-003", GateState::Queued, vec![]);
        let line = vec![checking.clone(), first, second.clone()];
        let g = gate_row(&checking, &columns, &titles, &line);
        assert_eq!(g.checks, [CheckState::Pass, CheckState::Running, CheckState::Waiting]);
        assert_eq!((g.title.as_str(), g.at, g.position), ("Checkout", Some(20), None));
        let q = gate_row(&second, &columns, &titles, &line);
        assert_eq!((q.position, q.at, q.checks[0]), (Some(2), None, CheckState::Queued));
        let sent = row(4, "T-004", GateState::SentBack, vec![check("Build", "fail")]);
        let s = gate_row(&sent, &columns, &titles, &line);
        assert_eq!((s.checks[0], s.checks[1], s.at), (CheckState::Fail, CheckState::Skipped, Some(30)));
    }

    #[test]
    fn cached_and_sharded_checks_keep_one_column_per_configured_check() {
        let columns = vec!["Build".to_owned(), "Unit".to_owned(), "Audit lens".to_owned()];
        let shards = vec![
            GateCheck { name: "unit-1".into(), state: "pass".into(), ..GateCheck::default() },
            GateCheck { name: "unit-2".into(), state: "pass".into(), ..GateCheck::default() },
        ];
        let checks = vec![
            GateCheck { name: "Build".into(), state: "pass".into(), ..GateCheck::default() },
            GateCheck {
                name: "Unit".into(),
                state: "pass".into(),
                cached: true,
                shards,
                duration_ms: Some(5),
                ..GateCheck::default()
            },
        ];
        let row = andaime_store::GateRow {
            id: 1,
            run_id: 1,
            task_id: "T-001".into(),
            entered_at: 10,
            started_at: Some(20),
            done_at: Some(30),
            state: GateState::Merged,
            checks,
            reason: String::new(),
            commit_sha: None,
            checks_commit_sha: None,
            checks_tree_sha: None,
        };
        let titles: HashMap<&str, &str> = [("T-001", "Checkout")].into_iter().collect();
        let line = vec![row.clone()];
        let g = gate_row(&row, &columns, &titles, &line);
        assert_eq!(g.checks, [CheckState::Pass, CheckState::Pass, CheckState::Skipped]);
        assert_eq!(g.checks.len(), columns.len(), "one column per configured check plus the audit lens");
        // A shard name is not a column: it neither fills nor shifts the configured columns.
        let with_shard = vec!["Build".to_owned(), "Unit".to_owned(), "unit-1".to_owned(), "Audit lens".to_owned()];
        let g = gate_row(&row, &with_shard, &titles, &line);
        assert_eq!(
            g.checks,
            [CheckState::Pass, CheckState::Pass, CheckState::Skipped, CheckState::Skipped],
            "the shard child stays under its parent check"
        );
    }

    #[test]
    fn a_profiles_detail_says_what_it_allows_without_repeating_the_profile_name() {
        let mut config = crate::config::Config::default();
        config.network.profiles.insert(
            "builders".into(),
            crate::config::ProfileSection {
                kind: crate::config::ProfileKind::Allowlist,
                hosts: vec!["pypi.org".into(), "*.crates.io:443".into()],
                web_search: false,
            },
        );
        config.network.profiles.insert(
            "empty".into(),
            crate::config::ProfileSection {
                kind: crate::config::ProfileKind::Allowlist,
                hosts: Vec::new(),
                web_search: false,
            },
        );
        assert_eq!(network_detail(&config, &[], "direct"), "");
        assert_eq!(network_detail(&config, &[], "unknown"), "");
        assert_eq!(network_detail(&config, &[], "builders"), "allows only pypi.org, *.crates.io:443");
        assert_eq!(network_detail(&config, &[], "empty"), "allows no host yet");
        assert_eq!(network_detail(&config, &[], "offline"), "no network at all");
        let sites = ["tomcat.apache.org".to_owned()];
        assert_eq!(network_detail(&config, &sites, "own-sites"), "allows only tomcat.apache.org");
    }
}
