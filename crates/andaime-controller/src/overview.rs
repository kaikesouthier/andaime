//! The Overview page's data: one snapshot built from the store, the hub and the limiters, and
//! pushed to open panels every couple of seconds. [`demo`] is the mockup's sample run, for
//! comparing the real panel with the design (`/?demo`).
//!
//! The JSON shape here is the panel's contract (`panel/src/types.ts`): change both together.

use crate::auth::Permission;
use crate::config::{Config, Master, ProjectConfig};
use crate::hub::{Hub, LiveWorker};
use crate::run::budget::low_balance_title;
use crate::run::desk::rules::{self, Item, Triage};
use crate::run::desk::{FROM_OVERSEER, card_options};
use crate::run::first::urgent;
use crate::run::flow::{FlowLimits, gate_bound, gate_is_full};
use crate::run::prove::ahead;
use crate::run::prove::shown::{Line, Shown, Slice, Step, shown};
use crate::run::prove::{Standing, has_outcomes, look, wave, yours};
use crate::run::results::{Results, Stamp};
use crate::run::seats::{self, Seats};
use crate::run::shots::{Shot, Shots};
use crate::run::{RunCtx, RunSettings, Spend};
use crate::services::ServiceUse;
use andaime_agent::SchedulerSnapshot;
use andaime_provider::{Bound, Limiter, LimiterSnapshot};
use andaime_store::{
    AgentRow, AgentState, AttemptState, CardKind, CardRow, EndedAttempt, EventRow, GateState, Level, Matter,
    ProofResult, RunRow, Store, StoreError, TaskRow, TaskState, now_ms,
};
use futures::try_join;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Items in the attention list.
const MAX_ATTENTION: usize = 6;
/// Events in `Overview::recent`: more than the controller records between two pushes.
const RECENT_EVENTS: u32 = 16;
/// Cards of each kind the desk shows, and the machine's items its fold lists.
const MAX_CARDS: usize = 6;
const MAX_MACHINE_ITEMS: usize = 6;
/// Active task titles a cluster card lists under "Working on".
const MAX_CLUSTER_TASKS: usize = 3;
/// The worker id the controller's own agents show; not a cluster worker.
const CONTROL_WORKER: &str = "control";

// ---- Run health thresholds (constants until the configuration exposes them) --------------------

/// Gate entries waiting with no active attempt for this long are stalled.
pub const GATE_STARVED_AFTER_MS: i64 = 5 * MINUTE_MS;
/// A stalled gate with an old head is bad, not merely a warning.
pub const GATE_STARVED_BAD_WAIT_MS: i64 = 20 * MINUTE_MS;
/// Waiting with no eligible worker for this long is a worker problem.
pub const GATE_NO_WORKER_AFTER_MS: i64 = 2 * MINUTE_MS;
/// A worker-less gate wait this long is bad.
pub const GATE_NO_WORKER_BAD_WAIT_MS: i64 = 10 * MINUTE_MS;
/// A gate backlog: a long wait or a queue well past the attempt cap.
pub const GATE_BACKLOG_WAIT_MS: i64 = 30 * MINUTE_MS;
/// An entry may be in the gate this long while nothing is in line: a check may take long, and an
/// attempt starts over when its worker restarts.
pub const GATE_SLOW_CHECK_MS: i64 = 90 * MINUTE_MS;
/// Backlog floor when the attempt cap is small.
pub const GATE_BACKLOG_FLOOR: u32 = 8;
/// Backlog limit as a multiple of the attempt cap.
pub const GATE_BACKLOG_PER_SLOT: u32 = 4;
/// A `checking` entry with no active attempt this long is stuck.
pub const GATE_STUCK_CHECK_MS: i64 = 5 * MINUTE_MS;
/// Window for merge, send-back and supersede rates.
pub const GATE_RATE_WINDOW_MS: i64 = 15 * MINUTE_MS;
/// Send-backs plus holds in the window that count as a storm.
pub const GATE_SEND_BACK_STORM: u32 = 6;
/// Superseded attempts in the window that count as a storm, when they are also more than landed:
/// each landing makes the attempts beside it start again, which is what parallel attempts cost.
pub const GATE_SUPERSEDE_STORM: u32 = 5;
/// One task sent back, held or superseded this often in the window is looping.
pub const GATE_TASK_LOOP: u32 = 3;
/// Nothing landed for this long, though groups were checked: what they fail on is hardly the fault of each.
pub const GATE_STANDSTILL_MS: i64 = 60 * MINUTE_MS;
/// A standstill of this length is bad.
pub const GATE_STANDSTILL_BAD_MS: i64 = 120 * MINUTE_MS;
/// So many groups failed since the last landing before that is a standstill.
pub const GATE_STANDSTILL_GROUPS: usize = 6;
/// How far back a landing is looked for.
const GATE_STANDSTILL_LOOK_BACK_MS: i64 = 12 * 60 * MINUTE_MS;
/// The tests a standstill names.
const GATE_STANDSTILL_TESTS: usize = 3;
/// Ready tasks and idle agents with no dispatch for this long.
pub const IDLE_RUNNABLE_AFTER_MS: i64 = 5 * MINUTE_MS;
/// A large idle share behind a gate backlog.
pub const IDLE_BEHIND_GATE_AFTER_MS: i64 = 10 * MINUTE_MS;
/// The issue that says that idle agents have nothing to do: it explains them, and is no fault.
pub(crate) const IDLE_NO_WORK: &str = "idle_no_work";
/// How many idle worker agents make an idle-behind-gate share worth flagging.
pub const IDLE_BEHIND_GATE_MIN: u32 = 10;
/// Stored working with no turn or activity, or idle still holding a task.
pub const AGENT_STALE_MS: i64 = 20 * MINUTE_MS;
/// An idle agent still holding a task this long.
pub const AGENT_IDLE_WITH_TASK_MS: i64 = 5 * MINUTE_MS;
/// A running task with a paused, stopped or missing owner this long.
pub const TASK_ORPHANED_MS: i64 = 5 * MINUTE_MS;
/// No merge, no active attempt and no task change for this long.
pub const NO_PROGRESS_MS: i64 = 30 * MINUTE_MS;
/// Failed tool calls in the window that count as a worker error storm, when they are also at
/// least [`WORKER_ERROR_SHARE_PCT`] of all calls: agents that look for a file that is not there
/// fail a call or two in a hundred on a healthy worker.
pub const WORKER_ERROR_STORM: u32 = 12;
/// The share of failed calls that says something is wrong with a worker and not with the calls.
pub const WORKER_ERROR_SHARE_PCT: u32 = 10;
/// Feeder requests for more work while the gate is backed up and nothing merges.
pub const PLANNER_FEED_ASKS: u32 = 2;
/// Provider queue wait at or above which the queue counts as stalled.
pub const PROVIDER_QUEUE_STALL_MS: u64 = 5 * 60_000;
/// Rate-limit events in the telemetry window that make the provider issue warning.
const PROVIDER_RATE_LIMIT_STORM: u64 = 5;
/// Concurrency-limit 429s in the window that make the provider issue warning.
const PROVIDER_CONCURRENCY_LIMITS: u64 = 3;
/// Bad Lazy/Truncated turns across the run in the window that are a storm.
const PROVIDER_BAD_TURN_STORM: u32 = 20;
/// The window provider telemetry counts cover, in seconds.
const PROVIDER_WINDOW_SECS: f64 = (GATE_RATE_WINDOW_MS / 1000) as f64;
/// A desk status card older than this may no longer match the run.
pub const STATUS_CARD_TTL_MS: i64 = 2 * HOUR_MS;
/// Event kind, clear-title prefix and pseudo-agent of health episode events.
pub const HEALTH_EVENT_KIND: &str = "health";
pub const HEALTH_CLEARED_PREFIX: &str = "Health issue cleared: ";
pub const HEALTH_AGENT: &str = "health";

#[derive(Clone, Debug, Serialize)]
pub struct Overview {
    pub demo: bool,
    pub project: Project,
    pub phases: Vec<Phase>,
    pub elapsed_ms: i64,
    pub slots: Slots,
    pub agents: Agents,
    /// How many agents work, and why the others do not. Absent when the run is done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seats: Option<Seats>,
    pub tests: Tests,
    pub gate: Gate,
    pub throughput: Throughput,
    pub workers: Workers,
    pub limit: Option<Limit>,
    pub clusters: Vec<Cluster>,
    /// The cluster the mesh selects first; the first one if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// The owner's items no card speaks for, after the desk's rules: resolved ones gone,
    /// identical ones collapsed.
    pub attention: Vec<Attention>,
    /// The owner's desk: decisions, then statuses, then a count of what the machine handles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desk: Option<Desk>,
    pub chart: Chart,
    pub reviews: Vec<Review>,
    pub controller: ControllerInfo,
    /// Every agent of the clusters, for the live mesh. The demo has none: the panel simulates its
    /// sample run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mesh: Option<Mesh>,
    /// Every budgeted account's day, as the Providers page has it; absent without a run's budget.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub spend: Vec<Spend>,
    /// What the finished product does for a customer; absent without outcomes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<Shown>,
    /// What is being made of the owner's brief. Absent when the outcomes follow it, or without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brief: Option<look::Shown>,
    /// How far the first wave is that finds things out and plans. Absent without one, or once its plan is
    /// there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planning: Option<wave::Shown>,
    /// The project's pages as its agents saw them last, the newest first. Absent when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shots: Vec<Shot>,
    /// What the project's main has of its own numbers and findings; the panel reads them again when it
    /// changes. Absent without either.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<Stamp>,
    /// The latest events of any level, newest first: the panel pops the ones that are new while
    /// it watches (a task merged, an agent paused, a worker gone). Absent when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<EventRow>,
    /// The project's services with a hidden key and how they are used. Absent when it has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ServiceUse>,
    /// What [`Overview::seen_by`] shows in place of the lists above. Never sent. `None` for the
    /// sample run, which has nothing to keep back.
    #[serde(skip)]
    pub own: Option<Own>,
}

/// The Overview's lists with only what is surely the project's own: not what the machine does for
/// every project (its workers and their addresses, its accounts) and no event of unknown project.
#[derive(Clone, Debug)]
pub struct Own {
    attention: Vec<Attention>,
    desk: Desk,
    recent: Vec<EventRow>,
}

impl Overview {
    /// What a caller who `may` do only so much sees of a whole Overview. One who reads the project
    /// but not the machine's events and budget gets the project's own lists and no account's spend
    /// or balance. It only picks from what was built, so one Overview serves every caller.
    #[must_use]
    pub fn seen_by(mut self, may: impl Fn(Permission) -> bool) -> Self {
        let budget = may(Permission::SystemBudgetRead);
        if !budget {
            self.spend = Vec::new();
        }
        // The pictures themselves are only for who may read the agents.
        let pictures = may(Permission::AgentRead);
        if !pictures {
            self.shots = Vec::new();
        }
        // The whole attention list holds both the machine's events and the balance warnings.
        if let Some(own) = self.own.take()
            && !(budget && may(Permission::SystemEventsRead))
        {
            self.attention = own.attention;
            self.desk = Some(own.desk);
            self.recent = own.recent;
        }
        if let Some(desk) = self.desk.as_mut().filter(|_| !pictures) {
            desk.show(&HashMap::new());
        }
        self
    }

    /// Adds the paid accounts' day and, first in the attention list, a warning for each account
    /// whose last balance read is below its floor: there while it lasts (the event announcing it
    /// is left out of the list for that).
    #[must_use]
    pub fn with_spend(mut self, spend: Vec<Spend>) -> Self {
        let low = spend.iter().filter(|s| s.balance_below_floor()).map(|s| Attention {
            level: Level::Warn,
            title: low_balance_title(&s.provider, s.balance_floor.unwrap_or_default()),
            detail: format!(
                "${:.2} at the last check. The account is shared with other users: this is its balance, not \
                 Andaime's spend.",
                s.balance.unwrap_or_default()
            ),
            at: None,
            links: vec![Link { label: "Open", href: "/providers".to_owned() }],
            count: None,
        });
        let mut attention: Vec<Attention> = low.collect();
        attention.append(&mut self.attention);
        attention.truncate(MAX_ATTENTION);
        self.attention = attention;
        self.spend = spend;
        self
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Project {
    pub name: String,
    pub subtitle: String,
    pub chip: String,
    pub run: u32,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseState {
    Done,
    Current,
    Next,
}

#[derive(Clone, Debug, Serialize)]
pub struct Phase {
    pub id: String,
    pub label: String,
    pub state: PhaseState,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Slots {
    pub in_use: u32,
    pub total: u32,
    pub bulk_in_use: u32,
    pub bulk_total: u32,
    pub control_in_use: u32,
    pub control_total: u32,
    pub providers: usize,
}

/// Agents by what they are doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Agents {
    pub total: u32,
    pub thinking: u32,
    pub tools: u32,
    pub queued: u32,
    pub paused: u32,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Tests {
    pub passing: u32,
    pub defined: u32,
    pub last_hour: i64,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Gate {
    pub waiting: u32,
    pub merged: u32,
    pub sent_back: u32,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Throughput {
    pub turns_per_min: u64,
    pub tokens_per_min: u64,
    pub cache_hit_pct: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Workers {
    pub online: usize,
    pub enrolled: usize,
    pub draining: usize,
    pub slots_free: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Limit {
    pub title: String,
    pub detail: String,
    pub link: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Cluster {
    pub id: String,
    pub name: String,
    /// The master's position on the mesh, 0 to 4.
    pub master: usize,
    pub master_label: &'static str,
    /// Agents in all, then thinking, on tools, queued and paused.
    pub n: u32,
    pub t: u32,
    pub w: u32,
    pub q: u32,
    pub p: u32,
    pub profile: String,
    pub workers: String,
    pub playbook: String,
    pub tasks: Vec<String>,
}

/// One agent of a cluster, as the live mesh draws it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MeshAgent {
    pub id: String,
    /// One of the overview's clusters.
    pub cluster_id: String,
    pub state: AgentState,
    /// The worker its tools run on; `None` when not known.
    pub worker: Option<String>,
    pub task: Option<String>,
    /// Why it is paused or stopped; absent otherwise.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// The run's agents for the live mesh. Hand-offs (which agent passed work to which) are not
/// recorded yet, so the panel derives them from the agents' state changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Mesh {
    /// The agents of the clusters, not the overseer and the masters of the center.
    pub agents: Vec<MeshAgent>,
    /// The workers online, by id.
    pub workers: Vec<String>,
}

/// A moment: milliseconds since the epoch, or a label the demo writes out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum At {
    Ms(i64),
    Label(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Link {
    pub label: &'static str,
    pub href: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Attention {
    pub level: Level,
    pub title: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<At>,
    pub links: Vec<Link>,
    /// How many identical items this one stands for, when more than one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

/// The owner's desk (`run::desk`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Desk {
    /// Open questions, oldest first: one click answers each.
    pub decisions: Vec<Card>,
    /// What the owner should know, newest first.
    pub statuses: Vec<Card>,
    /// Open items the machine resolves by itself; they never become cards.
    pub machine: u32,
    /// The newest of them, for the fold.
    pub machine_items: Vec<Attention>,
}

impl Desk {
    /// Gives each decision its pictures, by its card's id, and takes those of all others.
    fn show(&mut self, pictures: &HashMap<i64, Vec<Shot>>) {
        for card in &mut self.decisions {
            card.shots = pictures.get(&card.id).cloned().unwrap_or_default();
        }
    }
}

/// One card of the desk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Card {
    /// What `POST /api/decisions/{id}` names.
    pub id: i64,
    pub kind: CardKind,
    pub matter: Matter,
    /// The question, or the status's headline.
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub line: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<CardOption>,
    /// Folded under the card.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub details: String,
    /// What waits on the answer.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub waiting: String,
    /// `overseer` (its own question) or `desk`.
    pub from: &'static str,
    pub at: At,
    /// The owner's items it speaks for, folded under it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub covered: Vec<Attention>,
    /// The pages it asks about, as they are on main.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shots: Vec<Shot>,
}

/// One option of a decision card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CardOption {
    pub key: String,
    pub label: String,
    pub consequence: String,
    pub recommended: bool,
    /// What a click does, in a few words.
    pub does: String,
    /// The answer comes with words of the owner's own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub words: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Band {
    pub label: &'static str,
    pub from: f64,
    pub to: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Chart {
    pub defined: u32,
    pub hours: f64,
    /// `[hours since the run started, tests passing]`.
    pub points: Vec<(f64, u32)>,
    pub bands: Vec<Band>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Review {
    pub at: At,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ControllerInfo {
    pub healthy: bool,
    pub cores: usize,
    /// Total memory in GB; `None` where the controller cannot read it.
    pub mem_gb: Option<u64>,
    pub db: &'static str,
    pub version: &'static str,
    pub signed_in: &'static str,
}

// ---- Run health: derived from the store's durable state -----------------------------------------

/// The run-level health classification. Ordered from healthy to bad, so precedence is `max`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthOverall {
    #[default]
    Ok,
    Constrained,
    Warn,
    Bad,
}

/// How serious one health issue is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Constrained,
    Warn,
    Bad,
}

impl IssueSeverity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Constrained => "constrained",
            Self::Warn => "warn",
            Self::Bad => "bad",
        }
    }
}

/// One safe automatic or owner-confirmed remediation attached to a health issue. A remediation
/// may carry both: what the machine already does by itself (safe, bounded, reversible) and what
/// still needs the owner's confirmation or action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Remediation {
    /// Stable id such as `provider_adaptive_concurrency` or `fleet_add_gate_worker`.
    pub id: String,
    /// What the machine does (or is already doing) by itself; `None` when nothing is automatic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic: Option<String>,
    /// What needs the owner's confirmation or action; `None` when the machine handles it all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl Remediation {
    /// A remediation the machine handles by itself (safe, bounded, reversible).
    #[must_use]
    pub fn automatic(id: &str, action: impl Into<String>) -> Self {
        Self { id: id.to_owned(), automatic: Some(action.into()), owner: None }
    }

    /// A remediation that needs the owner's confirmation or action.
    #[must_use]
    pub fn owner(id: &str, action: impl Into<String>) -> Self {
        Self { id: id.to_owned(), automatic: None, owner: Some(action.into()) }
    }

    /// Both: what the machine does automatically and what the owner still needs to decide.
    #[must_use]
    pub fn both(id: &str, automatic: impl Into<String>, owner: impl Into<String>) -> Self {
        Self { id: id.to_owned(), automatic: Some(automatic.into()), owner: Some(owner.into()) }
    }
}

/// One derived health issue: a cause, a detail, the evidence, where to look and how to remediate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HealthIssue {
    /// Stable id such as `gate_starved` or `provider_congested`.
    pub id: String,
    pub severity: IssueSeverity,
    /// `gate`, `agents`, `planner`, `workers` or `provider`.
    pub subsystem: &'static str,
    /// The root cause in one phrase, such as "no eligible worker is online".
    pub cause: String,
    pub title: String,
    pub detail: String,
    /// The earliest timestamp the evidence rests on, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    /// Machine-readable facts, such as `queued=3` or `active_attempts=0`.
    pub evidence: Vec<String>,
    pub links: Vec<Link>,
    /// The safe automatic and/or owner-confirmed remediation, when one is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<Remediation>,
}

impl HealthIssue {
    /// A one-line remediation summary for the CLI, digest and attention list, if any.
    #[must_use]
    pub fn remediation_line(&self) -> Option<String> {
        let r = self.remediation.as_ref()?;
        let mut parts = Vec::new();
        if let Some(auto) = &r.automatic {
            parts.push(format!("automatic: {auto}"));
        }
        if let Some(owner) = &r.owner {
            parts.push(format!("owner: {owner}"));
        }
        (!parts.is_empty()).then(|| format!("[{}] {}", r.id, parts.join("; ")))
    }
}

/// The merge gate's queue, attempts and rates, from durable rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GateStats {
    pub queued: u32,
    pub checking: u32,
    pub active_attempts: u32,
    /// Configured gate parallelism.
    pub cap: u32,
    /// Effective gate concurrency: `min(cap, eligible workers x per_worker)`, 0 when not computed
    /// (old inputs).
    pub cap_effective: u32,
    /// How many ready attempts may land together (`gate_batch_size`); above 1, batching is on.
    pub batch: u32,
    /// How many attempts one worker may check at once (`gate_per_worker`).
    pub per_worker: u32,
    pub oldest_wait_ms: i64,
    pub merged_today: u32,
    pub sent_back_today: u32,
    pub merges_15m: u32,
    pub send_backs_15m: u32,
    pub holds_15m: u32,
    pub supersedes_15m: u32,
    pub merges_30m: u32,
    /// Open gate work with no active attempt past the stall threshold.
    pub stalled: bool,
}

impl GateStats {
    /// The effective cap: `cap_effective` when known, else the configured `cap`.
    #[must_use]
    pub fn effective_cap(&self) -> u32 {
        if self.cap_effective == 0 { self.cap } else { self.cap_effective }
    }
}

/// The gate's settings its health is judged by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateSetup {
    /// `gate_parallelism`.
    pub parallelism: u32,
    /// `gate_batch_size`.
    pub batch: u32,
    /// `gate_per_worker`.
    pub per_worker: u32,
    /// When the gate takes no new build work.
    pub limits: FlowLimits,
}

impl GateSetup {
    /// The gate settings of `settings`.
    #[must_use]
    pub fn of(settings: &RunSettings) -> Self {
        Self {
            parallelism: settings.gate_parallelism,
            batch: settings.gate_batch_size,
            per_worker: settings.gate_per_worker,
            limits: FlowLimits::for_settings(settings),
        }
    }
}

/// Worker agents by state, excluding the controller's own control agents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AgentStats {
    pub total: u32,
    pub idle: u32,
    pub stopped: u32,
    pub thinking: u32,
    pub tool: u32,
    pub queued: u32,
    pub paused: u32,
    pub stale_working: u32,
    pub idle_with_task: u32,
    pub orphaned_running: u32,
    /// Worker agents stored working with no task: a ghost session left behind by a race.
    pub ghost_working: u32,
}

impl AgentStats {
    /// Agents a model is answering, on a tool or queued for one.
    #[must_use]
    pub fn working(&self) -> u32 {
        self.thinking.saturating_add(self.tool).saturating_add(self.queued)
    }
}

/// Open task counts by state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WorkStats {
    pub open_tasks: u32,
    pub ready: u32,
    pub running: u32,
    pub gate: u32,
    pub sent_back: u32,
    pub paused: u32,
    pub waiting: u32,
}

/// The derived health snapshot of a run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RunHealth {
    pub overall: HealthOverall,
    pub issues: Vec<HealthIssue>,
    pub gate: GateStats,
    pub agents: AgentStats,
    pub work: WorkStats,
}

impl RunHealth {
    /// Whether nothing at warning level or worse is wrong (capacity constraints are not faults).
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.overall <= HealthOverall::Constrained
    }

    /// The issue with this stable id, if it is active.
    #[must_use]
    pub fn issue(&self, id: &str) -> Option<&HealthIssue> {
        self.issues.iter().find(|i| i.id == id)
    }
}

/// Workers able to run work right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkerCapacity {
    pub eligible: u32,
    pub slots_free: u64,
    /// Those whose disk is nearly full, with what is free on it.
    pub short_of_disk: Vec<String>,
}

impl WorkerCapacity {
    /// What `live` offers a project that leaves the workers in `exclude` alone.
    #[must_use]
    pub fn of(live: &[LiveWorker], exclude: &[String]) -> Self {
        let at_work = || live.iter().filter(|w| !w.draining);
        let short = live.iter().filter(|w| w.load.short_of_disk());
        Self {
            eligible: u32::try_from(at_work().filter(|w| !exclude.contains(&w.id)).count()).unwrap_or(u32::MAX),
            slots_free: at_work().map(|w| u64::from(w.capabilities.slots.saturating_sub(w.load.running))).sum(),
            short_of_disk: short.map(|w| format!("{}: {} GB free", w.name, w.load.disk_free_mb / 1024)).collect(),
        }
    }
}

/// Provider queue pressure, from limiter and scheduler snapshots and limiter telemetry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderPressure {
    pub waiting: u32,
    pub streams: u32,
    pub in_use: u32,
    pub longest_wait_ms: u64,
    pub turns_per_min: Option<u64>,
    /// Longest pause left on any limiter after a 429, in milliseconds.
    pub paused_ms: u64,
    /// Rate-limit events (429/529 of every kind) in the telemetry window.
    pub rate_limited_window: u64,
    /// Concurrency-limit 429s in the window.
    pub concurrency_limited_window: u64,
    /// Out-of-quota 429s in the window.
    pub quota_limited_window: u64,
    /// 529 overloads in the window.
    pub overloaded_window: u64,
    /// Accounts whose effective concurrency is below their configured cap:
    /// `account (effective/configured)`.
    pub reduced_concurrency: Vec<String>,
    /// Accounts that are paused, rate-cut or recently limited.
    pub limited_accounts: Vec<String>,
    /// Time since the last rate-limit event in the telemetry window.
    pub last_limit_ms_ago: Option<u64>,
}

impl ProviderPressure {
    /// Adds another layer of provider pressure (limiter queue and scheduler pools).
    pub fn merge(&mut self, other: &Self) {
        self.waiting = self.waiting.saturating_add(other.waiting);
        self.streams = self.streams.max(other.streams);
        self.in_use = self.in_use.max(other.in_use);
        self.longest_wait_ms = self.longest_wait_ms.max(other.longest_wait_ms);
        self.paused_ms = self.paused_ms.max(other.paused_ms);
        self.rate_limited_window = self.rate_limited_window.saturating_add(other.rate_limited_window);
        self.concurrency_limited_window =
            self.concurrency_limited_window.saturating_add(other.concurrency_limited_window);
        self.quota_limited_window = self.quota_limited_window.saturating_add(other.quota_limited_window);
        self.overloaded_window = self.overloaded_window.saturating_add(other.overloaded_window);
        for account in &other.reduced_concurrency {
            if !self.reduced_concurrency.contains(account) {
                self.reduced_concurrency.push(account.clone());
            }
        }
        for account in &other.limited_accounts {
            if !self.limited_accounts.contains(account) {
                self.limited_accounts.push(account.clone());
            }
        }
        if let Some(ago) = other.last_limit_ms_ago {
            self.last_limit_ms_ago = Some(self.last_limit_ms_ago.map_or(ago, |mine| mine.min(ago)));
        }
        if self.turns_per_min.is_none() {
            self.turns_per_min = other.turns_per_min;
        }
    }

    /// Applies adaptive-concurrency and rate-limit telemetry to the pressure snapshot.
    pub fn apply_telemetry(&mut self, telemetry: &[andaime_provider::LimitTelemetry]) {
        for t in telemetry {
            self.rate_limited_window = self.rate_limited_window.saturating_add(t.rate_limited_15m);
            self.concurrency_limited_window = self.concurrency_limited_window.saturating_add(t.concurrency_limited_15m);
            self.quota_limited_window = self.quota_limited_window.saturating_add(t.quota_limited_15m);
            self.overloaded_window = self.overloaded_window.saturating_add(t.overloaded_15m);
            if t.effective_concurrency < t.max_concurrency {
                let label = format!("{} ({}/{})", t.account, t.effective_concurrency, t.max_concurrency);
                if !self.reduced_concurrency.contains(&label) {
                    self.reduced_concurrency.push(label);
                }
            }
            if t.rate_limited_15m > 0 && !self.limited_accounts.contains(&t.account) {
                self.limited_accounts.push(t.account.clone());
            }
            if let Some(ago) = t.last_limit_ago_ms {
                self.last_limit_ms_ago = Some(self.last_limit_ms_ago.map_or(ago, |mine| mine.min(ago)));
            }
        }
    }

    fn from_limiters(limiters: &[LimiterSnapshot], turns_per_min: Option<u64>) -> Self {
        let sum = |f: fn(&LimiterSnapshot) -> u32| limiters.iter().map(f).fold(0u32, u32::saturating_add);
        let mut limited_accounts = Vec::new();
        let mut paused_ms = 0u64;
        for s in limiters {
            paused_ms = paused_ms.max(s.paused_ms);
            let recently_cut =
                s.last_cut.as_ref().is_some_and(|cut| cut.secs_ago <= PROVIDER_WINDOW_SECS && s.rps + 1e-9 < s.max_rps);
            if (s.paused_ms > 0 || recently_cut || s.rps + 1e-9 < s.max_rps) && !limited_accounts.contains(&s.provider)
            {
                limited_accounts.push(s.provider.clone());
            }
        }
        Self {
            waiting: sum(|s| s.queued_bulk.saturating_add(s.queued_control)),
            streams: sum(|s| s.max_concurrency),
            in_use: sum(|s| s.in_use),
            longest_wait_ms: 0,
            turns_per_min,
            paused_ms,
            limited_accounts,
            ..Self::default()
        }
    }
}

/// Provider pressure from the model scheduler pools.
#[must_use]
pub fn pressure_from_schedulers(schedulers: &[SchedulerSnapshot]) -> ProviderPressure {
    let mut p = ProviderPressure::default();
    for s in schedulers {
        p.waiting = p.waiting.saturating_add(u32::try_from(s.waiting.len()).unwrap_or(u32::MAX));
        p.streams = p.streams.saturating_add(s.total);
        p.in_use = p.in_use.saturating_add(s.in_use);
        p.longest_wait_ms = p.longest_wait_ms.max(s.waiting.iter().map(|w| w.waited_ms).max().unwrap_or(0));
    }
    p
}

/// Provider pressure from limiter snapshots and the current turns-per-minute rate.
#[must_use]
pub fn pressure_from_limiters(limiters: &[LimiterSnapshot], turns_per_min: Option<u64>) -> ProviderPressure {
    ProviderPressure::from_limiters(limiters, turns_per_min)
}

/// Ready tasks and the agents beside them that have nothing to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassedOver {
    pub tasks: u32,
    pub agents: u32,
    /// How long the oldest of the tasks was not touched.
    pub oldest_ms: i64,
}

impl PassedOver {
    /// An agent takes the tasks of its own cluster, so those that wait in another one are not its to take. And while
    /// the gate is `full`, nothing that has to go through it is begun, unless it is urgent. Seen live: the panel warned
    /// of 12 idle agents beside 10 ready tasks, for hours, where 61 finished pieces waited to land.
    fn of(tasks: &[TaskRow], agents: &[&AgentRow], full: bool, now: i64) -> Self {
        let mut free: HashMap<&str, u32> = HashMap::new();
        for a in agents.iter().filter(|a| a.state == AgentState::Idle && a.task_id.is_none()) {
            *free.entry(a.cluster.as_str()).or_default() += 1;
        }
        let may = |t: &TaskRow| !full || !gate_bound(t) || urgent(t);
        let waits =
            || tasks.iter().filter(|t| t.state == TaskState::Ready && may(t) && free.contains_key(t.cluster.as_str()));
        let clusters: HashSet<&str> = waits().map(|t| t.cluster.as_str()).collect();
        Self {
            tasks: u32::try_from(waits().count()).unwrap_or(u32::MAX),
            agents: clusters.iter().filter_map(|c| free.get(c)).fold(0u32, |n, free| n.saturating_add(*free)),
            oldest_ms: waits().map(|t| now.saturating_sub(t.updated_at)).max().unwrap_or(0).max(0),
        }
    }
}

/// What the gate's groups failed on since anything landed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standstill {
    /// For how long nothing landed.
    pub ms: i64,
    pub groups: u32,
    /// The tests that more than one of them failed on, most of them first, as a report names them.
    pub tests: Vec<(String, u32)>,
}

impl Standstill {
    /// From when something last landed, and when and why groups failed since.
    fn of(landed: Option<i64>, failed: &[(i64, String)], now: i64) -> Option<Self> {
        let since = landed.or_else(|| failed.iter().map(|(at, _)| *at).min())?;
        let ms = now.saturating_sub(since);
        if ms < GATE_STANDSTILL_MS || failed.len() < GATE_STANDSTILL_GROUPS {
            return None;
        }
        let mut named: BTreeMap<String, (String, u32)> = BTreeMap::new();
        for (name, line) in failed.iter().flat_map(|(_, why)| crate::run::gate::reported(why)) {
            let (known, times) = named.entry(name).or_insert_with(|| (line.clone(), 0));
            *times = times.saturating_add(1);
            if known.contains('#') {
                *known = line;
            }
        }
        let mut tests: Vec<(String, u32)> = named.into_values().filter(|(_, times)| *times > 1).collect();
        tests.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        tests.truncate(GATE_STANDSTILL_TESTS);
        Some(Self { ms, groups: u32::try_from(failed.len()).unwrap_or(u32::MAX), tests })
    }

    /// `12 of them on "FAIL: tests/a.py (exit 1)"` for each test.
    fn named(&self) -> String {
        let each: Vec<String> = self.tests.iter().map(|(test, n)| format!("{n} of them on \"{test}\"")).collect();
        if each.is_empty() { "each on something else".into() } else { each.join(", ") }
    }
}

/// Facts and counts the pure [`assess`] reads.
#[derive(Clone, Debug, Default)]
pub struct HealthInputs {
    pub now: i64,
    pub paused: bool,
    pub done: bool,
    /// Outcomes steer the run: they ask for the work, and `idle` says when agents without any are a fault.
    pub steered: bool,
    /// Too many agents are free for too long though there is something to do: who works, why not more,
    /// and since when.
    pub idle: Option<(Seats, i64)>,
    pub gate: GateStats,
    /// When the oldest open gate entry entered the gate.
    pub gate_oldest_at: Option<i64>,
    /// The gate takes no new build work now.
    pub gate_full: bool,
    /// Oldest `checking` gate entry with no active attempt: `(task, waited ms)`.
    pub stuck_checking: Option<(String, i64)>,
    /// The task with the most send-backs, holds or supersedes in the window: `(task, count)`.
    pub task_loop: Option<(String, u32)>,
    /// Groups are checked, and none lands.
    pub standstill: Option<Standstill>,
    pub agents: AgentStats,
    pub work: WorkStats,
    /// The tasks that an agent without one could take and does not, by its cluster.
    pub passed_over: PassedOver,
    /// Those of the idle agents that came on top of the team, for a burst of work or by the owner's hand:
    /// they are there for more work, and it is no fault that there is none.
    pub spare: u32,
    pub stale_oldest_at: Option<i64>,
    pub idle_with_task_sample: Vec<String>,
    pub stale_sample: Vec<String>,
    pub orphaned_sample: Vec<String>,
    pub ghost_sample: Vec<String>,
    pub last_task_change_ms: i64,
    pub feeder_asks_15m: u32,
    pub exec_failures_15m: u32,
    /// All tool calls of the window, those that failed included.
    pub execs_15m: u32,
    /// Bad turns of every agent in the 15-minute window: total, Lazy and Truncated.
    pub bad_turns_15m: u32,
    pub lazy_turns_15m: u32,
    pub truncated_turns_15m: u32,
    pub workers: WorkerCapacity,
    pub provider: ProviderPressure,
}

/// A short human duration such as `45s`, `12m05s` or `2h10m`.
#[must_use]
pub fn how_long_ms(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn sample_list(sample: &[String], max: usize) -> String {
    let mut out = sample.iter().take(max).cloned().collect::<Vec<_>>().join(", ");
    if sample.len() > max {
        out.push_str(&format!(", and {} more", sample.len() - max));
    }
    out
}

/// More than half of the agents are free though there is something to do.
fn seats_issue(seats: &Seats, since: i64, now: i64) -> HealthIssue {
    health_issue(
        IDLE_NO_WORK,
        IssueSeverity::Warn,
        "agents",
        "there is something to do and most agents do nothing",
        "Most agents have nothing to do",
        format!(
            "{} of {} agents have been free for {}: {}.",
            seats.free,
            seats.total,
            how_long_ms(now.saturating_sub(since)),
            seats.why
        ),
        Some(since),
        vec![format!("free_agents={}", seats.free), format!("agents={}", seats.total)],
        Some(("Open agents", "/agents")),
        Some(Remediation::both(
            "find_what_holds_the_work_up",
            "the outcomes hand out the next work by themselves, and the critic goes on with what is finished.",
            "look for what holds it up: a paused cluster, a worker that is away, a task that hangs.",
        )),
    )
}

#[allow(clippy::too_many_arguments)]
fn health_issue(
    id: &str,
    severity: IssueSeverity,
    subsystem: &'static str,
    cause: &str,
    title: impl Into<String>,
    detail: impl Into<String>,
    since_ms: Option<i64>,
    evidence: Vec<String>,
    link: Option<(&'static str, &str)>,
    remediation: Option<Remediation>,
) -> HealthIssue {
    HealthIssue {
        id: id.to_owned(),
        severity,
        subsystem,
        cause: cause.to_owned(),
        title: title.into(),
        detail: detail.into(),
        since_ms,
        evidence,
        links: link.map(|(label, href)| vec![Link { label, href: href.to_owned() }]).unwrap_or_default(),
        remediation,
    }
}

/// Derives the run health from durable facts and injected thresholds. Pure: the clock and all
/// counts come in through [`HealthInputs`].
#[must_use]
pub fn assess(inputs: &HealthInputs) -> RunHealth {
    let gate = inputs.gate;
    let mut issues: Vec<HealthIssue> = Vec::new();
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
    if !inputs.paused && !inputs.done {
        let gate_evidence = vec![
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
        ];
        if open_gate > 0 && gate.active_attempts == 0 {
            if inputs.workers.eligible == 0 {
                if gate.oldest_wait_ms >= GATE_NO_WORKER_AFTER_MS {
                    let severity = if gate.oldest_wait_ms >= GATE_NO_WORKER_BAD_WAIT_MS {
                        IssueSeverity::Bad
                    } else {
                        IssueSeverity::Warn
                    };
                    issues.push(health_issue(
                        "gate_no_worker",
                        severity,
                        "workers",
                        "no eligible worker can run the merge gate",
                        "No worker can run the merge gate",
                        format!(
                            "{open_gate} gate entries wait ({} queued, {} checking; oldest {oldest}) and no eligible \
                             worker is online ({rates}).",
                            gate.queued, gate.checking
                        ),
                        inputs.gate_oldest_at,
                        gate_evidence.clone(),
                        Some(("Open fleet", "/fleet")),
                        Some(Remediation::owner(
                            "fleet_add_gate_worker",
                            "Open Fleet and enroll or undrain a gate-capable worker.",
                        )),
                    ));
                }
            } else if gate.oldest_wait_ms >= GATE_STARVED_AFTER_MS {
                let severity = if gate.oldest_wait_ms >= GATE_STARVED_BAD_WAIT_MS || gate.queued > cap {
                    IssueSeverity::Bad
                } else {
                    IssueSeverity::Warn
                };
                issues.push(health_issue(
                    "gate_starved",
                    severity,
                    "gate",
                    "open gate entries with no active attempt",
                    "The merge gate is stalled",
                    format!(
                        "{} gate entries wait ({} queued, {} checking) with 0 of {} attempts active; {} eligible \
                         worker(s) with {} slots free; oldest wait {oldest} ({rates}).",
                        open_gate, gate.queued, gate.checking, cap, inputs.workers.eligible, inputs.workers.slots_free
                    ),
                    inputs.gate_oldest_at,
                    gate_evidence.clone(),
                    Some(("Open tasks", "/tasks")),
                    Some(Remediation::both(
                        "gate_release_attempts",
                        "the gate tries again to claim what waits, and lands what is ready, at each look.",
                        "check a gate-capable worker is online and undrained on Fleet; if the queue stays stuck, \
                         restart the controller.",
                    )),
                ));
            }
        }
        if let Some((task, wait)) = &inputs.stuck_checking
            && *wait >= GATE_STUCK_CHECK_MS
        {
            issues.push(health_issue(
                "gate_stuck_checking",
                IssueSeverity::Warn,
                "gate",
                "gate entry checking with no active attempt",
                format!("Gate entry {task} is stuck checking"),
                format!("{task} has been checking for {} with no active attempt.", how_long_ms(*wait)),
                inputs.now.checked_sub(*wait),
                vec![
                    format!("task={task}"),
                    format!("wait_ms={wait}"),
                    format!("active_attempts={}", gate.active_attempts),
                ],
                Some(("Open tasks", "/tasks")),
                Some(Remediation::owner(
                    "gate_cancel_stale_attempt",
                    "Open the task and its gate attempt; cancel the stale attempt so the task re-enters the queue.",
                )),
            ));
        }
        if let Some(still) = &inputs.standstill {
            issues.push(health_issue(
                "gate_standstill",
                if still.ms >= GATE_STANDSTILL_BAD_MS { IssueSeverity::Bad } else { IssueSeverity::Warn },
                "gate",
                "all groups of changes fail",
                "Nothing lands any more".to_owned(),
                format!(
                    "Nothing has landed for {}: {} groups of changes were checked since, and all failed, {}.",
                    how_long_ms(still.ms),
                    still.groups,
                    still.named()
                ),
                inputs.now.checked_sub(still.ms),
                vec![format!("standstill_ms={}", still.ms), format!("failed_groups={}", still.groups)],
                Some(("Open tasks", "/tasks")),
                Some(Remediation::both(
                    "gate_mend_what_all_fail_on",
                    "a test that fails with everybody's work gets a task that repairs it, and is excused until then.",
                    "a test that most groups fail on is hardly the fault of each change. See to it that one task repairs \
                     it, before everything else: add one if none is open, or raise its priority. Do not send the \
                     changes back for it.",
                )),
            ));
        }
        let backlog_limit = GATE_BACKLOG_FLOOR.max(GATE_BACKLOG_PER_SLOT.saturating_mul(cap));
        // With nothing in line, what is there is being checked: that is slow at worst, no backlog.
        let waits_too_long =
            gate.oldest_wait_ms >= if gate.queued > 0 { GATE_BACKLOG_WAIT_MS } else { GATE_SLOW_CHECK_MS };
        if open_gate > 0 && (gate.queued > backlog_limit || waits_too_long) {
            issues.push(health_issue(
                "gate_backlog",
                IssueSeverity::Warn,
                "gate",
                "gate queue exceeds effective capacity",
                if gate.queued > 0 { "The merge gate has a backlog" } else { "The merge gate is slow" },
                format!(
                    "{open_gate} gate entries wait ({} queued, {} checking; {} of {} attempts active; oldest \
                     {oldest}); {rates}.",
                    gate.queued, gate.checking, gate.active_attempts, cap
                ),
                inputs.gate_oldest_at,
                gate_evidence.clone(),
                Some(("Open tasks", "/tasks")),
                Some(Remediation::both(
                    "increase_gate_capacity",
                    "everything that passed lands together after one more run of the checks, and no new build \
                     work starts over the gate's cap.",
                    // Past what the workers can check at once, more parallelism does nothing.
                    if cap_configured < inputs.workers.eligible.saturating_mul(gate.per_worker.max(1)) {
                        format!(
                            "raise gate_parallelism (now {cap_configured}; {} workers check {} each at once), or add a \
                             gate-capable worker.",
                            inputs.workers.eligible,
                            gate.per_worker.max(1)
                        )
                    } else {
                        format!(
                            "add or undrain a gate-capable worker, or raise gate_per_worker if workers have cores to \
                             spare: more gate parallelism alone changes nothing (configured {cap_configured}, \
                             effective {cap})."
                        )
                    },
                )),
            ));
        }
        if let Some((task, n)) = &inputs.task_loop
            && *n >= GATE_TASK_LOOP
        {
            issues.push(health_issue(
                "gate_task_loop",
                IssueSeverity::Warn,
                "gate",
                "task repeatedly sent back, held or superseded",
                format!("Task {task} is looping through the gate"),
                format!(
                    "{task} was sent back, held or superseded {n} times in the last {} minutes ({rates}).",
                    GATE_RATE_WINDOW_MS / MINUTE_MS
                ),
                None,
                vec![format!("task={task}"), format!("loops={n}")],
                Some(("Open tasks", "/tasks")),
                Some(Remediation::owner(
                    "gate_inspect_task_loop",
                    "open the task's history, fix its packet or contract, and reissue it once the cause is clear.",
                )),
            ));
        }
        if gate.send_backs_15m.saturating_add(gate.holds_15m) >= GATE_SEND_BACK_STORM {
            issues.push(health_issue(
                "gate_sendback_storm",
                IssueSeverity::Warn,
                "gate",
                "many gate send-backs and holds in the window",
                "Gate send-backs are storming",
                format!(
                    "{} send-backs and {} holds in the last {} minutes ({rates}).",
                    gate.send_backs_15m,
                    gate.holds_15m,
                    GATE_RATE_WINDOW_MS / MINUTE_MS
                ),
                None,
                gate_evidence.clone(),
                Some(("Open tasks", "/tasks")),
                Some(Remediation::both(
                    "gate_review_sendbacks",
                    "the overseer reviews the gate send-backs on its next pass.",
                    "open Tasks, group the send-backs by cause and repair the packet or baseline before reissuing.",
                )),
            ));
        }
        if gate.supersedes_15m >= GATE_SUPERSEDE_STORM && gate.supersedes_15m > gate.merges_15m {
            issues.push(health_issue(
                "gate_supersede_storm",
                IssueSeverity::Warn,
                "gate",
                if gate.batch > 1 {
                    "attempts end before they get a verdict"
                } else {
                    "main moved while attempts waited on an old base"
                },
                "Gate attempts are being superseded repeatedly",
                format!(
                    "{} gate attempts were superseded in the last {} minutes ({rates}).",
                    gate.supersedes_15m,
                    GATE_RATE_WINDOW_MS / MINUTE_MS
                ),
                None,
                gate_evidence.clone(),
                Some(("Open tasks", "/tasks")),
                Some(if gate.batch > 1 {
                    // A landing costs no other attempt its checks here, so something else does.
                    Remediation::both(
                        "gate_superseded_causes",
                        "each of them starts again by itself.",
                        "open the tasks in the gate for the reason: a worker that goes away, branches that move after \
                         finish, or commits on main that are not from this run.",
                    )
                } else {
                    Remediation::owner(
                        "gate_batch_on_base",
                        "set gate_batch_size above 1: then what passed stays passed when another task lands first.",
                    )
                }),
            ));
        }
        let PassedOver { tasks, agents, oldest_ms } = inputs.passed_over;
        if tasks > 0 && agents > 0 && oldest_ms >= IDLE_RUNNABLE_AFTER_MS {
            issues.push(health_issue(
                "idle_runnable",
                IssueSeverity::Warn,
                "agents",
                "ready tasks are not picked up by idle agents",
                "Idle agents are not taking ready work",
                format!(
                    "{agents} idle agents while {tasks} ready tasks wait (oldest ready task untouched for {}).",
                    how_long_ms(oldest_ms)
                ),
                inputs.now.checked_sub(oldest_ms),
                vec![
                    format!("idle_agents={agents}"),
                    format!("ready_tasks={tasks}"),
                    format!("oldest_ready_wait_ms={oldest_ms}"),
                ],
                Some(("Open agents", "/agents")),
                Some(Remediation::both(
                    "dispatch_ready_work",
                    "the dispatcher retries placing ready work each tick and the watch auto-retries paused agents \
                     after their cooldown.",
                    "check leases, excluded workers and paused builders on Agents and Tasks.",
                )),
            ));
        }
        let team = inputs.agents.total.saturating_sub(inputs.spare).max(1);
        let team_idle = inputs.agents.idle.saturating_sub(inputs.spare);
        let mostly_idle = team_idle >= IDLE_BEHIND_GATE_MIN && team_idle.saturating_mul(2) >= team;
        // A few entries in the gate do not hold up a crowd: then it is work that is missing.
        let held_up = inputs.gate_full || inputs.work.gate.saturating_mul(2) >= team_idle;
        if let Some((seats, since)) = &inputs.idle {
            issues.push(seats_issue(seats, *since, inputs.now));
        }
        let behind_gate = open_gate > 0 && gate.oldest_wait_ms >= IDLE_BEHIND_GATE_AFTER_MS;
        if behind_gate && mostly_idle && held_up && !inputs.steered {
            issues.push(health_issue(
                "idle_behind_gate",
                IssueSeverity::Warn,
                "agents",
                "the gate backlog leaves builders idle",
                "Most agents are idle behind the gate",
                format!(
                    "{} of {} agents are idle while {} gate entries wait (oldest {oldest}); {rates}.",
                    inputs.agents.idle, inputs.agents.total, open_gate
                ),
                inputs.gate_oldest_at,
                vec![
                    format!("idle_agents={}", inputs.agents.idle),
                    format!("agents={}", inputs.agents.total),
                    format!("gate_open={open_gate}"),
                    format!("oldest_wait_ms={}", gate.oldest_wait_ms),
                ],
                Some(("Open agents", "/agents")),
                Some(Remediation::both(
                    "increase_gate_capacity",
                    "what passed lands together, several tasks for one run of the checks, and no new build work \
                     starts over the gate's cap.",
                    "if it stays like this for hours, add a gate-capable worker or make the project's checks faster: \
                     each task takes at least one run of them.",
                )),
            ));
        }
        if mostly_idle && !held_up && inputs.work.ready == 0 && !inputs.steered {
            issues.push(health_issue(
                IDLE_NO_WORK,
                IssueSeverity::Constrained,
                "agents",
                "no task is ready for the idle agents",
                "Most agents have no task",
                format!(
                    "{} of {} agents are idle: no task is ready for them ({} running, {} in the gate, {} waiting for \
                     others).",
                    inputs.agents.idle, inputs.agents.total, inputs.work.running, inputs.work.gate, inputs.work.waiting
                ),
                None,
                vec![format!("idle_agents={}", inputs.agents.idle), format!("agents={}", inputs.agents.total)],
                Some(("Open tasks", "/tasks")),
                Some(Remediation::both(
                    "plan_more_work",
                    "a planner looks every few minutes for work the goal still needs, and adds research only when a \
                     task or a decision asks for it.",
                    "add tasks, widen the goal, or run fewer agents.",
                )),
            ));
        }
        if inputs.agents.stale_working > 0 {
            let who = if inputs.stale_sample.is_empty() {
                String::new()
            } else {
                format!(" ({})", sample_list(&inputs.stale_sample, 3))
            };
            issues.push(health_issue(
                "agent_stale",
                IssueSeverity::Warn,
                "agents",
                "stored working with no stored activity",
                format!("{} agents are stored working with no activity", inputs.agents.stale_working),
                format!(
                    "{} agent(s) are stored as thinking, on a tool or queued but have had no turn or activity for \
                     over {} minutes{who}.",
                    inputs.agents.stale_working,
                    AGENT_STALE_MS / MINUTE_MS
                ),
                inputs.stale_oldest_at,
                vec![
                    format!("stale_working={}", inputs.agents.stale_working),
                    format!("threshold_ms={AGENT_STALE_MS}"),
                ],
                Some(("Open agents", "/agents")),
                Some(Remediation::both(
                    "watch_stale_agent",
                    "the watch flags the agent and auto-retries a paused session after its cooldown; repeated \
                     identical tool errors park it.",
                    "stop or message the agent on Agents if it stays stale.",
                )),
            ));
        }
        if inputs.agents.idle_with_task > 0 {
            let who = if inputs.idle_with_task_sample.is_empty() {
                String::new()
            } else {
                format!(": {}", sample_list(&inputs.idle_with_task_sample, 3))
            };
            issues.push(health_issue(
                "agent_idle_with_task",
                IssueSeverity::Warn,
                "agents",
                "an idle agent still holds a task",
                format!("{} idle agents still hold a task", inputs.agents.idle_with_task),
                format!(
                    "{} agent(s) are idle while still holding a task for over {} minutes{who}.",
                    inputs.agents.idle_with_task,
                    AGENT_IDLE_WITH_TASK_MS / MINUTE_MS
                ),
                None,
                vec![
                    format!("idle_with_task={}", inputs.agents.idle_with_task),
                    format!("threshold_ms={AGENT_IDLE_WITH_TASK_MS}"),
                ],
                Some(("Open agents", "/agents")),
                Some(Remediation::owner(
                    "agent_release_idle_holder",
                    "release or stop the idle holder on Agents so the task returns to the queue.",
                )),
            ));
        }
        if inputs.agents.orphaned_running > 0 {
            let who = if inputs.orphaned_sample.is_empty() {
                String::new()
            } else {
                format!(": {}", sample_list(&inputs.orphaned_sample, 3))
            };
            issues.push(health_issue(
                "task_orphaned",
                IssueSeverity::Warn,
                "agents",
                "no agent holds a running task",
                format!("{} running tasks have no active owner", inputs.agents.orphaned_running),
                format!(
                    "{} running task(s) have no agent, or one that works on another task{who}.",
                    inputs.agents.orphaned_running
                ),
                None,
                vec![format!("orphaned_running={}", inputs.agents.orphaned_running)],
                Some(("Open tasks", "/tasks")),
                Some(Remediation::owner(
                    "task_reassign_orphaned",
                    "reassign the orphaned task on Tasks or return it to ready.",
                )),
            ));
        }
        if inputs.agents.ghost_working > 0 {
            let who = if inputs.ghost_sample.is_empty() {
                String::new()
            } else {
                format!(": {}", sample_list(&inputs.ghost_sample, 3))
            };
            issues.push(health_issue(
                "agent_ghost",
                IssueSeverity::Warn,
                "agents",
                "a worker agent is stored working with no task (ghost session)",
                format!("{} worker agents are working with no task", inputs.agents.ghost_working),
                format!(
                    "{} worker agent(s) are stored as thinking, on a tool or queued without holding a task{who}.",
                    inputs.agents.ghost_working
                ),
                None,
                vec![format!("ghost_working={}", inputs.agents.ghost_working)],
                Some(("Open agents", "/agents")),
                Some(Remediation::both(
                    "watch_ghost_session",
                    "the watch flags the ghost session and the session parks after repeated identical tool errors.",
                    "stop the agent on Agents if it stays alive without a task.",
                )),
            ));
        }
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
                vec![
                    format!("exec_failures_15m={}", inputs.exec_failures_15m),
                    format!("execs_15m={}", inputs.execs_15m),
                ],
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
        if inputs.lazy_turns_15m.saturating_add(inputs.truncated_turns_15m) >= PROVIDER_BAD_TURN_STORM {
            issues.push(health_issue(
                "bad_turn_storm",
                IssueSeverity::Warn,
                "agents",
                "repeated Lazy/Truncated model answers",
                "Models are producing repeated bad turns",
                format!(
                    "{} lazy (text without a tool call) and {} cut-off bad turns across agents in the last {} \
                     minutes ({} bad turns in all).",
                    inputs.lazy_turns_15m,
                    inputs.truncated_turns_15m,
                    GATE_RATE_WINDOW_MS / MINUTE_MS,
                    inputs.bad_turns_15m
                ),
                None,
                vec![
                    format!("lazy_turns_15m={}", inputs.lazy_turns_15m),
                    format!("truncated_turns_15m={}", inputs.truncated_turns_15m),
                    format!("bad_turns_15m={}", inputs.bad_turns_15m),
                ],
                Some(("Open providers", "/providers")),
                Some(Remediation::both(
                    "session_route_failover",
                    "sessions retry a lazy turn with a forced tool call, switch routes after three turns and park \
                     with a clear reason; watchdogs flag looping agents.",
                    "check the bad-turn mix on Providers and move a role to a steadier model if it persists.",
                )),
            ));
        }
    }
    let p = &inputs.provider;
    let mild_limit = p.rate_limited_window >= PROVIDER_RATE_LIMIT_STORM
        || p.concurrency_limited_window >= PROVIDER_CONCURRENCY_LIMITS
        || p.quota_limited_window > 0
        || p.overloaded_window >= PROVIDER_CONCURRENCY_LIMITS
        || !p.reduced_concurrency.is_empty();
    if mild_limit || !p.limited_accounts.is_empty() {
        // A provider that says "so many at once" is used to the full: what it turns away takes the next place that
        // gets free. That is the pace there is and no fault. Where nothing gets through at all, the line stalls.
        let severity = if p.quota_limited_window > 0 {
            IssueSeverity::Bad
        } else if p.overloaded_window >= PROVIDER_CONCURRENCY_LIMITS {
            IssueSeverity::Warn
        } else {
            IssueSeverity::Constrained
        };
        let mut parts = vec![format!(
            "{} rate-limit event(s) in the last {} minutes",
            p.rate_limited_window,
            GATE_RATE_WINDOW_MS / MINUTE_MS
        )];
        if p.concurrency_limited_window > 0 {
            parts.push(format!("{} concurrency", p.concurrency_limited_window));
        }
        if p.quota_limited_window > 0 {
            parts.push(format!("{} quota", p.quota_limited_window));
        }
        if p.overloaded_window > 0 {
            parts.push(format!("{} overloaded", p.overloaded_window));
        }
        if !p.reduced_concurrency.is_empty() {
            parts.push(format!("effective concurrency reduced for {}", p.reduced_concurrency.join(", ")));
        }
        if !p.limited_accounts.is_empty() {
            parts.push(format!("paused or rate-cut accounts: {}", p.limited_accounts.join(", ")));
        }
        if p.paused_ms > 0 {
            parts.push(format!("paused {}", how_long_ms(i64::try_from(p.paused_ms).unwrap_or(i64::MAX))));
        }
        let since = p.last_limit_ms_ago.and_then(|ago| inputs.now.checked_sub(i64::try_from(ago).unwrap_or(i64::MAX)));
        issues.push(health_issue(
            "provider_rate_limited",
            severity,
            "provider",
            "provider rate or concurrency limits (429/529)",
            "Provider accounts are being rate limited",
            format!("{}.", parts.join("; ")),
            since,
            vec![
                format!("rate_limited_15m={}", p.rate_limited_window),
                format!("concurrency_limited_15m={}", p.concurrency_limited_window),
                format!("quota_limited_15m={}", p.quota_limited_window),
                format!("overloaded_15m={}", p.overloaded_window),
                format!("paused_ms={}", p.paused_ms),
                format!("reduced_accounts={}", p.reduced_concurrency.join(",")),
                format!("limited_accounts={}", p.limited_accounts.join(",")),
                format!(
                    "last_limit_ms_ago={}",
                    p.last_limit_ms_ago.map_or_else(|| "none".to_owned(), |v| v.to_string())
                ),
            ],
            Some(("Open providers", "/providers")),
            Some(Remediation::both(
                "provider_adaptive_concurrency",
                "the limiter lowers each account's effective concurrency to the provider's stated limit, cools \
                 the route and fails sessions over to another route.",
                "check the provider's shared-account quota; lower the account's configured max_concurrency or move \
                 a role to another provider.",
            )),
        ));
    }
    if inputs.provider.waiting > 0
        && (inputs.provider.streams == 0
            || inputs.provider.waiting >= inputs.provider.streams
            || inputs.provider.longest_wait_ms >= PROVIDER_QUEUE_STALL_MS)
    {
        let since = (inputs.provider.longest_wait_ms > 0)
            .then(|| inputs.now.saturating_sub(i64::try_from(inputs.provider.longest_wait_ms).unwrap_or(i64::MAX)));
        let moving = inputs.provider.in_use > 0 || inputs.provider.turns_per_min.is_some_and(|t| t > 0);
        let evidence = vec![
            format!("waiting={}", inputs.provider.waiting),
            format!("streams={}", inputs.provider.streams),
            format!("in_use={}", inputs.provider.in_use),
            format!("longest_wait_ms={}", inputs.provider.longest_wait_ms),
        ];
        if !moving && inputs.provider.longest_wait_ms >= PROVIDER_QUEUE_STALL_MS {
            issues.push(health_issue(
                "provider_stalled",
                IssueSeverity::Warn,
                "provider",
                "provider queue with no active requests",
                "The provider queue is stalled",
                format!(
                    "{} turns wait for the provider, none is in use and the longest wait is {} (turns/min {}).",
                    inputs.provider.waiting,
                    how_long_ms(i64::try_from(inputs.provider.longest_wait_ms).unwrap_or(i64::MAX)),
                    inputs.provider.turns_per_min.unwrap_or(0)
                ),
                since,
                evidence,
                Some(("Open providers", "/providers")),
                Some(Remediation::both(
                    "provider_check_queue",
                    "route selection skips cooled or paused routes and retries once the limiter pause ends.",
                    "open Providers and check the limiter pause, breaker and account quota.",
                )),
            ));
        } else {
            let rate = inputs.provider.turns_per_min.map_or_else(String::new, |t| format!(", {t} turns/min"));
            issues.push(health_issue(
                "provider_congested",
                IssueSeverity::Constrained,
                "provider",
                "all provider streams are busy",
                "The provider queue is waiting",
                format!(
                    "{} turns wait for provider capacity ({} of {} streams in use, longest wait {}{rate}).",
                    inputs.provider.waiting,
                    inputs.provider.in_use,
                    inputs.provider.streams,
                    how_long_ms(i64::try_from(inputs.provider.longest_wait_ms).unwrap_or(i64::MAX))
                ),
                since,
                evidence,
                Some(("Open providers", "/providers")),
                Some(Remediation::both(
                    "provider_wait",
                    "the scheduler queues turns by priority and ages waiting turns so none starves.",
                    "open Providers if waits keep growing; reduce agent concurrency or add streams.",
                )),
            ));
        }
    }
    issues.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| a.id.cmp(&b.id)));
    let overall = issues.first().map_or(HealthOverall::Ok, |i| match i.severity {
        IssueSeverity::Constrained => HealthOverall::Constrained,
        IssueSeverity::Warn => HealthOverall::Warn,
        IssueSeverity::Bad => HealthOverall::Bad,
    });
    let mut gate = gate;
    gate.stalled = issues.iter().any(|i| matches!(i.id.as_str(), "gate_starved" | "gate_no_worker"));
    RunHealth { overall, issues, gate, agents: inputs.agents, work: inputs.work }
}

/// How the gate's attempts of the last minutes ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct GateRates {
    merges_15m: u32,
    send_backs_15m: u32,
    holds_15m: u32,
    supersedes_15m: u32,
    merges_30m: u32,
    /// The task whose attempts ended without a merge most often in the 15 minutes, and how often.
    task_loop: Option<(String, u32)>,
}

/// The longest any of [`GateRates`] looks back.
const GATE_RATES_LOOK_BACK_MS: i64 = NO_PROGRESS_MS;

/// Counts `attempts` at `now`; those that ended before [`GATE_RATES_LOOK_BACK_MS`] change nothing.
fn gate_rates(attempts: &[EndedAttempt], now: i64) -> GateRates {
    let window_15 = now - GATE_RATE_WINDOW_MS;
    let window_30 = now - GATE_RATES_LOOK_BACK_MS;
    let mut rates = GateRates::default();
    let mut loops: HashMap<&str, u32> = HashMap::new();
    for a in attempts {
        if a.state == AttemptState::Merged {
            if a.ended_at >= window_15 {
                rates.merges_15m = rates.merges_15m.saturating_add(1);
            }
            if a.ended_at >= window_30 {
                rates.merges_30m = rates.merges_30m.saturating_add(1);
            }
            continue;
        }
        if a.ended_at < window_15 {
            continue;
        }
        let count = match a.state {
            AttemptState::SentBack => &mut rates.send_backs_15m,
            AttemptState::Held => &mut rates.holds_15m,
            AttemptState::Superseded => &mut rates.supersedes_15m,
            _ => continue,
        };
        *count = count.saturating_add(1);
        let n = loops.entry(a.task_id.as_str()).or_default();
        *n = n.saturating_add(1);
    }
    rates.task_loop = loops.into_iter().max_by_key(|(task, n)| (*n, *task)).map(|(t, n)| (t.to_owned(), n));
    rates
}

/// Loads the durable rows and derives the run health at `now`.
///
/// # Errors
/// The store read failed.
pub async fn load_run_health(
    store: &Store,
    run_id: i64,
    setup: GateSetup,
    workers: WorkerCapacity,
    provider: &ProviderPressure,
    now: i64,
) -> Result<RunHealth, StoreError> {
    let run = store.run_by_id(run_id).await?;
    let tasks = store.open_tasks(run_id).await?;
    let agents = store.agents(run_id).await?;
    let rows = RunRows { run_id, run: run.as_ref(), open_tasks: &tasks, agents: &agents };
    run_health(store, rows, setup, workers, provider, now).await
}

/// The rows of a run its health is derived from that a caller may have read already.
#[derive(Clone, Copy)]
struct RunRows<'a> {
    run_id: i64,
    run: Option<&'a RunRow>,
    /// Merged and replaced tasks say nothing about how the run is doing, and are nearly all of
    /// them.
    open_tasks: &'a [TaskRow],
    agents: &'a [AgentRow],
}

/// [`load_run_health`] from `rows`, reading only what they do not hold.
async fn run_health(
    store: &Store,
    rows: RunRows<'_>,
    setup: GateSetup,
    workers: WorkerCapacity,
    provider: &ProviderPressure,
    now: i64,
) -> Result<RunHealth, StoreError> {
    let RunRows { run_id, run, open_tasks: tasks, agents } = rows;
    let paused = run.is_some_and(|r| r.paused);
    let done = run.is_some_and(|r| r.done_at.is_some());
    let steered = async {
        match run {
            Some(r) => has_outcomes(store, &r.project).await,
            None => Ok(false),
        }
    };
    let today = now - now.rem_euclid(DAY_MS);
    let cutoff = now - GATE_RATE_WINDOW_MS;
    let (steered, mut gate_open, active_attempts, ended, (merged_today, sent_back_today)) = try_join!(
        steered,
        store.gate_open_entries(run_id),
        store.active_gate_attempts(run_id),
        store.attempts_ended_since(run_id, now - GATE_RATES_LOOK_BACK_MS),
        store.gate_counts(run_id, today),
    )?;
    let (landed, failed) = store.failed_since_landing(run_id, now - GATE_STANDSTILL_LOOK_BACK_MS).await?;
    let (exec_failures, execs_15m, bad_turns, feeder_asks_15m) = try_join!(
        store.event_counts("exec", cutoff),
        store.exec_count(cutoff),
        store.run_bad_turn_counts(run_id, cutoff),
        store.notable_events_titled("plan", cutoff, crate::run::feed::ASKED_FOR_BUILDS),
    )?;
    // What waits for the piece it builds on is not the gate's to check yet.
    gate_open.retain(|g| !tasks.iter().any(|t| t.id == g.task_id && ahead::waits(t, tasks)));

    let queued = u32::try_from(gate_open.iter().filter(|g| g.state == GateState::Queued).count()).unwrap_or(u32::MAX);
    let checking =
        u32::try_from(gate_open.iter().filter(|g| g.state == GateState::Checking).count()).unwrap_or(u32::MAX);
    let active_gate_ids: HashSet<i64> = active_attempts.iter().map(|a| a.gate_id).collect();
    let oldest_row = gate_open.iter().min_by_key(|g| (g.entered_at, g.id));
    let oldest_wait_ms = oldest_row.map_or(0, |g| now.saturating_sub(g.entered_at).max(0));
    let gate_oldest_at = oldest_row.map(|g| g.entered_at);
    let stuck_checking = gate_open
        .iter()
        .filter(|g| g.state == GateState::Checking && !active_gate_ids.contains(&g.id))
        .map(|g| (g.task_id.clone(), now.saturating_sub(g.started_at.unwrap_or(g.entered_at)).max(0)))
        .max_by_key(|(_, wait)| *wait);

    let GateRates { merges_15m, send_backs_15m, holds_15m, supersedes_15m, merges_30m, task_loop } =
        gate_rates(&ended, now);
    let gate = GateStats {
        queued,
        checking,
        active_attempts: u32::try_from(active_attempts.len()).unwrap_or(u32::MAX),
        cap: setup.parallelism.max(1),
        // Mirrors the gate scheduler's effective cap: configured parallelism clamped to the
        // what the eligible workers can check (at least one, so an offline fleet is reported as no
        // worker).
        cap_effective: setup.parallelism.max(1).min(workers.eligible.max(1).saturating_mul(setup.per_worker.max(1))),
        batch: setup.batch.max(1),
        per_worker: setup.per_worker.max(1),
        oldest_wait_ms,
        merged_today,
        sent_back_today,
        merges_15m,
        send_backs_15m,
        holds_15m,
        supersedes_15m,
        merges_30m,
        stalled: false,
    };

    let worker_agents: Vec<&AgentRow> = agents.iter().filter(|a| !a.is_retired()).collect();
    let count_agents = |state: AgentState| {
        u32::try_from(worker_agents.iter().filter(|a| a.state == state).count()).unwrap_or(u32::MAX)
    };
    let rests = |a: &AgentRow| a.state == AgentState::Idle;
    let working_states =
        |a: &&AgentRow| matches!(a.state, AgentState::Thinking | AgentState::Tool | AgentState::Queued);
    let waits_for_a_call = store.askers_of_open_execs().await?;
    let mut stale_working = 0u32;
    let mut stale_oldest_at: Option<i64> = None;
    let mut stale_sample: Vec<String> = Vec::new();
    let mut idle_with_task = 0u32;
    let mut idle_with_task_sample: Vec<String> = Vec::new();
    let mut ghost_working = 0u32;
    let mut ghost_sample: Vec<String> = Vec::new();
    for a in &worker_agents {
        let age = now.saturating_sub(a.updated_at);
        // Some calls take an hour, such as the exam of a goal's test: one that runs is what the agent waits for.
        if working_states(a) && age >= AGENT_STALE_MS && !waits_for_a_call.contains(&a.id) {
            stale_working = stale_working.saturating_add(1);
            stale_oldest_at = Some(stale_oldest_at.map_or(a.updated_at, |t| t.min(a.updated_at)));
            if stale_sample.len() < 3 {
                stale_sample.push(a.id.clone());
            }
        }
        // A worker (not a control agent of `center`) stored working with no task is a ghost
        // session: a live session left behind by a task-take or split race.
        if working_states(a) && a.task_id.is_none() && a.cluster != crate::run::control::CONTROL_CLUSTER {
            ghost_working = ghost_working.saturating_add(1);
            if ghost_sample.len() < 3 {
                ghost_sample.push(a.id.clone());
            }
        }
        // In a run that is paused each one rests with its task.
        if a.state == AgentState::Idle && a.task_id.is_some() && age >= AGENT_IDLE_WITH_TASK_MS && !paused {
            idle_with_task = idle_with_task.saturating_add(1);
            if idle_with_task_sample.len() < 3 {
                idle_with_task_sample.push(format!("{} ({})", a.id, a.task_id.as_deref().unwrap_or("?")));
            }
        }
    }
    let holders: HashSet<(&str, &str)> =
        agents.iter().filter_map(|a| Some((a.id.as_str(), a.task_id.as_deref()?))).collect();
    let mut orphaned_running = 0u32;
    let mut orphaned_sample: Vec<String> = Vec::new();
    for t in tasks {
        if t.state == TaskState::Running && now.saturating_sub(t.updated_at) >= TASK_ORPHANED_MS {
            // A paused or stopped owner still holds its task: it goes on with it when resumed.
            let held = t.owner.as_deref().is_some_and(|id| holders.contains(&(id, t.id.as_str())));
            if !held {
                orphaned_running = orphaned_running.saturating_add(1);
                if orphaned_sample.len() < 3 {
                    orphaned_sample.push(t.id.clone());
                }
            }
        }
    }
    let agents_stats = AgentStats {
        total: u32::try_from(worker_agents.len()).unwrap_or(u32::MAX),
        idle: count_agents(AgentState::Idle),
        stopped: count_agents(AgentState::Stopped),
        thinking: count_agents(AgentState::Thinking),
        tool: count_agents(AgentState::Tool),
        queued: count_agents(AgentState::Queued),
        paused: count_agents(AgentState::Paused),
        stale_working,
        idle_with_task,
        orphaned_running,
        ghost_working,
    };

    let mut work = WorkStats::default();
    let mut last_change: Option<i64> = None;
    for t in tasks {
        work.open_tasks = work.open_tasks.saturating_add(1);
        match t.state {
            TaskState::Ready => work.ready = work.ready.saturating_add(1),
            TaskState::Running => work.running = work.running.saturating_add(1),
            TaskState::Gate => work.gate = work.gate.saturating_add(1),
            TaskState::SentBack => work.sent_back = work.sent_back.saturating_add(1),
            TaskState::Paused => work.paused = work.paused.saturating_add(1),
            TaskState::Waiting => work.waiting = work.waiting.saturating_add(1),
            TaskState::Merged | TaskState::Replaced => {}
        }
        last_change = Some(last_change.map_or(t.updated_at, |at| at.max(t.updated_at)));
    }
    let last_task_change_ms = last_change.map_or(0, |at| now.saturating_sub(at).max(0));

    let exec_failures_15m = exec_failures.iter().fold(0u32, |acc, (_, n)| acc.saturating_add(*n));
    let mut bad_turns_15m = 0u32;
    let mut lazy_turns_15m = 0u32;
    let mut truncated_turns_15m = 0u32;
    for c in &bad_turns {
        bad_turns_15m = bad_turns_15m.saturating_add(c.n);
        match c.kind.as_str() {
            "lazy" => lazy_turns_15m = lazy_turns_15m.saturating_add(c.n),
            "truncated" => truncated_turns_15m = truncated_turns_15m.saturating_add(c.n),
            _ => {}
        }
    }
    let idle = if paused || done { None } else { seats::fault(store, run_id, agents, now).await? };
    let gate_full = gate_is_full(tasks, gate_open.len(), &setup.limits);
    let inputs = HealthInputs {
        now,
        paused,
        done,
        steered,
        idle,
        gate,
        gate_oldest_at,
        gate_full,
        stuck_checking,
        task_loop,
        standstill: Standstill::of(landed, &failed, now),
        agents: agents_stats,
        work,
        passed_over: PassedOver::of(tasks, &worker_agents, gate_full, now),
        spare: u32::try_from(worker_agents.iter().filter(|a| rests(a) && seats::is_spare(a)).count())
            .unwrap_or(u32::MAX),
        stale_oldest_at,
        idle_with_task_sample,
        stale_sample,
        orphaned_sample,
        ghost_sample,
        last_task_change_ms,
        feeder_asks_15m,
        exec_failures_15m,
        execs_15m,
        bad_turns_15m,
        lazy_turns_15m,
        truncated_turns_15m,
        workers,
        provider: provider.clone(),
    };
    Ok(assess(&inputs))
}

/// The live health of a run, with workers and provider pressure read from its context.
///
/// # Errors
/// The store read failed.
pub async fn health_now(ctx: &RunCtx, now: i64) -> Result<RunHealth, StoreError> {
    let workers = WorkerCapacity::of(&ctx.hub.live_workers(), &ctx.settings.exclude_workers);
    let mut provider = pressure_from_schedulers(&ctx.models.schedulers());
    provider.merge(&pressure_from_limiters(&ctx.models.limiter_snapshots(), None));
    provider.apply_telemetry(&ctx.models.limit_telemetry());
    load_run_health(&ctx.store, ctx.run_id, GateSetup::of(&ctx.settings), workers, &provider, now).await
}

/// Whether a status card's words contradict the live run facts. `None` when they do not; `Some`
/// with the facts when a claim such as "graph drained" or "gate backlog cleared" is false.
#[must_use]
pub fn status_contradicts_health(text: &str, health: &RunHealth) -> Option<String> {
    let lower = text.to_lowercase();
    let claims_clear = [
        "drained",
        "cleared",
        "is empty",
        "now empty",
        "queue empty",
        "gate empty",
        "all clear",
        "caught up",
        "no backlog",
        "nothing waiting",
        "no tasks waiting",
        "backlog is gone",
        "queue is gone",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if !claims_clear {
        return None;
    }
    let gate_open = health.gate.queued.saturating_add(health.gate.checking);
    let about_gate = lower.contains("gate") || lower.contains("queue") || lower.contains("backlog");
    if about_gate && gate_open == 0 && health.gate.active_attempts == 0 {
        return None;
    }
    let working = health.agents.working();
    if gate_open == 0 && health.gate.active_attempts == 0 && health.work.open_tasks == 0 && working == 0 {
        return None;
    }
    Some(format!(
        "{} tasks are still open ({} ready, {} running, {} in gate, {} sent back); {} agents working; gate: {} queued, \
         {} checking, {} of {} attempts active, oldest wait {}; today {} merged, {} sent back",
        health.work.open_tasks,
        health.work.ready,
        health.work.running,
        health.work.gate,
        health.work.sent_back,
        working,
        health.gate.queued,
        health.gate.checking,
        health.gate.active_attempts,
        health.gate.cap,
        how_long_ms(health.gate.oldest_wait_ms),
        health.gate.merged_today,
        health.gate.sent_back_today
    ))
}

/// Builds [`Overview`] snapshots. Keeps the last minute of limiter counters for the rates.
pub struct OverviewSource {
    config: Arc<Config>,
    store: Store,
    hub: Arc<Hub>,
    /// One per provider account.
    limiters: Vec<Arc<Limiter>>,
    /// (time ms, requests, tokens) per snapshot, for per-minute rates. Bounded by time.
    samples: Mutex<VecDeque<(i64, u64, u64)>>,
    shots: Shots,
    /// What was read of the projects' own numbers and findings.
    pub(crate) results: Results,
}

impl OverviewSource {
    #[must_use]
    pub fn new(config: Arc<Config>, store: Store, hub: Arc<Hub>, limiters: Vec<Arc<Limiter>>) -> Self {
        let (samples, shots, results) = (Mutex::new(VecDeque::new()), Shots::default(), Results::default());
        Self { config, store, hub, limiters, samples, shots, results }
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The provider limiters' snapshots now, for the status and health views.
    #[must_use]
    pub fn limiter_snapshots(&self) -> Vec<LimiterSnapshot> {
        self.limiters.iter().map(|l| l.snapshot()).collect()
    }

    /// The Overview as of now; `spend` is the budgeted accounts' day, which the desk's rules read.
    ///
    /// # Errors
    /// The store failed.
    pub async fn snapshot(&self, signed_in: &'static str, spend: Vec<Spend>) -> Result<Overview, StoreError> {
        let legacy = self.config.legacy_project_config();
        self.snapshot_for(&legacy, signed_in, spend).await
    }

    /// The Overview of `project` as of now, whole: [`Overview::with_spend`] adds the accounts'
    /// day, and [`Overview::seen_by`] takes out what a caller may not see.
    ///
    /// # Errors
    /// The store failed.
    pub async fn snapshot_for(
        &self,
        project: &ProjectConfig,
        signed_in: &'static str,
        spend: Vec<Spend>,
    ) -> Result<Overview, StoreError> {
        let run = self.store.current_run(project.id()).await?;
        // The events and calls of this run and of the whole controller, no other project's.
        let store = self.store.for_run(run.id);
        let now = now_ms();
        // Side by side, here and below: one after the other, these reads added up to seconds.
        let (run_no, counts, samples, enrolled, mut stored_agents, open_tasks) = try_join!(
            store.run_number(&run),
            store.agent_counts(run.id),
            store.test_samples(run.id),
            store.list_workers(),
            store.agents(run.id),
            store.open_tasks(run.id),
        )?;

        let limiters: Vec<LimiterSnapshot> = self.limiters.iter().map(|l| l.snapshot()).collect();
        let slots = slots(&limiters);
        let throughput = self.throughput(now, &limiters);

        let mut by_cluster: HashMap<String, Agents> = HashMap::new();
        for count in counts {
            by_cluster.entry(count.cluster).or_default().add(&count.state, count.n);
        }
        let agents = by_cluster.values().fold(Agents::default(), Agents::plus);

        let last = samples.last();
        let hour_ago = samples.iter().rev().find(|s| now - s.at >= HOUR_MS);

        let live = self.hub.live_workers();
        let enrolled = enrolled.len();
        let slots_free = live
            .iter()
            .filter(|w| !w.draining)
            .map(|w| u64::from(w.capabilities.slots.saturating_sub(w.load.running)))
            .sum();
        stored_agents.retain(|a| !a.is_retired());
        // A cluster card names the workers its agents run on, not every worker that is online.
        let workers_of = |cluster: &str| -> String {
            let mut ids: Vec<&str> = stored_agents
                .iter()
                .filter(|a| a.cluster == cluster)
                .filter_map(|a| a.worker_id.as_deref())
                .filter(|w| *w != CONTROL_WORKER)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() { "none online".to_owned() } else { ids.join(", ") }
        };
        // What the cluster is working on: its open tasks, in plan order, bounded.
        let tasks_of = |cluster: &str| -> Vec<String> {
            open_tasks
                .iter()
                .filter(|t| t.cluster == cluster)
                .take(MAX_CLUSTER_TASKS)
                .map(|t| t.title.clone())
                .collect()
        };

        let clusters = project
            .clusters
            .iter()
            .map(|c| {
                let a = by_cluster.get(&c.id).copied().unwrap_or_default();
                Cluster {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    master: c.master.index(),
                    master_label: c.master.label(),
                    n: a.total,
                    t: a.thinking,
                    w: a.tools,
                    q: a.queued,
                    p: a.paused,
                    profile: c.network_profile.clone(),
                    workers: workers_of(&c.id),
                    playbook: if c.playbook.is_empty() { "none yet".to_owned() } else { c.playbook.clone() },
                    tasks: tasks_of(&c.id),
                }
            })
            .collect();

        let capacity = WorkerCapacity::of(&live, &project.project.exclude_workers);
        let mut pressure = pressure_from_limiters(&limiters, Some(throughput.turns_per_min));
        pressure.apply_telemetry(&self.limiters.iter().map(|l| l.telemetry()).collect::<Vec<_>>());
        let rows = RunRows { run_id: run.id, run: Some(&run), open_tasks: &open_tasks, agents: &stored_agents };
        let setup = GateSetup {
            parallelism: project.project.gate_parallelism,
            batch: project.project.gate_batch_size,
            per_worker: project.project.gate_per_worker,
            limits: FlowLimits {
                gate_parallelism: project.project.gate_parallelism.clamp(1, crate::config::MAX_GATE_PARALLELISM),
                gate_queue_limit: project.project.gate_queue_limit,
                gate_wip_limit: project.project.gate_wip_limit,
                builders: project.project.most_builders(&project.clusters),
                ..FlowLimits::default()
            },
        };
        let online = live.iter().map(|w| w.id.clone()).collect();
        let seats = async {
            match run.done_at {
                Some(_) => Ok(None),
                None => seats::shown(&self.store, run.id, &stored_agents, now).await.map(Some),
            }
        };
        let recent = async {
            let mut recent = store.recent_events(RECENT_EVENTS).await?;
            let surely_ours = rules::keep_own(&store, run.id, &mut recent).await?;
            Ok((recent, surely_ours))
        };
        let (health, seats, triage, cards, (recent, surely_ours), outcomes, reviews, brief, planning, shots) = try_join!(
            Box::pin(run_health(&store, rows, setup, capacity, &pressure, now)),
            seats,
            Box::pin(rules::gather(&store, run.id, online, spend, now)),
            store.open_cards(run.id),
            recent,
            Box::pin(shown(&self.store, project.id(), run.id)),
            store.recent_reviews(run.id, 4),
            Box::pin(look::shown(&self.store, project.id(), run.id)),
            Box::pin(wave::shown(&self.store, project.id())),
            Box::pin(self.shots.newest(&self.store, run.id)),
        )?;
        let seats = seats.map(|seats| if run.paused { seats.paused() } else { seats });

        let mesh = Mesh {
            agents: stored_agents
                .into_iter()
                .filter(|a| a.cluster != crate::run::plan::CONTROL_CLUSTER)
                .map(|a| MeshAgent {
                    reason: if matches!(a.state, AgentState::Paused | AgentState::Stopped) {
                        a.paused_reason
                    } else {
                        String::new()
                    },
                    id: a.id,
                    cluster_id: a.cluster,
                    state: a.state,
                    worker: a.worker_id,
                    task: a.task_id,
                })
                .collect(),
            workers: live.iter().map(|w| w.id.clone()).collect(),
        };
        // A done run's clock and chart stop when it was done.
        let end = run.done_at.unwrap_or(now);
        let elapsed_ms = end.saturating_sub(run.started_at);
        // The balance alarm is listed from the live balance while it lasts (`with_spend`).
        // Live health issues come before event-driven items: a silent stall has no event of its own.
        let after_health = |items: Vec<Attention>| -> Vec<Attention> {
            health.issues.iter().map(health_attention).chain(items).take(MAX_ATTENTION).collect()
        };
        let (own_attention, mut own_desk) = desk(triage.own(), &cards, &health, now);
        let pictures = self.asked_about(project.id(), run.id, &cards).await?;
        own_desk.show(&pictures);
        let own = Own {
            attention: after_health(own_attention),
            desk: own_desk,
            recent: recent.iter().filter(|e| surely_ours.contains(&e.id)).cloned().collect(),
        };
        let (attention, mut desk) = desk(triage, &cards, &health, now);
        desk.show(&pictures);
        let attention = after_health(attention);
        let provider_limit = limiters.iter().find_map(limit_now);
        let health_limit = health_limit(&health);
        let limit = if health.overall == HealthOverall::Bad {
            health_limit.or(provider_limit)
        } else {
            provider_limit.or(health_limit)
        };
        let reviews = reviews.into_iter().map(|r| Review { at: At::Ms(r.at), text: r.summary }).collect();

        let subtitle = if project.project.description.is_empty() {
            format!("{} · run {run_no}", project.project.name)
        } else {
            format!("{} · {} · run {run_no}", project.project.name, project.project.description)
        };
        let current = project.project.phases.iter().position(|p| *p == run.phase).unwrap_or(0);
        Ok(Overview {
            demo: false,
            project: Project {
                name: project.project.name.clone(),
                subtitle,
                chip: format!("{} · run {run_no}", project.project.name),
                run: run_no,
                paused: run.paused,
                started_at: run.started_at,
                done_at: run.done_at,
                done_commit: run.done_commit.clone(),
                done_summary: run.done_summary.clone(),
            },
            phases: phases(&project.project.phases, current),
            elapsed_ms,
            slots,
            agents,
            seats,
            tests: Tests {
                passing: last.map_or(0, |s| s.passing),
                defined: last.map_or(0, |s| s.defined),
                last_hour: last.map_or(0, |l| i64::from(l.passing) - i64::from(hour_ago.map_or(0, |h| h.passing))),
            },
            gate: Gate {
                waiting: health.gate.queued.saturating_add(health.gate.checking),
                merged: health.gate.merged_today,
                sent_back: health.gate.sent_back_today,
            },
            throughput,
            workers: Workers {
                online: live.len(),
                enrolled,
                draining: live.iter().filter(|w| w.draining).count(),
                slots_free,
            },
            limit,
            clusters,
            selected: None,
            attention,
            desk: Some(desk),
            chart: Chart {
                defined: last.map_or(0, |s| s.defined),
                hours: hours(elapsed_ms).max(1.0),
                points: samples.iter().map(|s| (hours(s.at - run.started_at), s.passing)).collect(),
                bands: Vec::new(),
            },
            reviews,
            controller: ControllerInfo {
                healthy: health.healthy(),
                cores: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
                mem_gb: memory_gb(),
                db: "SQLite",
                version: env!("CARGO_PKG_VERSION"),
                signed_in,
            },
            mesh: Some(mesh),
            spend: Vec::new(),
            outcomes,
            brief,
            planning,
            shots,
            results: None,
            recent,
            services: self.hub.services().map(|s| s.used_by(project.id())).unwrap_or_default(),
            own: Some(own),
        })
    }

    /// The pictures for each of `cards` that asks how something looks, by the card's id.
    async fn asked_about(
        &self,
        project: &str,
        run_id: i64,
        cards: &[CardRow],
    ) -> Result<HashMap<i64, Vec<Shot>>, StoreError> {
        let asked: Vec<(i64, String)> = cards.iter().filter_map(|c| Some((c.id, yours::asked_by(c)?))).collect();
        if asked.is_empty() {
            return Ok(HashMap::new());
        }
        let shots = self.shots.of_main(&self.store, project, run_id).await?;
        let rows = self.store.outcomes(project).await?;
        let of = |id: &str| rows.iter().find(|r| r.id == id).map(|r| yours::pictures(&r.data, shots.clone()));
        Ok(asked.into_iter().filter_map(|(card, id)| Some((card, of(&id)?))).collect())
    }

    /// Requests and tokens per minute over the last minute of snapshots.
    fn throughput(&self, now: i64, limiters: &[LimiterSnapshot]) -> Throughput {
        let requests: u64 = limiters.iter().map(|s| s.requests).sum();
        let tokens: u64 = limiters.iter().map(|s| s.tokens_used).sum();
        let mut q = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        q.push_back((now, requests, tokens));
        while q.len() > 2 && q.front().is_some_and(|(t, _, _)| now - t > MINUTE_MS) {
            q.pop_front();
        }
        let Some(&(t0, r0, k0)) = q.front() else { return Throughput::default() };
        let span_ms = now - t0;
        if span_ms < 1000 {
            return Throughput::default();
        }
        let per_minute = |delta: u64| {
            let span = u64::try_from(span_ms).unwrap_or(1);
            delta.saturating_mul(60_000) / span
        };
        Throughput {
            turns_per_min: per_minute(requests.saturating_sub(r0)),
            tokens_per_min: per_minute(tokens.saturating_sub(k0)),
            cache_hit_pct: None,
        }
    }
}

impl Agents {
    /// Counts `n` agents in `state` in its slot and in `total`. Every stored state counts toward
    /// `total` (idle and stopped included); states the Overview does not show keep out of the slots.
    fn add(&mut self, state: &str, n: u32) {
        let counted = match state {
            "thinking" => {
                self.thinking = self.thinking.saturating_add(n);
                true
            }
            "tool" | "tools" | "on_tool" => {
                self.tools = self.tools.saturating_add(n);
                true
            }
            "queued" | "ready" => {
                self.queued = self.queued.saturating_add(n);
                true
            }
            "paused" | "parked" => {
                self.paused = self.paused.saturating_add(n);
                true
            }
            "idle" | "stopped" => true,
            _ => false,
        };
        if counted {
            self.total = self.total.saturating_add(n);
        }
    }

    fn plus(self, o: &Self) -> Self {
        Self {
            total: self.total.saturating_add(o.total),
            thinking: self.thinking.saturating_add(o.thinking),
            tools: self.tools.saturating_add(o.tools),
            queued: self.queued.saturating_add(o.queued),
            paused: self.paused.saturating_add(o.paused),
        }
    }
}

fn slots(limiters: &[LimiterSnapshot]) -> Slots {
    let sum = |f: fn(&LimiterSnapshot) -> u32| limiters.iter().map(f).sum::<u32>();
    let (total, in_use) = (sum(|s| s.max_concurrency), sum(|s| s.in_use));
    let (control_total, control_in_use) = (sum(|s| s.reserve_for_control), sum(|s| s.in_use_control));
    Slots {
        in_use,
        total,
        bulk_in_use: in_use.saturating_sub(control_in_use),
        bulk_total: total.saturating_sub(control_total),
        control_in_use,
        control_total,
        providers: limiters.len(),
    }
}

fn phases(ids: &[String], current: usize) -> Vec<Phase> {
    ids.iter()
        .enumerate()
        .map(|(i, id)| Phase {
            id: id.clone(),
            label: phase_label(id),
            state: match i.cmp(&current) {
                std::cmp::Ordering::Less => PhaseState::Done,
                std::cmp::Ordering::Equal => PhaseState::Current,
                std::cmp::Ordering::Greater => PhaseState::Next,
            },
        })
        .collect()
}

fn phase_label(id: &str) -> String {
    match id {
        "run" => "Run and improve".into(),
        other => {
            let mut chars = other.chars();
            chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
        }
    }
}

/// What holds the machine back right now, if a provider's queue is waiting.
fn limit_now(s: &LimiterSnapshot) -> Option<Limit> {
    let waiting = s.queued_bulk + s.queued_control;
    let link = "/providers".to_owned();
    let recent_cut = s.last_cut.as_ref().filter(|c| c.secs_ago < 600.0);
    if let Some(cut) = recent_cut
        && (waiting > 0 || s.paused_ms > 0)
    {
        return Some(Limit {
            title: "Limit right now: request rate.".into(),
            detail: format!(
                "The {} provider was cut from {} to {} requests a second after a burst of 429s; {waiting} agents wait \
                 for a request token, not for a slot.",
                s.provider,
                fmt_rate(cut.from_rps),
                fmt_rate(cut.to_rps),
            ),
            link,
        });
    }
    if waiting == 0 {
        return None;
    }
    match s.bound {
        Some(Bound::Concurrency) => Some(Limit {
            title: "Limit right now: API concurrency.".into(),
            detail: format!(
                "All {} streams of the {} provider are busy; {waiting} agents queue for a slot.",
                s.max_concurrency, s.provider
            ),
            link,
        }),
        Some(Bound::Tokens) => Some(Limit {
            title: "Limit right now: tokens per minute.".into(),
            detail: format!(
                "The {} provider's token budget is spent for this minute; {waiting} agents wait.",
                s.provider
            ),
            link,
        }),
        _ => None,
    }
}

/// The panel's pages, as event links name them. `overview` is the root page.
const PANEL_PAGES: [&str; 9] =
    ["/", "/agents", "/tasks", "/fleet", "/network", "/providers", "/improve", "/skills", "/settings"];

/// The panel page an event's link opens, or `None` when it names none. The Overview's old
/// `overview` link is its root.
fn event_href(link: &str) -> Option<String> {
    let link = link.trim();
    if link.is_empty() {
        return None;
    }
    let path = match link {
        "overview" | "/overview" => "/",
        l if l.starts_with('/') => l,
        l => return event_href(&format!("/{l}")),
    };
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    PANEL_PAGES.contains(&path).then(|| path.to_owned())
}

fn attention_from_event(e: EventRow) -> Attention {
    let links = event_href(&e.link).map(|href| vec![Link { label: "Open", href }]).unwrap_or_default();
    Attention { level: e.level, title: e.title, detail: e.detail, at: Some(At::Ms(e.at)), links, count: None }
}

fn attention_from_item(i: Item) -> Attention {
    let count = (i.count > 1).then_some(i.count);
    Attention { count, ..attention_from_event(i.event) }
}

/// A live health issue as an attention item.
fn health_attention(i: &HealthIssue) -> Attention {
    let mut detail = i.detail.clone();
    if let Some(line) = i.remediation_line() {
        detail.push_str(&format!(" — {line}"));
    }
    Attention {
        level: match i.severity {
            IssueSeverity::Bad => Level::Bad,
            IssueSeverity::Warn => Level::Warn,
            IssueSeverity::Constrained => Level::Note,
        },
        title: i.title.clone(),
        detail,
        at: i.since_ms.map(At::Ms),
        links: i.links.clone(),
        count: None,
    }
}

/// The most severe health issue as a limit banner, when one is worth showing.
fn health_limit(health: &RunHealth) -> Option<Limit> {
    let issue = health.issues.iter().find(|i| i.id != IDLE_NO_WORK)?;
    let mut detail = issue.detail.clone();
    if let Some(line) = issue.remediation_line() {
        detail.push_str(&format!(" — {line}"));
    }
    Some(Limit {
        title: issue.title.clone(),
        detail,
        link: issue.links.first().map_or_else(|| "/".to_owned(), |l| l.href.clone()),
    })
}

/// The attention list and the desk from the rules' triage and the open cards: live health issues
/// first (added by the caller), the owner's items a card speaks for fold under it, the rest stay
/// listed; the machine's are only counted. A status card leaves the desk when its covered items
/// resolve, when it is older than [`STATUS_CARD_TTL_MS`], or when its words contradict the live
/// health snapshot.
fn desk(triage: Triage, cards: &[CardRow], health: &RunHealth, now: i64) -> (Vec<Attention>, Desk) {
    let Triage { owner, machine } = triage;
    let open: HashSet<i64> = owner.iter().flat_map(|i| i.ids.iter().copied()).collect();
    let decisions_shown: Vec<&CardRow> =
        cards.iter().filter(|c| c.kind == CardKind::Decision).take(MAX_CARDS).collect();
    // A status whose items are all resolved, that is too old, or that contradicts the live facts
    // has nothing left to say; the desk's next pass takes it off.
    let statuses_shown: Vec<&CardRow> = cards
        .iter()
        .rev()
        .filter(|c| {
            c.kind == CardKind::Status
                && c.covers.iter().any(|id| open.contains(id))
                && now.saturating_sub(c.created_at) < STATUS_CARD_TTL_MS
                && status_contradicts_health(&format!("{} {}", c.title, c.line), health).is_none()
        })
        .take(MAX_CARDS)
        .collect();
    let covered: HashSet<i64> =
        decisions_shown.iter().chain(&statuses_shown).flat_map(|c| c.covers.iter().copied()).collect();
    // A covered item folds under the card that names any of its events.
    let mut by_id: HashMap<i64, Attention> = HashMap::new();
    let mut attention = Vec::new();
    for item in owner {
        if let Some(id) = item.ids.iter().copied().find(|id| covered.contains(id)) {
            by_id.insert(id, attention_from_item(item));
        } else if attention.len() < MAX_ATTENTION {
            attention.push(attention_from_item(item));
        }
    }
    let card =
        |c: &CardRow| Card { covered: c.covers.iter().filter_map(|id| by_id.get(id).cloned()).collect(), ..card_of(c) };
    let decisions = decisions_shown.into_iter().map(&card).collect();
    let statuses = statuses_shown.into_iter().map(&card).collect();
    let desk = Desk {
        decisions,
        statuses,
        machine: machine.iter().map(|i| i.count).sum(),
        machine_items: machine.into_iter().take(MAX_MACHINE_ITEMS).map(attention_from_item).collect(),
    };
    (attention, desk)
}

/// `c` for the panel, without the items it covers and without pictures.
fn card_of(c: &CardRow) -> Card {
    Card {
        id: c.id,
        kind: c.kind,
        matter: c.matter,
        title: c.title.clone(),
        line: c.line.clone(),
        options: card_options(c)
            .into_iter()
            .map(|o| CardOption {
                does: o.action.does(),
                words: o.action.takes_words(),
                key: o.key,
                label: o.label,
                consequence: o.consequence,
                recommended: o.recommended,
            })
            .collect(),
        details: c.details.clone(),
        waiting: c.waiting.clone(),
        from: if c.source == FROM_OVERSEER { FROM_OVERSEER } else { "desk" },
        at: At::Ms(c.created_at),
        covered: Vec::new(),
        shots: Vec::new(),
    }
}

/// The questions among `cards` that a project's page shows, as [`card_of`] says them.
pub(crate) fn questions(cards: &[CardRow]) -> Vec<Card> {
    cards.iter().filter(|c| c.kind == CardKind::Decision).take(MAX_CARDS).map(card_of).collect()
}

#[allow(clippy::cast_precision_loss)] // hours on a chart: f64 is more than precise enough
fn hours(ms: i64) -> f64 {
    ms as f64 / HOUR_MS as f64
}

fn fmt_rate(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 { format!("{v:.0}") } else { format!("{v:.1}") }
}

/// Total memory in GB, rounded; `None` where `/proc/meminfo` cannot be read (not Linux).
fn memory_gb() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb =
        meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok())?;
    Some((kb + 512 * 1024) / (1024 * 1024))
}

/// A link of the sample run.
fn link(label: &'static str, href: &str) -> Link {
    Link { label, href: href.to_owned() }
}

/// An attention item of the sample run.
fn attention(level: Level, title: &str, detail: &str, links: Vec<Link>) -> Attention {
    Attention { level, title: title.to_owned(), detail: detail.to_owned(), at: None, links, count: None }
}

/// The mockup's sample run ("hostforge · run 3"), exactly as the design shows it.
#[must_use]
pub fn demo() -> Overview {
    let start = now_ms() - (14 * 60 + 22) * MINUTE_MS;
    Overview {
        demo: true,
        project: Project {
            name: "hostforge".into(),
            subtitle: "hostforge · a full web hosting company site · run 3".into(),
            chip: "hostforge · run 3".into(),
            run: 3,
            paused: false,
            started_at: start,
            done_at: None,
            done_commit: None,
            done_summary: None,
        },
        phases: phases(&["discover", "build", "harden", "run"].map(String::from), 1),
        elapsed_ms: (14 * 60 + 22) * MINUTE_MS,
        slots: Slots {
            in_use: 58,
            total: 64,
            bulk_in_use: 55,
            bulk_total: 60,
            control_in_use: 3,
            control_total: 4,
            providers: 2,
        },
        agents: Agents { total: 160, thinking: 58, tools: 64, queued: 33, paused: 5 },
        seats: Some(Seats {
            total: 160,
            working: 141,
            free: 14,
            why: "2 goals are being built, 9 changes are being checked, nothing else is left to do".into(),
            fault: false,
        }),
        tests: Tests { passing: 412, defined: 538, last_hour: 38 },
        gate: Gate { waiting: 9, merged: 124, sent_back: 6 },
        throughput: Throughput { turns_per_min: 341, tokens_per_min: 2_100_000, cache_hit_pct: Some(81) },
        workers: Workers { online: 8, enrolled: 9, draining: 1, slots_free: 31 },
        limit: Some(Limit {
            title: "Limit right now: request rate.".into(),
            detail: "The bulk provider was cut from 12 to 6 requests a second after a burst of 429s; 30 agents wait \
                     for a request token, not for a slot."
                .into(),
            link: "/providers".into(),
        }),
        clusters: demo_clusters(),
        selected: Some("store".into()),
        attention: vec![attention(
            Level::Bad,
            "Profile eu-residential failed its health check",
            "4 agents paused, failing closed. 2 of 5 proxies time out.",
            vec![link("Open profile", "/network")],
        )],
        desk: Some(demo_desk()),
        chart: Chart {
            defined: 538,
            hours: 14.0,
            points: (0u32..)
                .zip([0, 0, 0, 6, 22, 48, 85, 130, 176, 222, 268, 315, 350, 385, 412])
                .map(|(h, v)| (f64::from(h), v))
                .collect(),
            bands: vec![Band { label: "Discover", from: 0.0, to: 3.0 }],
        },
        reviews: [
            ("14:15", "Rebalanced Billing; contract v3 published to every builder."),
            ("14:00", "No change. Storefront ahead of plan, 22 tests green this hour."),
            ("13:45", "Escalation: builder-09 and audit-03 disagreed on auth; audit wins, rule added."),
            ("13:30", "Opened Harden prep: 12 security tasks queued behind Build."),
        ]
        .into_iter()
        .map(|(at, text)| Review { at: At::Label(at), text: text.into() })
        .collect(),
        controller: ControllerInfo {
            healthy: true,
            cores: 4,
            mem_gb: Some(8),
            db: "SQLite",
            version: env!("CARGO_PKG_VERSION"),
            signed_in: "owner · token",
        },
        mesh: None,
        spend: Vec::new(),
        outcomes: Some(demo_outcomes()),
        brief: None,
        planning: None,
        shots: Vec::new(),
        results: Some(Stamp { progress: Some("demo".into()), findings: Some("demo".into()) }),
        recent: Vec::new(),
        services: Vec::new(),
        own: None,
    }
}

/// The sample run's outcomes: one works, one stops at step 3 of 6 with a task on it, one gets its test.
fn demo_outcomes() -> Shown {
    let steps = |says: &[&str], green: usize, red: bool| -> Vec<Step> {
        let ok = |i: usize| if i < green { Some(true) } else { (i == green && red).then_some(false) };
        says.iter().enumerate().map(|(i, s)| Step { says: (*s).into(), ok: ok(i) }).collect()
    };
    let line = |id: &str, says: &str, state: Standing, steps: Vec<Step>| Line {
        id: id.into(),
        says: says.into(),
        state,
        why: String::new(),
        asks: false,
        look: false,
        steps,
        result: None,
        detail: String::new(),
        log: String::new(),
        at: None,
        commit: String::new(),
        current: false,
        stand_ins: Vec::new(),
        slice: None,
        tries: 0,
        writing: None,
        faults: 0,
    };
    let account = [
        "The sign-up page opens from the home page",
        "Signing up lands on the dashboard",
        "Signing out and in again works",
        "After a restart the visitor is still signed in",
    ];
    let order = [
        "The home page leads to the plans",
        "Every plan shows its monthly price",
        "Picking a plan opens the checkout with that plan in it",
        "Paying with a test card confirms the order",
        "The new website answers at its own address",
        "The order shows on the first bill",
    ];
    let help =
        ["The help page takes a question", "The question shows in the staff inbox", "The answer reaches the customer"];
    Shown {
        works: 1,
        total: 3,
        looks: 0,
        resting: false,
        running: None,
        list: vec![
            Line {
                result: Some(ProofResult::Green),
                at: Some(now_ms() - 12 * MINUTE_MS),
                commit: "4f2a91c".into(),
                current: true,
                faults: 6,
                ..line(
                    "A1",
                    "A visitor makes an account and is still signed in after a restart",
                    Standing::Works,
                    steps(&account, 4, false),
                )
            },
            Line {
                result: Some(ProofResult::Wrong),
                detail: "The checkout opened, but it was empty: it said \"No plan selected\" after the plan Starter \
                         was picked."
                    .into(),
                log: "14:13:58 web      GET /plans 200 in 12 ms\n14:14:01 web      POST /api/cart \
                      {\"plan\":\"starter\"} 200 in 9 ms\n14:14:01 billing  cart 8c1e: unknown plan \"starter\", \
                      nothing added\n14:14:02 web      GET /checkout 200 in 15 ms\n14:14:02 web      checkout rendered \
                      without a plan"
                    .into(),
                at: Some(now_ms() - 8 * MINUTE_MS),
                commit: "4f2a91c".into(),
                current: true,
                stand_ins: vec!["Stripe".into()],
                slice: Some(Slice {
                    id: "T-171".into(),
                    title: "Plan picker".into(),
                    state: TaskState::Running,
                    agent: Some("builder-02".into()),
                }),
                tries: 1,
                faults: 9,
                ..line(
                    "A2",
                    "A customer orders a plan and gets a website that answers",
                    Standing::ToDo,
                    steps(&order, 2, true),
                )
            },
            Line {
                writing: Some(Slice {
                    id: "T-174".into(),
                    title: "Write the test of A3: A customer asks for help and reads the answer".into(),
                    state: TaskState::Running,
                    agent: Some("research-01".into()),
                }),
                ..line(
                    "A3",
                    "A customer asks for help and reads the answer",
                    Standing::Untested,
                    steps(&help, 0, false),
                )
            },
        ],
    }
}

/// The sample run's desk: one question, one status, two items the machine handles.
fn demo_desk() -> Desk {
    let option = |key: &str, label: &str, consequence: &str, recommended, does: &str| CardOption {
        key: key.into(),
        label: label.into(),
        consequence: consequence.into(),
        recommended,
        does: does.into(),
        words: false,
    };
    let decision = Card {
        id: 7,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        title: "M0 is done. Go on into M1?".into(),
        line: String::new(),
        options: vec![
            option(
                "a",
                "Go on into M1",
                "Planning starts on M1's 40 tasks; spend stays under the cap.",
                true,
                "Tells the overseer: Go on into M1.",
            ),
            option(
                "b",
                "Stop at M0",
                "The run winds down once M0's last checks pass.",
                false,
                "Tells the overseer: Stop at M0.",
            ),
            option("c", "Pause the run", "Nothing new starts until you resume.", false, "Pauses the run"),
        ],
        details: "M0's done-test passed on main at 14:02. M1 adds the billing portal and the DNS editor.".into(),
        waiting: "Planning M1 waits; M0's hardening goes on.".into(),
        from: "desk",
        at: At::Label("14:05"),
        covered: Vec::new(),
        shots: Vec::new(),
    };
    let status = Card {
        id: 6,
        kind: CardKind::Status,
        matter: Matter::Spend,
        title: "Spend is past today's target".into(),
        line: "$2.40 of the $5.00 cap; on pace to stay under it.".into(),
        options: Vec::new(),
        details: String::new(),
        waiting: String::new(),
        from: "desk",
        at: At::Label("13:52"),
        covered: vec![attention(
            Level::Warn,
            "deepseek spend is past its daily target",
            "$2.40 of $2.00 target, cap $5.00.",
            vec![link("Open", "/providers")],
        )],
        shots: Vec::new(),
    };
    let mut paused = attention(
        Level::Warn,
        "builder-17 paused by the watchdogs",
        "Same failing test for 25 minutes; 14 edits that undo each other.",
        vec![link("Open agent", "/agents")],
    );
    paused.count = Some(2);
    Desk {
        decisions: vec![decision],
        statuses: vec![status],
        machine: 3,
        machine_items: vec![
            paused,
            attention(
                Level::Note,
                "The merge gate sent back T-212",
                "Contract test billing/invoice.spec failed on the merged tree.",
                vec![link("Open task", "/tasks")],
            ),
        ],
    }
}

fn demo_clusters() -> Vec<Cluster> {
    type Row = (
        &'static str,
        &'static str,
        Master,
        [u32; 5],
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
    );
    let rows: [Row; 9] = [
        (
            "research",
            "Research",
            Master::Research,
            [18, 6, 7, 4, 1],
            "research-pool",
            "w-03, w-04",
            "research v9",
            &["Survey VPS plans on 12 hosting sites", "Collect DNS provider API docs", "Summarize card-payment rules"],
        ),
        (
            "store",
            "Storefront",
            Master::Build,
            [26, 9, 12, 5, 0],
            "builders-allowlist",
            "w-01, w-02, w-05",
            "build-web v14",
            &[
                "Plan picker and checkout page",
                "Domain search with live availability",
                "End-to-end tests for the pricing page",
            ],
        ),
        (
            "panel",
            "Control panel",
            Master::Build,
            [24, 8, 11, 5, 0],
            "builders-allowlist",
            "w-02, w-06",
            "build-web v14",
            &["File manager uploads", "DNS zone editor", "SSL certificate status card"],
        ),
        (
            "prov",
            "Provisioning",
            Master::Build,
            [22, 7, 10, 4, 1],
            "wg-staging",
            "w-06, w-07",
            "build-ops v6",
            &["Create a VPS from a template", "Disk quota enforcement", "Suspend and resume accounts"],
        ),
        (
            "bill",
            "Billing",
            Master::Build,
            [16, 6, 6, 3, 1],
            "builders-allowlist",
            "w-05",
            "build-web v14",
            &["Invoices with tax lines", "Proration on plan change", "Dunning e-mails, mocked"],
        ),
        (
            "audit",
            "Audit",
            Master::Audit,
            [18, 7, 8, 3, 0],
            "offline",
            "w-08",
            "audit v11",
            &[
                "Auth flows through the security lens",
                "Contract tests for billing v3",
                "Accessibility pass on checkout",
            ],
        ),
        (
            "ops",
            "Ops",
            Master::Dispatch,
            [12, 5, 4, 3, 0],
            "wg-staging",
            "w-07",
            "ops v5",
            &["Deploy the staging stack", "Backup and restore drill", "Load test: 500 sign-ups a minute"],
        ),
        (
            "improve",
            "Improve",
            Master::Plan,
            [10, 4, 3, 1, 2],
            "research-pool",
            "w-04",
            "improve v3",
            &["Benchmark playbook build-web v15 against v14", "Mine sent-back merges for new rules"],
        ),
        (
            "arch",
            "Architecture",
            Master::Plan,
            [8, 3, 3, 2, 0],
            "builders-allowlist",
            "w-01",
            "architect v7",
            &["Billing API contract v3", "Review the provisioning data model"],
        ),
    ];
    rows.into_iter()
        .map(|(id, name, master, [n, t, w, q, p], profile, workers, playbook, tasks)| Cluster {
            id: id.into(),
            name: name.into(),
            master: master.index(),
            master_label: master.label(),
            n,
            t,
            w,
            q,
            p,
            profile: profile.into(),
            workers: workers.into(),
            playbook: playbook.into(),
            tasks: tasks.iter().map(|t| (*t).to_owned()).collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_demo_keeps_the_panels_json_shape() {
        let v = serde_json::to_value(demo()).unwrap();
        assert_eq!(v["demo"], true);
        assert_eq!(v["selected"], "store");
        assert_eq!(v["phases"][1], json!({"id": "build", "label": "Build", "state": "current"}));
        assert_eq!(v["phases"][3]["label"], "Run and improve");
        assert_eq!(v["clusters"].as_array().unwrap().len(), 9);
        assert_eq!(v["clusters"][1]["master_label"], "Build");
        assert_eq!(v["clusters"][1]["n"], 26);
        assert_eq!(v["attention"][0]["level"], "bad");
        assert!(v["attention"][0].get("at").is_none());
        assert!(v["attention"][0].get("count").is_none(), "one of a kind: no count");
        let desk = &v["desk"];
        assert_eq!(desk["decisions"][0]["kind"], "decision");
        assert_eq!(desk["decisions"][0]["options"][0]["recommended"], true);
        assert_eq!(desk["decisions"][0]["options"].as_array().unwrap().len(), 3);
        assert_eq!(desk["statuses"][0]["matter"], "spend");
        assert!(desk["statuses"][0].get("options").is_none(), "a status asks nothing");
        assert_eq!(desk["machine"], 3);
        assert_eq!(desk["machine_items"][0]["count"], 2);
        assert_eq!(v["reviews"][0]["at"], "14:15");
        assert_eq!(v["chart"]["points"][14], json!([14.0, 412]));
        assert_eq!(v["throughput"]["cache_hit_pct"], 81);
    }

    fn spend(balance: Option<f64>, floor: Option<f64>) -> Spend {
        Spend {
            provider: "deepseek".into(),
            day: "2026-12-18".into(),
            dollars: 0.05,
            target: 2.0,
            cap: 5.0,
            balance,
            balance_shared: true,
            balance_floor: floor,
            state: crate::run::SpendState::Normal,
        }
    }

    #[test]
    fn a_balance_below_its_floor_heads_the_attention_list_while_it_lasts() {
        let v = serde_json::to_value(demo().with_spend(vec![spend(Some(9.8), Some(15.0))])).unwrap();
        let first = &v["attention"][0];
        assert_eq!(first["level"], "warn");
        assert_eq!(first["title"], "the deepseek account's balance is below $15");
        assert!(first["detail"].as_str().unwrap().contains("$9.80"), "{first}");
        assert_eq!(first["links"], json!([{"label": "Open", "href": "/providers"}]));
        assert_eq!(v["attention"].as_array().unwrap().len(), 2, "the alarm, then the demo's one item");
        assert_eq!(v["spend"][0]["balance_shared"], true);
        assert_eq!(v["spend"][0]["balance_floor"], 15.0);
        // Above the floor, unread, or no floor: nothing to warn of.
        for (balance, floor) in [(Some(15.0), Some(15.0)), (None, Some(15.0)), (Some(1.0), None)] {
            let v = serde_json::to_value(demo().with_spend(vec![spend(balance, floor)])).unwrap();
            assert_ne!(v["attention"][0]["title"], "the deepseek account's balance is below $15");
        }
        let v = serde_json::to_value(demo().with_spend(vec![spend(Some(1.0), None)])).unwrap();
        assert!(v["spend"][0].get("balance_floor").is_none(), "no floor: the field is left out");
        assert!(serde_json::to_value(demo()).unwrap().get("spend").is_none(), "no budget: no spend");
    }

    #[test]
    fn an_events_link_opens_a_panel_page_and_overview_is_the_root() {
        let event = |link: &str| EventRow {
            run_id: None,
            id: 1,
            at: 0,
            level: Level::Warn,
            kind: "run".into(),
            subject: "demo".into(),
            title: "A warning".into(),
            detail: String::new(),
            link: link.into(),
        };
        let hrefs =
            |link: &str| attention_from_event(event(link)).links.into_iter().map(|l| l.href).collect::<Vec<_>>();
        assert_eq!(hrefs("overview"), ["/"]);
        assert_eq!(hrefs("/overview"), ["/"]);
        assert_eq!(hrefs("tasks"), ["/tasks"]);
        assert_eq!(hrefs("/providers/"), ["/providers"]);
        assert!(hrefs("").is_empty());
        assert!(hrefs("no-such-page").is_empty(), "an unknown link is not offered");
    }

    #[test]
    fn agents_are_tallied_by_state() {
        let mut a = Agents::default();
        a.add("thinking", 2);
        a.add("on_tool", 3);
        a.add("ready", 1);
        a.add("parked", 1);
        a.add("idle", 4);
        a.add("stopped", 2);
        a.add("finished", 9);
        assert_eq!(a, Agents { total: 13, thinking: 2, tools: 3, queued: 1, paused: 1 });
        assert_eq!(a.plus(&a).total, 26);
    }

    /// The serial gate without batching.
    fn serial() -> GateSetup {
        GateSetup { parallelism: 1, batch: 1, per_worker: 1, limits: FlowLimits::default() }
    }

    fn healthy_inputs() -> HealthInputs {
        HealthInputs {
            now: 10_000_000,
            gate: GateStats { cap: 2, ..GateStats::default() },
            workers: WorkerCapacity { eligible: 1, slots_free: 4, ..WorkerCapacity::default() },
            ..HealthInputs::default()
        }
    }

    fn issue_ids(health: &RunHealth) -> Vec<(&str, IssueSeverity)> {
        health.issues.iter().map(|i| (i.id.as_str(), i.severity)).collect()
    }

    #[test]
    fn a_busy_gate_with_active_attempts_is_not_stalled() {
        let inputs = HealthInputs {
            gate: GateStats {
                queued: 3,
                checking: 1,
                active_attempts: 2,
                cap: 2,
                oldest_wait_ms: 6 * MINUTE_MS,
                merges_15m: 2,
                merged_today: 5,
                ..GateStats::default()
            },
            agents: AgentStats { total: 4, thinking: 2, ..AgentStats::default() },
            work: WorkStats { open_tasks: 5, running: 2, gate: 4, ..WorkStats::default() },
            last_task_change_ms: 1000,
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        assert!(health.issues.is_empty(), "{:?}", health.issues);
        assert_eq!(health.overall, HealthOverall::Ok);
        assert!(!health.gate.stalled);
        assert!(health.healthy());
        assert_eq!(health.gate.merges_15m, 2);
    }

    #[test]
    fn a_silent_gate_stall_is_a_warning_then_bad_and_suppressed_when_paused() {
        let mut inputs = HealthInputs {
            gate: GateStats {
                queued: 2,
                active_attempts: 0,
                cap: 2,
                oldest_wait_ms: 6 * MINUTE_MS,
                ..GateStats::default()
            },
            workers: WorkerCapacity { eligible: 2, slots_free: 8, ..WorkerCapacity::default() },
            gate_oldest_at: Some(1_000_000),
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        assert_eq!(issue_ids(&health), [("gate_starved", IssueSeverity::Warn)]);
        assert_eq!(health.overall, HealthOverall::Warn);
        assert!(health.gate.stalled);
        let issue = health.issue("gate_starved").unwrap();
        assert!(issue.detail.contains("0 of 2 attempts active"), "{}", issue.detail);
        assert!(issue.evidence.contains(&"queued=2".to_owned()), "{:?}", issue.evidence);
        assert_eq!(issue.since_ms, Some(1_000_000));

        inputs.gate.oldest_wait_ms = 21 * MINUTE_MS;
        let bad = assess(&inputs);
        assert_eq!(issue_ids(&bad), [("gate_starved", IssueSeverity::Bad)]);
        assert_eq!(bad.overall, HealthOverall::Bad);
        assert!(!bad.healthy());

        inputs.gate.queued = 5;
        inputs.gate.oldest_wait_ms = 6 * MINUTE_MS;
        assert_eq!(issue_ids(&assess(&inputs))[0].1, IssueSeverity::Bad, "a queue past the cap is bad even early");

        inputs.paused = true;
        let paused = assess(&inputs);
        assert!(paused.issues.is_empty(), "a paused run is not stalled");
        assert!(!paused.gate.stalled);
        assert_eq!(paused.overall, HealthOverall::Ok);

        inputs.paused = false;
        inputs.gate.oldest_wait_ms = 3 * MINUTE_MS;
        inputs.gate.queued = 1;
        assert!(assess(&inputs).issues.is_empty(), "under the 5 minute threshold it is not flagged");
    }

    /// Seen live: 18 groups failed in three hours, 12 of them on a test that failed by chance. Nothing landed, and
    /// all that was said is that the gate has a backlog.
    #[test]
    fn a_gate_that_lands_nothing_says_what_all_fail_on() {
        let now = 600 * MINUTE_MS;
        let report = |test: &str| {
            format!(
                "The check `ci` failed on main merged with T-1, T-2 (exit code 1):\nThe lines that name the failure:\n\
                 FAIL: tests/{test} (exit 1)\n  FAIL: test_case (tests.x)\n"
            )
        };
        let mut failed: Vec<(i64, String)> = Vec::new();
        for n in 1..=5 {
            let test = if n == 2 { "test_other.py" } else { "test_a5_rules.py" };
            failed.push((now - n * 10 * MINUTE_MS, report(test)));
        }
        let of = |failed: &[(i64, String)], ago: i64| Standstill::of(Some(now - ago * MINUTE_MS), failed, now);
        assert_eq!(of(&failed, 90), None, "five may be five faults");
        failed.push((now - 60 * MINUTE_MS, "It failed.\n- FAIL: tests/test_a#_rules.py (exit #)".into()));
        assert_eq!(of(&failed, 50), None, "something landed not long ago");
        assert_eq!(Standstill::of(None, &[], now), None);

        let still = of(&failed, 90).unwrap();
        let test = ("FAIL: tests/test_a5_rules.py (exit 1)".to_owned(), 5);
        assert_eq!(still, Standstill { ms: 90 * MINUTE_MS, groups: 6, tests: vec![test] });
        let mut inputs = HealthInputs { now, standstill: Some(still), ..healthy_inputs() };
        let health = assess(&inputs);
        assert_eq!(issue_ids(&health), [("gate_standstill", IssueSeverity::Warn)]);
        let said = "Nothing has landed for 1h30m: 6 groups of changes were checked since, and all failed, \
                    5 of them on \"FAIL: tests/test_a5_rules.py (exit 1)\".";
        assert_eq!(health.issues[0].detail, said);
        inputs.standstill = of(&failed, 130);
        assert_eq!(assess(&inputs).issues[0].severity, IssueSeverity::Bad, "two hours are worth another word");
        inputs.paused = true;
        assert!(assess(&inputs).issues.is_empty());
    }

    #[test]
    fn a_gate_with_no_eligible_worker_is_a_worker_issue() {
        let mut inputs = HealthInputs {
            gate: GateStats {
                queued: 2,
                active_attempts: 0,
                cap: 1,
                oldest_wait_ms: 3 * MINUTE_MS,
                ..GateStats::default()
            },
            workers: WorkerCapacity { eligible: 0, slots_free: 0, ..WorkerCapacity::default() },
            ..healthy_inputs()
        };
        let warn = assess(&inputs);
        assert_eq!(issue_ids(&warn), [("gate_no_worker", IssueSeverity::Warn)]);
        assert_eq!(warn.issues[0].subsystem, "workers");
        assert!(warn.gate.stalled);

        inputs.gate.oldest_wait_ms = 11 * MINUTE_MS;
        let bad = assess(&inputs);
        assert_eq!(issue_ids(&bad), [("gate_no_worker", IssueSeverity::Bad)]);
    }

    #[test]
    fn gate_backlog_and_storms_are_reported_with_rates() {
        let inputs = HealthInputs {
            gate: GateStats {
                queued: 9,
                active_attempts: 1,
                cap: 1,
                oldest_wait_ms: 2 * MINUTE_MS,
                merges_15m: 0,
                send_backs_15m: 6,
                supersedes_15m: 5,
                ..GateStats::default()
            },
            task_loop: Some(("T-001".into(), 3)),
            agents: AgentStats { total: 2, tool: 1, ..AgentStats::default() },
            work: WorkStats { open_tasks: 9, running: 1, gate: 9, ..WorkStats::default() },
            last_task_change_ms: 1000,
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        let ids: Vec<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&"gate_backlog"), "{ids:?}");
        assert!(ids.contains(&"gate_task_loop"), "{ids:?}");
        assert!(ids.contains(&"gate_sendback_storm"), "{ids:?}");
        assert!(ids.contains(&"gate_supersede_storm"), "{ids:?}");
        assert!(!ids.contains(&"gate_starved"), "an active attempt is not a stalled gate");
        assert!(health.issues.iter().any(|i| i.detail.contains("merges 15m 0")), "{:?}", health.issues);
        assert_eq!(health.overall, HealthOverall::Warn);
    }

    /// Agents that look for files that are not there are no worker's fault, and a few attempts that
    /// end without a verdict cost less than what landed meanwhile: neither is an alarm.
    #[test]
    fn what_a_healthy_run_does_all_day_is_no_alarm() {
        let calls =
            |failed, all| assess(&HealthInputs { exec_failures_15m: failed, execs_15m: all, ..healthy_inputs() });
        assert!(calls(28, 1500).issue("worker_error_storm").is_none(), "2 calls in 100");
        assert!(calls(11, 11).issue("worker_error_storm").is_none(), "too few to say");
        let storm = calls(30, 300);
        let issue = storm.issue("worker_error_storm").expect("one call in ten");
        assert!(issue.detail.starts_with("30 of 300 tool calls failed"), "{}", issue.detail);

        let workers = WorkerCapacity { short_of_disk: vec!["worker-2: 5 GB free".into()], ..healthy_inputs().workers };
        let full = assess(&HealthInputs { workers, ..healthy_inputs() });
        assert_eq!(issue_ids(&full), [("worker_disk_low", IssueSeverity::Warn)]);
        assert!(full.issues[0].detail.starts_with("worker-2: 5 GB free."), "{}", full.issues[0].detail);

        let gate = |supersedes_15m, merges_15m, batch| {
            let gate = GateStats { supersedes_15m, merges_15m, batch, cap: 3, ..GateStats::default() };
            assess(&HealthInputs { gate, ..healthy_inputs() })
        };
        assert!(gate(9, 9, 3).issue("gate_supersede_storm").is_none(), "as many landed");
        let lost = gate(10, 2, 3);
        let line = lost.issue("gate_supersede_storm").expect("far more lost than landed").remediation_line().unwrap();
        assert!(line.contains("starts again by itself") && line.contains("a worker that goes away"), "{line}");
        let line = gate(10, 2, 1).issue("gate_supersede_storm").unwrap().remediation_line().unwrap();
        assert!(line.contains("gate_batch_size above 1"), "{line}");

        // Two tasks in a gate for six, both being checked, though for long and with nothing landed.
        let slow = |queued, mins, gate_full| {
            let gate = GateStats { queued, checking: 2, active_attempts: 2, cap: 6, ..GateStats::default() };
            let gate = GateStats { oldest_wait_ms: mins * MINUTE_MS, ..gate };
            let work = WorkStats { open_tasks: 13, running: 11, gate: 2 + queued, ..WorkStats::default() };
            let health = assess(&HealthInputs { gate, work, gate_full, feeder_asks_15m: 2, ..healthy_inputs() });
            let title = health.issue("gate_backlog").map(|i| i.title.clone());
            (title, health.issue("planner_inflation").is_some())
        };
        assert_eq!(slow(0, 31, false), (None, false));
        assert_eq!(slow(0, 91, false), (Some("The merge gate is slow".into()), false));
        assert_eq!(slow(1, 31, false), (Some("The merge gate has a backlog".into()), true));
        assert_eq!(slow(0, 1, true), (None, true), "its limit of open work is reached");
    }

    #[test]
    fn idle_agents_are_a_fault_where_outcomes_ask_for_the_work_and_there_is_some() {
        let agents = AgentStats { total: 20, idle: 18, ..AgentStats::default() };
        let work = WorkStats { open_tasks: 2, running: 2, ..WorkStats::default() };
        let inputs = HealthInputs { agents, work, ..healthy_inputs() };
        assert_eq!(issue_ids(&assess(&inputs)), [(IDLE_NO_WORK, IssueSeverity::Constrained)]);
        let steered = HealthInputs { steered: true, ..inputs };
        assert!(assess(&steered).issues.is_empty(), "nothing is left for them to do");

        let why = "2 goals are being built, 9 parts wait for the critic".to_owned();
        let seats = Seats { total: 18, working: 2, free: 16, why, fault: true };
        let idle = Some((seats, steered.now - 45 * MINUTE_MS));
        let health = assess(&HealthInputs { idle, ..steered });
        assert_eq!(issue_ids(&health), [(IDLE_NO_WORK, IssueSeverity::Warn)]);
        let says = "16 of 18 agents have been free for 45m00s: 2 goals are being built, 9 parts wait for the critic.";
        assert_eq!(health.issues[0].detail, says);
    }

    #[test]
    fn provider_queue_pressure_is_constrained_not_a_fault() {
        let inputs = HealthInputs {
            provider: ProviderPressure {
                waiting: 4,
                streams: 2,
                in_use: 2,
                longest_wait_ms: 30_000,
                turns_per_min: Some(120),
                ..ProviderPressure::default()
            },
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        assert_eq!(issue_ids(&health), [("provider_congested", IssueSeverity::Constrained)]);
        assert_eq!(health.overall, HealthOverall::Constrained);
        assert!(health.healthy(), "provider pressure is a constraint, not a fault");

        let stalled = HealthInputs {
            provider: ProviderPressure {
                waiting: 4,
                streams: 2,
                in_use: 0,
                longest_wait_ms: 6 * 60_000,
                turns_per_min: Some(0),
                ..ProviderPressure::default()
            },
            ..healthy_inputs()
        };
        let health = assess(&stalled);
        assert_eq!(issue_ids(&health), [("provider_stalled", IssueSeverity::Warn)]);
        assert!(!health.healthy());
    }

    #[test]
    fn idle_agents_are_flagged_when_work_waits_or_the_gate_is_backed_up() {
        let runnable = HealthInputs {
            agents: AgentStats { total: 4, idle: 2, ..AgentStats::default() },
            work: WorkStats { open_tasks: 2, ready: 2, ..WorkStats::default() },
            passed_over: PassedOver { tasks: 1, agents: 1, oldest_ms: 6 * MINUTE_MS },
            last_task_change_ms: 1000,
            ..healthy_inputs()
        };
        let health = assess(&runnable);
        assert_eq!(issue_ids(&health), [("idle_runnable", IssueSeverity::Warn)]);

        let behind_gate = HealthInputs {
            gate: GateStats {
                queued: 2,
                active_attempts: 1,
                cap: 2,
                oldest_wait_ms: 11 * MINUTE_MS,
                ..GateStats::default()
            },
            agents: AgentStats { total: 60, idle: 30, thinking: 1, ..AgentStats::default() },
            work: WorkStats { open_tasks: 2, gate: 2, ..WorkStats::default() },
            last_task_change_ms: 1000,
            gate_full: true,
            ..healthy_inputs()
        };
        let health = assess(&behind_gate);
        assert_eq!(issue_ids(&health), [("idle_behind_gate", IssueSeverity::Warn)]);
        assert!(health.issues[0].detail.contains("30 of 60 agents are idle"), "{}", health.issues[0].detail);

        // As many tasks as that wait to land: they are what the agents did last.
        let waiting = WorkStats { open_tasks: 15, gate: 15, ..WorkStats::default() };
        let landing = HealthInputs { gate_full: false, work: waiting, ..behind_gate.clone() };
        assert_eq!(issue_ids(&assess(&landing)), [("idle_behind_gate", IssueSeverity::Warn)]);

        // Two entries in a gate with room hold up nobody: there is nothing to do for the others.
        let health = assess(&HealthInputs { gate_full: false, ..behind_gate });
        assert_eq!(issue_ids(&health), [(IDLE_NO_WORK, IssueSeverity::Constrained)]);
        assert!(health.healthy() && health_limit(&health).is_none(), "said, but no fault and no banner");
    }

    #[test]
    fn stale_idle_and_orphaned_agents_are_reported() {
        let inputs = HealthInputs {
            agents: AgentStats {
                total: 6,
                idle_with_task: 1,
                stale_working: 2,
                orphaned_running: 1,
                ..AgentStats::default()
            },
            work: WorkStats { open_tasks: 3, running: 1, ..WorkStats::default() },
            stale_sample: vec!["builder-01".into(), "builder-02".into()],
            stale_oldest_at: Some(2_000_000),
            idle_with_task_sample: vec!["builder-03 (T-003)".into()],
            orphaned_sample: vec!["T-004".into()],
            last_task_change_ms: 1000,
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        let ids: Vec<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert!(
            ids.contains(&"agent_stale") && ids.contains(&"agent_idle_with_task") && ids.contains(&"task_orphaned")
        );
        let stale = health.issue("agent_stale").unwrap();
        assert_eq!(stale.since_ms, Some(2_000_000));
        assert!(stale.detail.contains("builder-01"), "{}", stale.detail);
    }

    #[test]
    fn no_progress_and_planner_inflation_are_flagged() {
        let stuck = HealthInputs {
            gate: GateStats { cap: 1, merges_30m: 0, ..GateStats::default() },
            work: WorkStats { open_tasks: 2, ready: 2, ..WorkStats::default() },
            last_task_change_ms: 31 * MINUTE_MS,
            ..healthy_inputs()
        };
        let health = assess(&stuck);
        assert_eq!(issue_ids(&health), [("no_progress", IssueSeverity::Warn)]);

        let inflating = HealthInputs {
            gate: GateStats {
                queued: 1,
                active_attempts: 1,
                cap: 1,
                oldest_wait_ms: 60_000,
                merges_15m: 0,
                ..GateStats::default()
            },
            agents: AgentStats { total: 1, tool: 1, ..AgentStats::default() },
            work: WorkStats { open_tasks: 1, gate: 1, ..WorkStats::default() },
            feeder_asks_15m: 2,
            last_task_change_ms: 1000,
            ..healthy_inputs()
        };
        let health = assess(&inflating);
        assert_eq!(issue_ids(&health), [("planner_inflation", IssueSeverity::Warn)]);
    }

    #[test]
    fn status_text_contradicting_live_facts_is_caught() {
        let health = RunHealth {
            overall: HealthOverall::Warn,
            gate: GateStats {
                queued: 2,
                active_attempts: 0,
                cap: 1,
                oldest_wait_ms: 6 * MINUTE_MS,
                ..GateStats::default()
            },
            work: WorkStats { open_tasks: 2, gate: 2, ..WorkStats::default() },
            agents: AgentStats { total: 3, stale_working: 1, ..AgentStats::default() },
            ..RunHealth::default()
        };
        for text in ["Graph drained", "Gate backlog cleared", "The merge gate queue is empty"] {
            let why = status_contradicts_health(text, &health);
            assert!(why.is_some(), "{text}");
            assert!(why.unwrap().contains("2 tasks are still open"), "{text}");
        }
        assert!(status_contradicts_health("Spend is past today's target", &health).is_none());

        let clear_gate = RunHealth {
            gate: GateStats { cap: 1, ..GateStats::default() },
            work: WorkStats { open_tasks: 1, running: 1, ..WorkStats::default() },
            ..RunHealth::default()
        };
        assert!(status_contradicts_health("Gate backlog cleared", &clear_gate).is_none(), "the gate itself is clear");
        assert!(status_contradicts_health("Graph drained", &clear_gate).is_some(), "one task is still running");
        assert!(status_contradicts_health("Graph drained", &RunHealth::default()).is_none());
    }

    #[test]
    fn desk_status_cards_expire_and_disappear_when_contradicted() {
        let item = |id: i64| Item {
            event: EventRow {
                run_id: None,
                id,
                at: 1_000,
                level: Level::Warn,
                kind: "owner".into(),
                subject: "scope".into(),
                title: "The scope changed".into(),
                detail: String::new(),
                link: String::new(),
            },
            class: rules::Class::Owner(Matter::Scope),
            count: 1,
            ids: vec![id],
            own: true,
        };
        let triage = Triage { owner: vec![item(1)], machine: Vec::new() };
        let status = |id: i64, title: &str, created_at: i64| CardRow {
            id,
            run_id: 1,
            kind: CardKind::Status,
            matter: Matter::Scope,
            source: "desk".into(),
            title: title.into(),
            line: String::new(),
            options: serde_json::json!([]),
            details: String::new(),
            waiting: String::new(),
            covers: vec![1],
            asks: Vec::new(),
            state: andaime_store::CardState::Open,
            created_at,
            updated_at: created_at,
            answer: None,
            answered_at: None,
            closed_why: String::new(),
        };
        let now = 10_000_000;
        let healthy = RunHealth::default();
        let (_, shown) = desk(triage.clone(), &[status(1, "The scope is settled", now - 1_000)], &healthy, now);
        assert_eq!(shown.statuses.len(), 1);
        let (_, expired) =
            desk(triage.clone(), &[status(1, "The scope is settled", now - STATUS_CARD_TTL_MS)], &healthy, now);
        assert!(expired.statuses.is_empty(), "a status card older than the TTL is hidden");

        let stalled = RunHealth {
            gate: GateStats { queued: 1, cap: 1, oldest_wait_ms: 6 * MINUTE_MS, ..GateStats::default() },
            work: WorkStats { open_tasks: 1, gate: 1, ..WorkStats::default() },
            ..RunHealth::default()
        };
        let (attention, contradicted) =
            desk(triage.clone(), &[status(1, "Gate backlog cleared", now - 1_000)], &stalled, now);
        assert!(contradicted.statuses.is_empty(), "a contradicted status card is hidden");
        assert_eq!(attention.len(), 1, "the owner item it covered is listed again");
        let (_, truth) = desk(triage, &[status(1, "The gate has 1 queued task", now - 1_000)], &stalled, now);
        assert_eq!(truth.statuses.len(), 1);
    }

    #[tokio::test]
    async fn the_loader_reads_the_gate_queue_and_workers_and_clears_after_the_gate() {
        let kit = crate::run::plan::testkit::Kit::new().await;
        let task = kit.add_task("Wait at the gate").await;
        let gate_id = kit.ctx.store.gate_enter(kit.ctx.run_id, &task).await.unwrap();
        let now = now_ms();
        let workers = WorkerCapacity { eligible: 1, slots_free: 4, ..WorkerCapacity::default() };
        let pressure = ProviderPressure::default();
        let warn =
            load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now + 6 * MINUTE_MS)
                .await
                .unwrap();
        assert_eq!(issue_ids(&warn), [("gate_starved", IssueSeverity::Warn)]);
        assert_eq!((warn.gate.queued, warn.gate.cap, warn.gate.active_attempts), (1, 1, 0));
        assert!(warn.gate.stalled);
        let bad =
            load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now + 21 * MINUTE_MS)
                .await
                .unwrap();
        assert_eq!(issue_ids(&bad), [("gate_starved", IssueSeverity::Bad)]);

        kit.ctx.store.gate_update(gate_id, andaime_store::GateState::SentBack, &[], "nope", None).await.unwrap();
        let cleared =
            load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now + 22 * MINUTE_MS)
                .await
                .unwrap();
        assert!(!cleared.gate.stalled);
        assert!(cleared.issues.iter().all(|i| i.id != "gate_starved"), "{:?}", cleared.issues);
        // In 22 minutes it may be tomorrow.
        let today = load_run_health(&kit.ctx.store, kit.ctx.run_id, serial(), workers.clone(), &pressure, now_ms())
            .await
            .unwrap();
        assert_eq!(today.gate.sent_back_today, 1);
    }

    #[test]
    fn the_gates_rates_count_what_ended_in_their_windows() {
        let now = 100 * MINUTE_MS;
        let ended = |minutes_ago: i64, state, task: &str| EndedAttempt {
            task_id: task.into(),
            state,
            ended_at: now - minutes_ago * MINUTE_MS,
        };
        let all = [
            ended(1, AttemptState::Merged, "T-001"),
            ended(15, AttemptState::Merged, "T-002"),
            ended(29, AttemptState::Merged, "T-003"),
            ended(31, AttemptState::Merged, "T-004"),
            ended(2, AttemptState::SentBack, "T-005"),
            ended(3, AttemptState::Superseded, "T-005"),
            ended(4, AttemptState::Held, "T-006"),
            ended(16, AttemptState::SentBack, "T-006"),
            ended(90, AttemptState::SentBack, "T-006"),
        ];
        let rates = GateRates {
            merges_15m: 2,
            send_backs_15m: 1,
            holds_15m: 1,
            supersedes_15m: 1,
            merges_30m: 3,
            task_loop: Some(("T-005".into(), 2)),
        };
        assert_eq!(gate_rates(&all, now), rates);
        let recent: Vec<_> = all.into_iter().filter(|a| a.ended_at >= now - GATE_RATES_LOOK_BACK_MS).collect();
        assert_eq!(gate_rates(&recent, now), rates, "what ended before the look-back changes nothing");
    }

    /// A run with a bit of everything, next to another project's: tasks in every state, agents at
    /// work, held and lost, and gate attempts that ended each way.
    async fn mixed() -> crate::run::testkit::Kit {
        let kit = crate::run::testkit::Kit::new().await;
        let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
        let mut ids = Vec::new();
        for n in 0..12 {
            ids.push(kit.add_task(&format!("Task {n}")).await);
        }
        for id in ["builder-01", "builder-02", "builder-03"] {
            kit.add_agent(id).await;
        }
        store.set_agent_work("builder-01", Some("w-01"), Some(&ids[1])).await.unwrap();
        store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
        store.set_agent_hold("builder-02", AgentState::Paused, "looping").await.unwrap();
        for (n, state, owner) in [
            (1, TaskState::Running, Some("builder-01")),
            (2, TaskState::Running, Some("builder-03")),
            (3, TaskState::Merged, None),
            (4, TaskState::Replaced, None),
            (5, TaskState::Paused, None),
            (6, TaskState::Waiting, None),
        ] {
            store.set_task_state(&ids[n], state, Some(owner)).await.unwrap();
        }
        // One attempt sent back, one held, two superseded, one still running; one entry waits.
        for (n, ends) in [(7, "sent_back"), (8, "held"), (9, "superseded"), (10, "running"), (11, "")] {
            let task = &ids[n];
            store.set_task_state(task, TaskState::Gate, None).await.unwrap();
            let entry = store.gate_enter(run, task).await.unwrap();
            let rounds = match ends {
                "" => 0,
                "superseded" => 2,
                _ => 1,
            };
            for no in 0..rounds {
                let (dir, branch) = (format!("d-{task}-{no}"), format!("b-{task}-{no}"));
                let carry = andaime_store::AttemptCarry::default();
                let attempt = store
                    .claim_gate_attempt(entry, no, 0, "w-01", &dir, &branch, "fp", "", carry)
                    .await
                    .unwrap()
                    .unwrap();
                let end = match ends {
                    "sent_back" => andaime_store::AttemptEnd::SentBack,
                    "held" => andaime_store::AttemptEnd::Held,
                    "superseded" => {
                        store.attempt_supersede(attempt.id, "moved", "main moved", 1, 0, 0).await.unwrap().unwrap();
                        continue;
                    }
                    _ => continue,
                };
                let data = andaime_store::TaskData::default();
                assert!(
                    store.gate_attempt_unmerged(attempt.id, entry, task, end, None, "", "no", &data).await.unwrap()
                );
            }
        }
        let other = store.current_run("blog").await.unwrap().id;
        let task = andaime_store::NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: "The blog's own".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: andaime_store::TaskData::default(),
        };
        store.add_tasks(other, vec![task]).await.unwrap().unwrap();
        kit
    }

    /// The health read from the open tasks and the last attempts is what every task and attempt of
    /// the run says, now and as the windows pass over them.
    #[tokio::test]
    async fn the_health_from_the_open_rows_is_the_whole_runs() {
        let kit = mixed().await;
        let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
        let tasks = store.tasks(run).await.unwrap();
        let agents = store.agents(run).await.unwrap();
        let attempts: Vec<EndedAttempt> = store
            .gate_attempts_for_run(run)
            .await
            .unwrap()
            .into_iter()
            .map(|a| EndedAttempt {
                ended_at: a.ended_at.or(a.ready_at).unwrap_or(a.created_at),
                task_id: a.task_id,
                state: a.state,
            })
            .collect();
        assert_eq!((tasks.len(), attempts.len()), (12, 5));
        let workers = WorkerCapacity { eligible: 1, slots_free: 4, ..WorkerCapacity::default() };
        let start = now_ms();
        for minutes in [0, 6, 14, 16, 29, 31, 300] {
            let now = start + minutes * MINUTE_MS;
            let health = load_run_health(store, run, serial(), workers.clone(), &ProviderPressure::default(), now)
                .await
                .unwrap();
            let count = |state| u32::try_from(tasks.iter().filter(|t| t.state == state).count()).unwrap();
            let work = WorkStats {
                open_tasks: 12 - count(TaskState::Merged) - count(TaskState::Replaced),
                ready: count(TaskState::Ready),
                running: count(TaskState::Running),
                gate: count(TaskState::Gate),
                sent_back: count(TaskState::SentBack),
                paused: count(TaskState::Paused),
                waiting: count(TaskState::Waiting),
            };
            assert_eq!(health.work, work, "after {minutes} minutes");
            assert_eq!((work.open_tasks, work.running, work.gate), (10, 2, 3));
            let rates = gate_rates(&attempts, now);
            let gate = &health.gate;
            assert_eq!(
                (gate.merges_15m, gate.send_backs_15m, gate.holds_15m, gate.supersedes_15m, gate.merges_30m),
                (rates.merges_15m, rates.send_backs_15m, rates.holds_15m, rates.supersedes_15m, rates.merges_30m),
                "after {minutes} minutes"
            );
            let lost = tasks.iter().filter(|t| {
                let holds = |a: &AgentRow| Some(&a.id) == t.owner.as_ref() && a.task_id.as_ref() == Some(&t.id);
                t.state == TaskState::Running && now - t.updated_at >= TASK_ORPHANED_MS && !agents.iter().any(holds)
            });
            assert_eq!(health.agents.orphaned_running, u32::try_from(lost.count()).unwrap(), "after {minutes} minutes");
        }
    }

    /// The Overview's page of `kit`'s run, with one cluster to show.
    async fn page(kit: &crate::run::testkit::Kit, spend: Vec<Spend>) -> Overview {
        let config =
            Config::parse("[project]\nname = \"demo\"\n[[clusters]]\nid = \"core\"\nmaster = \"build\"").unwrap();
        let source = OverviewSource::new(Arc::new(config), kit.ctx.store.clone(), Arc::clone(&kit.ctx.hub), vec![]);
        source.snapshot("owner", spend.clone()).await.unwrap().with_spend(spend)
    }

    #[tokio::test]
    async fn a_cluster_lists_its_first_open_tasks_in_plan_order() {
        let kit = mixed().await;
        let page = page(&kit, Vec::new()).await;
        let open: Vec<String> = kit
            .ctx
            .store
            .tasks(kit.ctx.run_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.state.is_open())
            .map(|t| t.title)
            .take(MAX_CLUSTER_TASKS)
            .collect();
        assert_eq!(page.clusters[0].tasks, open);
        assert_eq!(open, ["Task 0", "Task 1", "Task 2"]);
    }

    /// Another project's events are on nobody's page of this one. The machine's own (a worker and
    /// its address, an account and its balance, an item of unknown project) are only for who may
    /// read them.
    #[tokio::test]
    async fn a_page_shows_its_project_and_the_machine_only_to_who_may_read_it() {
        let kit = mixed().await;
        let store = &kit.ctx.store;
        let theirs = store.tasks(store.current_run("blog").await.unwrap().id).await.unwrap().remove(0).id;
        let ours = store.open_tasks(kit.ctx.run_id).await.unwrap().remove(0).id;
        for (level, kind, subject, title, detail) in [
            (Level::Warn, "task", theirs.as_str(), "The blog's task is held", ""),
            (Level::Warn, "task", ours.as_str(), "Our task is held", ""),
            (Level::Warn, "worker", "w-01", "Worker w-01 went offline", "vm-1 from 10.0.0.7"),
            (Level::Info, "worker", "w-02", "Worker w-02 connected", "vm-2 from 10.0.0.8"),
            (Level::Warn, "budget", "deepseek", "deepseek is past its target", ""),
            (Level::Warn, "owner", "infrastructure", "A flag of some run", ""),
        ] {
            let (subject, title, detail) = (subject.to_owned(), title.to_owned(), detail.to_owned());
            store.add_event(andaime_store::NewEvent { level, kind, subject, title, detail, link: "" }).await.unwrap();
        }
        let mut full = page(&kit, vec![spend(Some(1.0), Some(5.0))]).await;
        let (page, agent) = ("/pricing".to_owned(), "builder-01".to_owned());
        full.shots = vec![Shot { page, at: 1, agent, task: None, pictures: Vec::new() }];
        let pictures = full.clone().seen_by(|p| p == Permission::AgentRead);
        assert_eq!((pictures.shots.len(), pictures.spend.len()), (1, 0));

        let admin = serde_json::to_string(&full.clone().seen_by(|_| true)).unwrap();
        assert!(!admin.contains("The blog's task"), "another project's: {admin}");
        for machine in ["Our task is held", "10.0.0.7", "10.0.0.8", "is past its target", "A flag of some run"] {
            assert!(admin.contains(machine), "{machine}: {admin}");
        }
        assert_eq!(serde_json::to_string(&full).unwrap(), admin, "nothing of the trimming is sent");

        let member = full.clone().seen_by(|_| false);
        assert!(member.spend.is_empty() && member.shots.is_empty());
        assert_eq!(member.recent.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["Our task is held"]);
        let desk = member.desk.as_ref().unwrap();
        assert_eq!((desk.machine, desk.machine_items.len()), (1, 1), "its own task's event");
        assert_eq!(member.gate.waiting, full.gate.waiting, "the project's own facts stay");
        let member = serde_json::to_string(&member).unwrap();
        for machine in ["The blog's task", "10.0.0.7", "10.0.0.8", "deepseek", "A flag of some run"] {
            assert!(!member.contains(machine), "{machine}: {member}");
        }

        let events_only = full.clone().seen_by(|p| p == Permission::SystemEventsRead);
        assert!(events_only.spend.is_empty() && !serde_json::to_string(&events_only).unwrap().contains("deepseek"));
        let budget_only = full.seen_by(|p| p == Permission::SystemBudgetRead);
        assert_eq!(budget_only.spend.len(), 1);
        assert!(!serde_json::to_string(&budget_only).unwrap().contains("10.0.0.7"));
        assert!(!demo().seen_by(|_| false).attention.is_empty(), "the sample run has nothing to keep back");
    }

    #[test]
    fn health_issues_carry_cause_evidence_and_distinct_remediations() {
        let inputs = HealthInputs {
            gate: GateStats {
                queued: 2,
                active_attempts: 0,
                cap: 5,
                cap_effective: 3,
                oldest_wait_ms: 6 * MINUTE_MS,
                ..GateStats::default()
            },
            workers: WorkerCapacity { eligible: 3, slots_free: 8, ..WorkerCapacity::default() },
            gate_oldest_at: Some(1_000_000),
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        let issue = health.issue("gate_starved").unwrap();
        assert!(!issue.cause.is_empty(), "every issue names its cause");
        assert!(issue.evidence.contains(&"cap_configured=5".to_owned()), "{:?}", issue.evidence);
        assert!(issue.evidence.contains(&"cap_effective=3".to_owned()), "{:?}", issue.evidence);
        let r = issue.remediation.as_ref().unwrap();
        assert!(r.automatic.is_some() && r.owner.is_some(), "both a safe automatic action and an owner action");
        let line = issue.remediation_line().unwrap();
        assert!(line.contains("automatic:") && line.contains("owner:"), "{line}");

        // The effective cap (3, clamped to the eligible workers) is named in backlog messages.
        let backlog = HealthInputs {
            gate: GateStats {
                queued: 13,
                active_attempts: 1,
                cap: 5,
                cap_effective: 3,
                oldest_wait_ms: 2 * MINUTE_MS,
                ..GateStats::default()
            },
            agents: AgentStats { total: 2, tool: 1, ..AgentStats::default() },
            work: WorkStats { open_tasks: 13, running: 1, gate: 13, ..WorkStats::default() },
            ..healthy_inputs()
        };
        let b = assess(&backlog);
        let issue = b.issue("gate_backlog").unwrap();
        assert!(issue.detail.contains("of 3 attempts active"), "{}", issue.detail);
        assert!(issue.remediation.as_ref().unwrap().owner.as_deref().unwrap().contains("configured 5, effective 3"));
        let att = health_attention(issue);
        assert!(att.detail.contains("automatic:") && att.detail.contains("owner:"), "{}", att.detail);
        let limit = health_limit(&b).unwrap();
        assert!(limit.detail.contains("increase_gate_capacity"), "{}", limit.detail);
    }

    #[test]
    fn provider_rate_limits_and_bad_turns_are_reported_with_clear_causes() {
        let inputs = HealthInputs {
            provider: ProviderPressure {
                rate_limited_window: 12,
                concurrency_limited_window: 6,
                quota_limited_window: 1,
                reduced_concurrency: vec!["vela (1/4)".into()],
                limited_accounts: vec!["vela".into()],
                paused_ms: 500,
                last_limit_ms_ago: Some(2_000),
                ..ProviderPressure::default()
            },
            lazy_turns_15m: 14,
            truncated_turns_15m: 9,
            bad_turns_15m: 30,
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        let issue = health.issue("provider_rate_limited").unwrap();
        assert_eq!(issue.severity, IssueSeverity::Bad, "quota plus a collapsed effective concurrency is bad");
        assert!(issue.cause.contains("rate or concurrency"));
        assert!(issue.detail.contains("vela (1/4)"), "{}", issue.detail);
        assert!(issue.evidence.iter().any(|e| e == "concurrency_limited_15m=6"));
        let r = issue.remediation.as_ref().unwrap();
        assert!(r.automatic.as_ref().unwrap().contains("effective concurrency"));
        assert!(r.owner.as_ref().unwrap().contains("shared-account quota"));
        let bad = health.issue("bad_turn_storm").unwrap();
        assert_eq!(bad.severity, IssueSeverity::Warn);
        assert!(bad.detail.contains("14 lazy") && bad.detail.contains("9 cut-off"), "{}", bad.detail);
        assert!(bad.remediation.as_ref().unwrap().automatic.is_some());

        // Telemetry applied to a pressure snapshot feeds the same issue.
        let mut p = ProviderPressure::default();
        p.apply_telemetry(&[andaime_provider::LimitTelemetry {
            account: "vela".into(),
            max_concurrency: 4,
            effective_concurrency: 1,
            rate_limited_15m: 6,
            concurrency_limited_15m: 6,
            quota_limited_15m: 0,
            overloaded_15m: 0,
            last_limit_ago_ms: Some(1_000),
        }]);
        assert_eq!(p.reduced_concurrency, ["vela (1/4)"]);
        let telemetry_health = assess(&HealthInputs { provider: p.clone(), ..healthy_inputs() });
        let full = telemetry_health.issue("provider_rate_limited").unwrap();
        assert_eq!(full.severity, IssueSeverity::Constrained, "all its places are used: no fault");
        p.overloaded_window = 3;
        let ill = assess(&HealthInputs { provider: p, ..healthy_inputs() });
        assert_eq!(ill.issue("provider_rate_limited").unwrap().severity, IssueSeverity::Warn);

        // Everything clears when the window has no limits and no collapse.
        let clean = assess(&HealthInputs { ..healthy_inputs() });
        assert!(clean.issue("provider_rate_limited").is_none() && clean.issue("bad_turn_storm").is_none());
    }

    #[test]
    fn ghost_working_agents_are_reported() {
        let inputs = HealthInputs {
            agents: AgentStats { total: 3, thinking: 1, ghost_working: 1, ..AgentStats::default() },
            ghost_sample: vec!["builder-03".into()],
            ..healthy_inputs()
        };
        let health = assess(&inputs);
        let issue = health.issue("agent_ghost").unwrap();
        assert_eq!(issue.severity, IssueSeverity::Warn);
        assert!(issue.detail.contains("builder-03"), "{}", issue.detail);
        assert!(issue.cause.contains("ghost"));
        assert!(issue.remediation.as_ref().unwrap().automatic.as_deref().unwrap().contains("parks"));
    }

    #[test]
    fn phases_are_labelled_and_placed() {
        let p = phases(&["discover".into(), "ship-it".into(), "run".into()], 1);
        let got: Vec<_> = p.iter().map(|p| (p.label.as_str(), p.state)).collect();
        assert_eq!(
            got,
            [("Discover", PhaseState::Done), ("Ship-it", PhaseState::Current), ("Run and improve", PhaseState::Next)]
        );
    }

    #[test]
    fn what_waits_because_the_gate_is_full_is_not_passed_over() {
        let task = |id: &str, kind: &str, mends: u32| TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: "A task".into(),
            kind: kind.into(),
            priority: "normal".into(),
            state: TaskState::Ready,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: andaime_store::TaskData { mends, ..andaime_store::TaskData::default() },
        };
        let agent = AgentRow {
            id: "builder-01".into(),
            run_id: 1,
            cluster: "build".into(),
            role: "builder".into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: None,
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: serde_json::json!({}),
            origin: andaime_store::AgentOrigin::Configured,
        };
        let of = |tasks: &[TaskRow], full| PassedOver::of(tasks, &[&agent], full, 9).tasks;
        let page = [task("T-1", "build", 0)];
        assert_eq!((of(&page, false), of(&page, true)), (1, 0));
        let others = [task("T-2", "research", 0), task("T-3", "build", 4)];
        assert_eq!(of(&others, true), 2, "research lands by itself, and what is urgent is begun all the same");
    }

    #[test]
    fn rates_print_whole_numbers_plainly() {
        assert_eq!(fmt_rate(6.0), "6");
        assert_eq!(fmt_rate(0.5), "0.5");
    }
}
