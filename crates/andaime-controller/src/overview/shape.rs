//! What the page is sent: the shape that `panel/src/types.ts` names too.

use super::attention::MAX_ATTENTION;
use crate::auth::Permission;
use crate::run::Spend;
use crate::run::budget::low_balance_title;
use crate::run::prove::shown::Shown;
use crate::run::prove::{look, wave};
use crate::run::results::Stamp;
use crate::run::seats::Seats;
use crate::run::shots::Shot;
use crate::services::ServiceUse;
use andaime_store::{AgentState, CardKind, EventRow, Level, Matter};
use serde::Serialize;
use std::collections::HashMap;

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

/// The Overview's fields with only what is surely the project's own: not what the machine does for
/// every project (its workers and their addresses, its accounts, capacity and throughput) and no
/// event of unknown project.
#[derive(Clone, Debug)]
pub struct Own {
    pub(super) attention: Vec<Attention>,
    pub(super) desk: Desk,
    pub(super) recent: Vec<EventRow>,
    pub(super) limit: Option<Limit>,
    /// The project's own health, without the machine's workers and provider accounts.
    pub(super) healthy: bool,
}

impl Overview {
    /// What a caller who `may` do only so much sees of a whole Overview. One who reads the project
    /// but not the machine's events, fleet, providers and budget gets the project's own lists,
    /// health and totals, and no account's spend or balance. It only picks from what was built, so
    /// one Overview serves every caller.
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
        // The fleet, the providers' capacity and its throughput are the machine's, for who may
        // read them on the Fleet and Providers pages; a project's member sees its own work only.
        if !self.demo {
            if !may(Permission::SystemFleetRead) {
                self.workers = Workers::default();
                if let Some(mesh) = self.mesh.as_mut() {
                    mesh.workers.clear();
                }
            }
            if !may(Permission::SystemProvidersRead) {
                self.slots = Slots::default();
                self.throughput = Throughput::default();
            }
        }
        // The whole lists hold both the machine's events and its limits and warnings, and
        // `controller.healthy` speaks for the machine's workers and accounts too.
        if let Some(own) = self.own.take()
            && !(budget && may(Permission::SystemEventsRead))
        {
            self.attention = own.attention;
            self.desk = Some(own.desk);
            self.recent = own.recent;
            self.limit = own.limit;
            self.controller.healthy = own.healthy;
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
    pub(super) fn show(&mut self, pictures: &HashMap<i64, Vec<Shot>>) {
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

impl Agents {
    /// Counts `n` agents in `state` in its slot and in `total`. Every stored state counts toward
    /// `total` (idle and stopped included); states the Overview does not show keep out of the slots.
    pub(super) fn add(&mut self, state: &str, n: u32) {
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

    pub(super) fn plus(self, o: &Self) -> Self {
        Self {
            total: self.total.saturating_add(o.total),
            thinking: self.thinking.saturating_add(o.thinking),
            tools: self.tools.saturating_add(o.tools),
            queued: self.queued.saturating_add(o.queued),
            paused: self.paused.saturating_add(o.paused),
        }
    }
}
