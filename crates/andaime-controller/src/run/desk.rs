//! The owner's desk: what needs the owner, said in a few words and answered with a click.
//!
//! Two layers. The **rules in code** ([`rules`]) always apply, model or not: only a closed list
//! of matters (spend, scope, approval, security, infrastructure) is ever the owner's; resolved
//! items leave the list, identical ones collapse; the machine's own work (stuck agents, failed
//! tools, send-backs, holds, re-plans) never becomes a card, and what of it stays open with
//! nobody acting on it is handed back to the overseer as an escalation.
//!
//! The **desk agent** is a control session of its own (role `desk`, booked as such), run when
//! something new needs the owner: a question the overseer asked with `ask_owner`, or an owner
//! item no card covers yet. At most one pass every `[desk] every_secs` (60 s), what arrived
//! meanwhile in one pass; never past the budget's cap. It writes cards only through tools with
//! strict schemas: a **decision card** (a short question, two or three options with a one-line
//! consequence each, one recommended, each doing one thing: a message to the overseer or a run
//! action) or a **status card** (a headline and one short line). It may merge or reword the
//! overseer's questions, never invent one outside the owner's matters.
//!
//! The owner answers a decision card with `POST /api/decisions/{id}` (`run::api`): the choice is
//! recorded, its action done through the panel's own code paths, and the answer of any question
//! of the overseer goes back to it as the owner's escalation, so it acts on it. Until then the
//! machine goes on with everything the question does not hold up.

pub mod rules;

use super::done::is_done;
use super::journal::{StoreJournal, encode_packet};
use super::overseer::{DATA_NOTE, digest};
use super::plan::{CONTROL_CLUSTER, ControllerHost, control_priority, ended_label, held, quote, run_control_session};
use super::{Caller, ControllerTool, ModelRole, RunCtx, RunEvent, Unavailable, run_paused};
use crate::overview::{RunHealth, STATUS_CARD_TTL_MS, health_now, status_contradicts_health};
use andaime_agent::{Ended, HostResult, PathRules, Role, Saved, Spec, Ticket, system_prompt};
use andaime_core::ToolSpec;
use andaime_store::{AgentState, CardKind, CardRow, Level, Matter, NewAgent, NewCard, NewEvent, StoreError, now_ms};
use async_trait::async_trait;
use rules::{Class, Triage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::Instant;

pub use super::names::DESK;

/// The session kind of a desk pass.
const DESK_KIND: &str = "desk";
/// Most turns of one pass: it writes a few cards and finishes.
const DESK_TURNS: u32 = 8;
/// The machine's items still open this long are handed back to the overseer.
const HAND_BACK_AFTER_MS: i64 = 10 * 60_000;
/// Most items one hand-back lists.
const MAX_HAND_BACK: usize = 8;
/// Items and questions the desk remembers having seen; the oldest are forgotten first.
const MAX_REMEMBERED: usize = 1024;
/// Most questions of the overseer waiting for the owner at once.
pub(crate) const MAX_OPEN_ASKS: usize = 5;
/// A decision card's question, at most, in words; a status card's headline.
const QUESTION_WORDS: usize = 16;
const HEADLINE_WORDS: usize = 13;
/// An option's label, in words.
const LABEL_WORDS: usize = 4;
/// One line: a consequence, a status line, what waits.
const LINE_CHARS: usize = 120;
/// Folded details, and a message the desk drafts for the overseer.
const DETAILS_CHARS: usize = 600;
/// An item's title or detail in the desk's packet.
const ITEM_CHARS: usize = 300;

/// The owner's matters, for prompts and refusals.
pub(crate) const MATTERS: &str = "spend (the budget, its cap, the balance), scope (the goal, going past the milestone), \
                                  approval (accounts, DNS, real payments, publishing, legal text, production machines, \
                                  mail), security (a finding, a sandbox problem) or infrastructure (a worker, machine or \
                                  port only the owner can provide)";

/// What one option of a card does when the owner picks it. Nothing that spends, deploys, merges
/// or creates accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Answers the overseer's question: the answer goes back to it.
    Answer,
    /// A message to the overseer, in the owner's voice.
    MessageOverseer {
        text: String,
    },
    PauseRun,
    ResumeRun,
    PauseCluster {
        cluster: String,
    },
    RestartAgent {
        agent: String,
    },
    /// Drains a worker: `finish` lets running calls finish and takes no new work; `evacuate`
    /// also stops, checkpoints and moves its agents before draining.
    DrainWorker {
        worker: String,
        mode: String,
    },
    /// Verifies a worker with a doctor and undrains it only if healthy.
    UndrainWorker {
        worker: String,
    },
    /// Full safe worker repair: drain, evacuate agents, repair the workspace (corrupt checkouts
    /// are quarantined, never deleted), verify with doctor, clear quarantine and undrain.
    RepairWorker {
        worker: String,
    },
    /// Runs the worker's read-only workspace doctor and stores its report.
    DoctorWorker {
        worker: String,
    },
    /// Works on a stuck outcome again (`go`), or leaves it as it is.
    Outcome {
        id: String,
        go: bool,
    },
    /// Says something about what was made of the owner's brief.
    Brief {
        say: super::prove::look::Say,
    },
    /// Says whether an outcome that only the owner can judge looks finished. If not (`good` is false), the
    /// answer comes with what they want to be different.
    Look {
        id: String,
        good: bool,
    },
}

impl Action {
    /// Whether the owner's answer comes with words of their own.
    #[must_use]
    pub fn takes_words(&self) -> bool {
        matches!(self, Self::Look { good: false, .. })
    }

    /// What a click does, for the panel.
    #[must_use]
    pub fn does(&self) -> String {
        match self {
            Self::Answer => "Answers the overseer".into(),
            Self::MessageOverseer { text } => format!("Tells the overseer: {text}"),
            Self::PauseRun => "Pauses the run".into(),
            Self::ResumeRun => "Resumes the run".into(),
            Self::PauseCluster { cluster } => format!("Pauses the cluster {cluster}"),
            Self::RestartAgent { agent } => format!("Restarts {agent} from its checkpoint"),
            Self::DrainWorker { worker, mode } if mode == "evacuate" => {
                format!("Evacuates worker {worker}: stops its agents, checkpoints and moves them, then drains it")
            }
            Self::DrainWorker { worker, .. } => {
                format!("Drains worker {worker}: lets running calls finish and takes no new work")
            }
            Self::UndrainWorker { worker } => {
                format!("Runs the doctor on worker {worker} and undrains it only if healthy")
            }
            Self::RepairWorker { worker } => format!(
                "Repairs worker {worker}: drains, evacuates its agents, repairs and verifies the workspace, then undrains it if healthy"
            ),
            Self::DoctorWorker { worker } => format!("Runs the workspace doctor on worker {worker} (read-only)"),
            Self::Outcome { id, go: true } => format!("Works on the outcome {id} again"),
            Self::Outcome { id, go: false } => format!("Leaves the outcome {id} as it is"),
            Self::Brief { say } => say.does(),
            Self::Look { id, good: true } => format!("Counts {id} as done"),
            Self::Look { id, good: false } => format!("Adds tasks for {id} with your words"),
        }
    }
}

/// Strong action verbs that a `message_overseer` option must not promise: a message only tells
/// the overseer words and changes nothing on its own. `stop` is omitted on purpose (scope
/// options such as "Stop at M0" are ordinary messages).
fn misleading_message_action(text: &str) -> Option<&'static str> {
    const VERBS: &[&str] = &[
        "drain",
        "undrain",
        "evacuate",
        "reprovision",
        "rebuild",
        "repair",
        "quarantine",
        "revoke",
        "rekey",
        "restart",
        "reboot",
        "reset",
    ];
    let lower = text.to_ascii_lowercase();
    lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).find_map(|word| {
        VERBS.iter().copied().find(|verb| {
            word == *verb || word.strip_suffix('s') == Some(*verb) || word.strip_suffix("ed") == Some(*verb)
        })
    })
}

/// One option of a decision card, as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardOption {
    /// `a`, `b` or `c`: what the owner's answer names.
    pub key: String,
    pub label: String,
    pub consequence: String,
    pub recommended: bool,
    pub action: Action,
}

/// A card's options, read back. A card whose options cannot be read has none, and the error is
/// logged: callers keep their answer (no options) instead of failing the whole page.
#[must_use]
pub fn card_options(card: &CardRow) -> Vec<CardOption> {
    match serde_json::from_value(card.options.clone()) {
        Ok(options) => options,
        Err(e) => {
            tracing::error!(card = card.id, error = %e, "a card's options cannot be read");
            Vec::new()
        }
    }
}

/// Who wrote a card from the overseer's `ask_owner`.
pub const FROM_OVERSEER: &str = "overseer";

/// The desk's settings.
#[derive(Clone, Debug)]
pub struct Desk {
    /// At most one pass this often.
    pub every: Duration,
}

#[derive(Debug, thiserror::Error)]
enum DeskError {
    #[error(transparent)]
    Unavailable(#[from] Unavailable),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Journal(#[from] andaime_agent::JournalError),
}

/// What the desk remembers between passes.
#[derive(Debug, Default)]
struct Memory {
    /// Owner items a finished pass saw: they start no pass again.
    seen: BTreeSet<i64>,
    /// Questions of the overseer a finished pass saw.
    asked: BTreeSet<i64>,
    /// The machine's items handed back to the overseer.
    handed: BTreeSet<i64>,
    /// The UTC day the desk last said it waits for the next one.
    capped_on: Option<String>,
    /// Whether it said that no model is configured for it.
    unconfigured: bool,
}

fn remember(set: &mut BTreeSet<i64>, id: i64) {
    set.insert(id);
    while set.len() > MAX_REMEMBERED {
        set.pop_first();
    }
}

/// Runs the desk until the run shuts down or is done. It listens to the run's events from this
/// call on, before the future is first polled.
pub fn run_desk(ctx: RunCtx, desk: Desk) -> impl Future<Output = ()> + Send {
    let events = ctx.events.subscribe();
    desk_loop(ctx, desk, events)
}

async fn desk_loop(ctx: RunCtx, desk: Desk, mut events: broadcast::Receiver<RunEvent>) {
    let every = desk.every.max(Duration::from_secs(1));
    let mut memory = Memory::default();
    let mut last: Option<Instant> = None;
    // After a (re)start the desk has not looked yet.
    let mut next = Instant::now();
    loop {
        tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            e = events.recv() => {
                match e {
                    // A question for the owner: a pass once the last one is `every` old.
                    Ok(RunEvent::Desk) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        next = next.min(last.map_or_else(Instant::now, |t| t + every));
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
                continue;
            }
            () = tokio::time::sleep_until(next) => {}
        }
        if is_done(&ctx).await {
            tracing::info!("the run is done: the desk stops");
            return;
        }
        // A paused run calls no model from the desk: nothing is written to the owner's desk.
        if run_paused(&ctx).await {
            next = Instant::now() + every;
            continue;
        }
        last = Some(Instant::now());
        next = Instant::now() + every;
        if let Err(e) = pass(&ctx, &mut memory, now_ms()).await {
            tracing::error!(error = %e, "a desk pass failed");
        }
    }
}

/// The workers online now.
fn online(ctx: &RunCtx) -> HashSet<String> {
    ctx.hub.live_workers().into_iter().map(|w| w.id).collect()
}

/// One pass at `now`: the rules in code, then the desk agent if something new needs the owner.
async fn pass(ctx: &RunCtx, memory: &mut Memory, now: i64) -> Result<(), DeskError> {
    let spend = ctx.models.spend();
    let no_spend = spend.is_empty();
    let triage = rules::gather(&ctx.store, ctx.run_id, online(ctx), spend, now).await?;
    let health = health_now(ctx, now).await?;
    let mut cards = ctx.store.open_cards(ctx.run_id).await?;
    let owner = triage.owner_ids();
    // With no budgeted provider there is no spend for the owner to watch: its old cards go. A
    // desk status card also leaves when it expires or when the live facts contradict its words.
    let gone = |card: &CardRow| -> Option<String> {
        if no_spend && card.matter == Matter::Spend {
            return Some("no budgeted provider is configured".to_owned());
        }
        if let Some(why) = moot(card, &owner) {
            return Some(why.to_owned());
        }
        let desk_only = card.source != FROM_OVERSEER && card.asks.is_empty();
        if desk_only && card.kind == CardKind::Status {
            if now.saturating_sub(card.created_at) >= STATUS_CARD_TTL_MS {
                return Some(format!(
                    "expired after {} minutes; the run's facts may have changed",
                    STATUS_CARD_TTL_MS / 60_000
                ));
            }
            if let Some(why) = status_contradicts_health(&format!("{} {}", card.title, card.line), &health) {
                return Some(format!("the live run facts contradict it: {why}"));
            }
        }
        None
    };
    for card in &cards {
        if let Some(why) = gone(card) {
            ctx.store.close_card(card.id, &why).await?;
        }
    }
    cards.retain(|c| gone(c).is_none());
    hand_back(ctx, &triage, memory, now);

    let covered: HashSet<i64> = cards.iter().flat_map(|c| c.covers.iter().copied()).collect();
    let new_item =
        triage.owner.iter().any(|i| !i.ids.iter().any(|id| covered.contains(id) || memory.seen.contains(id)));
    let new_ask = cards.iter().any(|c| c.source == FROM_OVERSEER && !memory.asked.contains(&c.id));
    // Held by the owner (the center paused): the rules go on, the cards wait.
    if (!new_item && !new_ask) || held(ctx, &ctx.names.desk()).await {
        return Ok(());
    }
    match session(ctx, &triage, &cards, &health).await {
        Ok(true) => {
            for id in owner.keys() {
                remember(&mut memory.seen, *id);
            }
            for c in cards.iter().filter(|c| c.source == FROM_OVERSEER) {
                remember(&mut memory.asked, c.id);
            }
        }
        // Out of turns, failed or parked: the next pass tries again.
        Ok(false) => {}
        Err(DeskError::Unavailable(Unavailable::OverBudget { provider })) => {
            let today = super::budget::utc_day(now);
            if memory.capped_on.as_deref() != Some(today.as_str()) {
                memory.capped_on = Some(today);
                let detail = format!(
                    "The {provider} budget for today is used up: until 00:00 UTC the attention list shows the items as \
                     they are, sorted by the rules in code."
                );
                record(ctx, Level::Note, "The desk waits for tomorrow", detail).await;
            }
        }
        Err(DeskError::Unavailable(Unavailable::NotConfigured(_))) => {
            if !memory.unconfigured {
                memory.unconfigured = true;
                record(ctx, Level::Warn, "No model is configured for the desk", String::new()).await;
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Why an open card is moot now, if it is: a card of the desk whose owner items are all
/// resolved. The overseer's questions stay until the owner answers them.
fn moot(card: &CardRow, owner: &HashMap<i64, Matter>) -> Option<&'static str> {
    let desk_only = card.source != FROM_OVERSEER && card.asks.is_empty();
    (desk_only && !card.covers.is_empty() && card.covers.iter().all(|id| !owner.contains_key(id)))
        .then_some("what it covers is resolved")
}

/// The machine's items to hand back to the overseer now: still open after
/// [`HAND_BACK_AFTER_MS`], of a kind nothing else tells it about, and not handed back before.
fn due_hand_backs<'a>(triage: &'a Triage, handed: &BTreeSet<i64>, now: i64) -> Vec<&'a rules::Item> {
    triage
        .machine
        .iter()
        .filter(|i| rules::hand_back(i) && now - i.event.at >= HAND_BACK_AFTER_MS && !handed.contains(&i.event.id))
        .take(MAX_HAND_BACK)
        .collect()
}

/// Hands the machine's open items back to the overseer, in one escalation.
fn hand_back(ctx: &RunCtx, triage: &Triage, memory: &mut Memory, now: i64) {
    let due = due_hand_backs(triage, &memory.handed, now);
    if due.is_empty() {
        return;
    }
    let lines: Vec<String> = due
        .iter()
        .map(|i| {
            let times = if i.count > 1 { format!(" ({}x)", i.count) } else { String::new() };
            if i.event.detail.is_empty() {
                format!("{}{times}", i.event.title)
            } else {
                format!("{}{times}: {}", i.event.title, i.event.detail)
            }
        })
        .collect();
    let reason =
        format!("Still open after 10 minutes; the machine's to resolve, never the owner's: {}", lines.join("; "));
    for i in due {
        remember(&mut memory.handed, i.event.id);
    }
    tracing::info!(items = lines.len(), "the desk hands items back to the overseer");
    ctx.emit(RunEvent::Escalation { agent: DESK.into(), reason });
}

async fn record(ctx: &RunCtx, level: Level, title: &str, detail: String) {
    let event =
        NewEvent { level, kind: "desk", subject: ctx.names.desk(), title: title.into(), detail, link: "overview" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::error!(error = %e, "recording a desk event failed");
    }
}

/// One desk session on the packet, ended by `finish_desk`. Returns whether it finished so.
async fn session(ctx: &RunCtx, triage: &Triage, cards: &[CardRow], health: &RunHealth) -> Result<bool, DeskError> {
    let routes = ctx.models.routes(ModelRole::Desk)?;
    let desk = ctx.names.desk();
    let agent = NewAgent { id: desk.clone(), run_id: ctx.run_id, cluster: CONTROL_CLUSTER.into(), role: "desk".into() };
    ctx.store.upsert_agent(agent).await?;
    let packet = packet(ctx, triage, cards).await?;
    let session = ctx.store.start_agent_session(&desk, DESK_KIND, None, &encode_packet(&packet)?).await?;
    let shared = Arc::new(Pass::new(ctx, triage, cards, health));
    let tools = tools(&shared);
    let spec = Spec {
        agent: desk.clone(),
        session,
        role: Role::Desk,
        system: system_prompt(Role::Desk, None),
        tools: tools.iter().map(|t| t.spec()).collect(),
        parallel: HashSet::new(),
        rules: PathRules::default(),
        ladder: ctx.settings.ladder,
        compact_at_pct: ctx.settings.compact_at_pct,
        max_turns: ctx.settings.max_turns.min(DESK_TURNS),
        ticket: Ticket {
            agent: desk.clone(),
            what: "desk".into(),
            priority: control_priority(ctx.models.as_ref()),
            unblocks: 0,
        },
    };
    let caller = Caller { agent: desk.clone(), session, role: Role::Desk, task: None };
    let host = Arc::new(ControllerHost::new(ctx.clone(), caller, tools, None));
    let journal = Arc::new(StoreJournal::new(ctx.clone(), &desk, session));
    let ended = run_control_session(ctx, spec, routes, host, journal, Saved::new(packet)).await;
    ctx.store.end_agent_session(&desk, session, ended_label(&ended)).await?;
    ctx.store.set_agent_activity(&desk, AgentState::Idle, "").await?;
    if !matches!(ended, Ended::Finished | Ended::Stopped) {
        record(ctx, Level::Note, "A desk pass did not finish", format!("{ended:?}")).await;
    }
    Ok(ended == Ended::Finished)
}

/// A card's options in the packet, one per line.
fn option_lines(card: &CardRow) -> String {
    let mut out = String::new();
    for o in card_options(card) {
        let mark = if o.recommended { " (recommended)" } else { "" };
        let _ = writeln!(out, "  - {}{mark}: {}", quote(&o.label, 60), quote(&o.consequence, LINE_CHARS));
    }
    out
}

/// The desk's packet: the overseer's digest of the run, then what is the owner's.
async fn packet(ctx: &RunCtx, triage: &Triage, cards: &[CardRow]) -> Result<String, StoreError> {
    let run = digest(ctx, &VecDeque::new(), &HashSet::new()).await?;
    let mut d = String::with_capacity(run.len() + 4096);
    d.push_str(&run);
    d.push_str("\n# The owner's desk\n\n");
    let _ = writeln!(d, "{DATA_NOTE}");

    d.push_str("\n## Questions from the overseer to the owner\n\n");
    let asks: Vec<&CardRow> = cards.iter().filter(|c| c.source == FROM_OVERSEER).collect();
    if asks.is_empty() {
        d.push_str("None.\n");
    }
    for c in &asks {
        let _ = writeln!(d, "- D-{} ({}): {}", c.id, c.matter, quote(&c.title, ITEM_CHARS));
        d.push_str(&option_lines(c));
        if !c.waiting.is_empty() {
            let _ = writeln!(d, "  waiting on it: {}", quote(&c.waiting, LINE_CHARS));
        }
        if !c.details.is_empty() {
            let _ = writeln!(d, "  details: {}", quote(&c.details, DETAILS_CHARS));
        }
    }

    d.push_str("\n## Open owner items\n\n");
    if triage.owner.is_empty() {
        d.push_str("None.\n");
    }
    for i in &triage.owner {
        let Class::Owner(matter) = i.class else { continue };
        let times = if i.count > 1 { format!(" ({}x)", i.count) } else { String::new() };
        let _ =
            write!(d, "- #{} [{}, {matter}]{times} {}", i.event.id, i.event.level, quote(&i.event.title, ITEM_CHARS));
        if !i.event.detail.is_empty() {
            let _ = write!(d, ": {}", quote(&i.event.detail, ITEM_CHARS));
        }
        d.push('\n');
    }

    d.push_str("\n## Cards on the desk\n\n");
    let own: Vec<&CardRow> = cards.iter().filter(|c| c.source != FROM_OVERSEER).collect();
    if own.is_empty() {
        d.push_str("None.\n");
    }
    for c in own {
        let covers: Vec<String> = c.covers.iter().map(|id| format!("#{id}")).collect();
        let _ = writeln!(
            d,
            "- D-{} {} ({}): {}; covers {}",
            c.id,
            c.kind,
            c.matter,
            quote(&c.title, ITEM_CHARS),
            covers.join(", ")
        );
    }

    let machine: u32 = triage.machine.iter().map(|i| i.count).sum();
    let _ = write!(
        d,
        "\n## Handled by the machine\n\n{machine} open items (failed tools, paused agents, send-backs and the like): the \
         machine resolves them and they never become cards.\n\nWrite only the cards that are needed, with \
         `decision_card` and `status_card`, then call `finish_desk`.\n"
    );
    Ok(d)
}

// ---- the desk's tools ---------------------------------------------------------------------------

/// What one pass's tools check against: the owner's open items, the overseer's open questions,
/// and the cards on the desk.
struct Pass {
    /// Open owner items by event id.
    owner: HashMap<i64, Matter>,
    /// Open items of the machine: never covered by a card.
    machine: HashSet<i64>,
    /// The run's cluster ids, the center included.
    clusters: Vec<String>,
    /// The agents of the center, which no card restarts.
    center: [String; 3],
    /// The live run health when the pass started: status cards may not contradict it.
    health: RunHealth,
    state: Mutex<PassState>,
}

struct PassState {
    /// The overseer's questions still open, by card id.
    asks: HashMap<i64, Matter>,
    /// Open cards: id, kind, question or headline (lowercase), covered items.
    open: Vec<(i64, CardKind, String, Vec<i64>)>,
}

impl Pass {
    fn new(ctx: &RunCtx, triage: &Triage, cards: &[CardRow], health: &RunHealth) -> Self {
        let asks = cards.iter().filter(|c| c.source == FROM_OVERSEER).map(|c| (c.id, c.matter)).collect();
        let open = cards.iter().map(|c| (c.id, c.kind, c.title.to_lowercase(), c.covers.clone())).collect();
        let mut clusters: Vec<String> = ctx.settings.clusters.iter().map(|c| c.id.clone()).collect();
        clusters.push(CONTROL_CLUSTER.into());
        Self {
            owner: triage.owner_ids(),
            machine: triage.machine.iter().flat_map(|i| i.ids.iter().copied()).collect(),
            clusters,
            center: [ctx.names.desk(), ctx.names.overseer(), ctx.names.planner(1)],
            health: health.clone(),
            state: Mutex::new(PassState { asks, open }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PassState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeskAct {
    Decision,
    Status,
    Finish,
}

/// The desk's tools, always in the same order (they are part of the cached prefix).
fn tools(pass: &Arc<Pass>) -> Vec<Arc<dyn ControllerTool>> {
    [DeskAct::Decision, DeskAct::Status, DeskAct::Finish]
        .into_iter()
        .map(|act| Arc::new(DeskTool { act, pass: Arc::clone(pass) }) as Arc<dyn ControllerTool>)
        .collect()
}

struct DeskTool {
    act: DeskAct,
    pass: Arc<Pass>,
}

fn err(text: impl Into<String>) -> HostResult {
    HostResult::error(format!("Error: {}", text.into()))
}

/// A required string of one line, trimmed, at most `max_chars` characters and `max_words` words.
pub(crate) fn line(args: &Value, key: &str, max_chars: usize, max_words: usize) -> Result<String, HostResult> {
    let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if text.is_empty() {
        return Err(err(format!("`{key}` is missing; it must be a non-empty string.")));
    }
    check_line(key, text, max_chars, max_words)?;
    Ok(text.to_owned())
}

/// An optional string of one line: empty when absent.
pub(crate) fn optional_line(args: &Value, key: &str, max_chars: usize) -> Result<String, HostResult> {
    let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if !text.is_empty() {
        check_line(key, text, max_chars, usize::MAX)?;
    }
    Ok(text.to_owned())
}

fn check_line(key: &str, text: &str, max_chars: usize, max_words: usize) -> Result<(), HostResult> {
    if text.chars().any(char::is_control) {
        return Err(err(format!("`{key}` must be one line.")));
    }
    if text.chars().count() > max_chars || text.split_whitespace().count() > max_words {
        let words = if max_words == usize::MAX { String::new() } else { format!(" and {max_words} words") };
        return Err(err(format!("`{key}` is too long: at most {max_chars} characters{words}. Say it shorter.")));
    }
    Ok(())
}

/// Folded text: several lines are fine, at most `max_chars`.
pub(crate) fn optional_text(args: &Value, key: &str, max_chars: usize) -> Result<String, HostResult> {
    let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if text.chars().count() > max_chars {
        return Err(err(format!("`{key}` is too long: at most {max_chars} characters.")));
    }
    Ok(text.chars().filter(|c| *c == '\n' || !c.is_control()).collect())
}

/// The matter a card or question names: one of the owner's, or a refusal that says to decide.
pub(crate) fn matter_arg(args: &Value) -> Result<Matter, HostResult> {
    let name = args.get("matter").and_then(Value::as_str).unwrap_or_default();
    name.parse().map_err(|_| {
        err(format!(
            "`{name}` is not a matter for the owner. Only {MATTERS} reach the owner. Everything else is the \
             machine's to resolve: decide it yourself."
        ))
    })
}

/// The words that show a text is about `matter`: a question for the owner must name its
/// matter (the budget, the goal, the account, the finding, the worker).
fn matter_words(matter: Matter) -> &'static [&'static str] {
    match matter {
        Matter::Spend => &[
            "budget", "cap", "spend", "spending", "spent", "dollar", "cost", "balance", "money", "price", "paid",
            "bill",
        ],
        Matter::Scope => {
            &["scope", "goal", "milestone", "phase", "feature", "requirement", "spec", "roadmap", "deliverable", "wind"]
        }
        Matter::Approval => &[
            "account",
            "dns",
            "domain",
            "payment",
            "publish",
            "legal",
            "terms",
            "license",
            "licence",
            "production",
            "port",
            "mail",
            "email",
            "smtp",
            "register",
            "registrar",
            "signup",
            "deploy",
            "release",
            "launch",
            "approve",
            "approval",
            "card",
            "customer",
            "contract",
        ],
        Matter::Security => &[
            "security",
            "secret",
            "credential",
            "token",
            "key",
            "password",
            "sandbox",
            "vulnerab",
            "leak",
            "exposure",
            "exposed",
            "attack",
            "breach",
            "cve",
            "malware",
            "privilege",
            "escape",
            "egress",
            "firewall",
            "enrollment",
        ],
        Matter::Infrastructure => &[
            "worker",
            "machine",
            "server",
            "hardware",
            "host",
            "node",
            "port",
            "disk",
            "memory",
            "ram",
            "cpu",
            "gpu",
            "docker",
            "image",
            "network",
            "firewall",
            "vm",
            "vps",
            "hypervisor",
            "storage",
            "bandwidth",
            "offline",
            "model",
        ],
    }
}

/// Whether `text` names `matter`. A word matches a keyword it equals, its plural, or (for a
/// keyword of five letters or more) any word it begins; a dollar sign is about spend; `M1` and
/// the like are milestones.
#[must_use]
pub fn fits_matter(matter: Matter, text: &str) -> bool {
    let lower = text.to_lowercase();
    if matter == Matter::Spend && lower.contains('$') {
        return true;
    }
    let milestone = |w: &str| {
        let mut c = w.chars();
        c.next() == Some('m') && c.next().is_some_and(|d| d.is_ascii_digit()) && c.all(|d| d.is_ascii_digit())
    };
    lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).any(|w| {
        (matter == Matter::Scope && milestone(w))
            || matter_words(matter)
                .iter()
                .any(|k| w == *k || w.strip_suffix('s') == Some(k) || (k.len() >= 5 && w.starts_with(k)))
    })
}

/// The refusal for a question that is the machine's to resolve.
pub(crate) fn not_the_owners(matter: Matter) -> HostResult {
    err(format!(
        "this does not read as a {matter} matter, and only {MATTERS} reach the owner: name what it is about (the \
         budget, the goal or milestone, the account, the finding, the worker). Stuck or paused agents, failed tools, \
         sent-back or held tasks, re-plans, flaky checks, timeouts and idle agents are the machine's: decide them \
         yourself."
    ))
}

/// Ids like `D-12` or `12`.
fn card_id(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().trim_start_matches("D-").trim_start_matches('#').parse().ok(),
        _ => None,
    }
}

fn id_list(args: &Value, key: &str) -> Result<Vec<i64>, HostResult> {
    let Some(list) = args.get(key) else { return Ok(Vec::new()) };
    let Some(items) = list.as_array() else { return Err(err(format!("`{key}` must be a list of ids."))) };
    let mut ids = Vec::with_capacity(items.len());
    for v in items {
        let id = card_id(v).ok_or_else(|| err(format!("`{key}` holds {v}, which is not an id.")))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

impl DeskTool {
    /// Checks what a card covers: only the owner's open items; the machine's never.
    fn covers(&self, args: &Value, matter: Matter) -> Result<Vec<i64>, HostResult> {
        let covers = id_list(args, "covers")?;
        for id in &covers {
            if self.pass.machine.contains(id) {
                return Err(err(format!(
                    "#{id} is the machine's own work: it never becomes a card. The overseer resolves it."
                )));
            }
            match self.pass.owner.get(id) {
                Some(m) if *m == matter => {}
                Some(m) => return Err(err(format!("#{id} is a {m} item, not {matter}: give it its own card."))),
                None => return Err(err(format!("#{id} is not an open owner item."))),
            }
        }
        Ok(covers)
    }

    fn options(&self, args: &Value) -> Result<Vec<CardOption>, HostResult> {
        let list = args.get("options").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        if !(2..=3).contains(&list.len()) {
            return Err(err("give two or three options."));
        }
        let mut out = Vec::with_capacity(list.len());
        for (o, key) in list.iter().zip(["a", "b", "c"]) {
            let label = line(o, "label", 32, LABEL_WORDS)?;
            let consequence = line(o, "consequence", LINE_CHARS, usize::MAX)?;
            let recommended = o.get("recommended").and_then(Value::as_bool).unwrap_or(false);
            let target = || line(o, "target", 64, 1);
            let action = match o.get("action").and_then(Value::as_str).unwrap_or_default() {
                "message_overseer" => {
                    if let Some(verb) = misleading_message_action(&format!("{label} {consequence}")) {
                        return Err(err(format!(
                            "message_overseer only sends the owner's words to the overseer; it cannot `{verb}`. \
                             Use the real action (drain_worker, undrain_worker, repair_worker, doctor_worker, \
                             pause_run, resume_run, pause_cluster or restart_agent) or word the option as a message."
                        )));
                    }
                    Action::MessageOverseer { text: line(o, "message", DETAILS_CHARS, usize::MAX)? }
                }
                "pause_run" => Action::PauseRun,
                "resume_run" => Action::ResumeRun,
                "pause_cluster" => {
                    let cluster = target()?;
                    if !self.pass.clusters.contains(&cluster) {
                        return Err(err(format!("there is no cluster `{cluster}`.")));
                    }
                    Action::PauseCluster { cluster }
                }
                "restart_agent" => {
                    let agent = target()?;
                    if self.pass.center.contains(&agent) {
                        return Err(err(format!("`{agent}` cannot be restarted from the desk.")));
                    }
                    Action::RestartAgent { agent }
                }
                "drain_worker" => {
                    let worker = target()?;
                    let mode = o.get("mode").and_then(Value::as_str).map_or("finish", str::trim);
                    if !matches!(mode, "finish" | "evacuate") {
                        return Err(err("a drain mode is `finish` or `evacuate`."));
                    }
                    Action::DrainWorker { worker, mode: mode.to_owned() }
                }
                "undrain_worker" => Action::UndrainWorker { worker: target()? },
                "repair_worker" => Action::RepairWorker { worker: target()? },
                "doctor_worker" => Action::DoctorWorker { worker: target()? },
                other => {
                    return Err(err(format!(
                        "`{other}` is not an action: use message_overseer, pause_run, resume_run, pause_cluster, \
                         restart_agent, drain_worker, undrain_worker, repair_worker or doctor_worker. Nothing that \
                         spends, deploys, merges or creates accounts."
                    )));
                }
            };
            if out.iter().any(|x: &CardOption| x.label.eq_ignore_ascii_case(&label)) {
                return Err(err(format!("two options are labelled `{label}`.")));
            }
            out.push(CardOption { key: key.into(), label, consequence, recommended, action });
        }
        if out.iter().filter(|o| o.recommended).count() != 1 {
            return Err(err("mark exactly one option as recommended."));
        }
        Ok(out)
    }

    async fn decision(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let matter = matter_arg(args)?;
        let question = line(args, "question", 120, QUESTION_WORDS)?;
        let options = self.options(args)?;
        for o in &options {
            match &o.action {
                Action::RestartAgent { agent } => match ctx.store.agent(agent).await {
                    Ok(Some(a)) if a.run_id == ctx.run_id => {}
                    Ok(_) => return Err(err(format!("there is no agent `{agent}` in this run."))),
                    Err(e) => return Err(failed(&e)),
                },
                Action::DrainWorker { worker, .. }
                | Action::UndrainWorker { worker }
                | Action::RepairWorker { worker }
                | Action::DoctorWorker { worker } => match ctx.store.worker(worker).await {
                    Ok(Some(w)) if !w.revoked => {}
                    Ok(Some(_)) => return Err(err(format!("worker `{worker}` was revoked and cannot be acted on."))),
                    Ok(None) => return Err(err(format!("there is no worker `{worker}`."))),
                    Err(e) => return Err(failed(&e)),
                },
                Action::Answer
                | Action::MessageOverseer { .. }
                | Action::PauseRun
                | Action::ResumeRun
                | Action::PauseCluster { .. }
                | Action::Outcome { .. } => {}
                Action::Brief { .. } => return Err(err("only the machine asks about the owner's brief.")),
                Action::Look { .. } => return Err(err("only the machine asks how an outcome looks.")),
            }
        }
        let details = optional_text(args, "details", DETAILS_CHARS)?;
        let waiting = optional_line(args, "waiting", LINE_CHARS)?;
        let covers = self.covers(args, matter)?;
        let asks = id_list(args, "asks")?;
        {
            let state = self.pass.state();
            for id in &asks {
                match state.asks.get(id) {
                    Some(m) if *m == matter => {}
                    Some(m) => return Err(err(format!("D-{id} is a {m} question, not {matter}."))),
                    None => return Err(err(format!("D-{id} is not an open question of the overseer."))),
                }
            }
            if covers.is_empty() && asks.is_empty() {
                return Err(err(
                    "a card speaks for open owner items (`covers`) or questions of the overseer (`asks`); with \
                     neither, nothing needs the owner.",
                ));
            }
            let lower = question.to_lowercase();
            if let Some((id, ..)) = state.open.iter().find(|(_, kind, t, _)| *kind == CardKind::Decision && *t == lower)
            {
                return Err(err(format!("D-{id} asks this already.")));
            }
        }
        let options = serde_json::to_value(&options).map_err(|_| err("the options could not be stored."))?;
        let card = NewCard {
            run_id: ctx.run_id,
            kind: CardKind::Decision,
            matter,
            source: DESK.into(),
            title: question.clone(),
            line: String::new(),
            options,
            details,
            waiting,
            covers: covers.clone(),
            asks: asks.clone(),
        };
        let id = ctx.store.add_card(card).await.map_err(|e| failed(&e))?;
        let mut state = self.pass.state();
        for ask in &asks {
            state.asks.remove(ask);
        }
        state.open.retain(|(open, ..)| !asks.contains(open));
        state.open.push((id, CardKind::Decision, question.to_lowercase(), covers));
        Ok(HostResult::ok(format!("D-{id} is on the desk.")))
    }

    async fn status(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let matter = matter_arg(args)?;
        let headline = line(args, "headline", 90, HEADLINE_WORDS)?;
        let status_line = optional_line(args, "line", LINE_CHARS)?;
        if let Some(why) = status_contradicts_health(&format!("{headline} {status_line}"), &self.pass.health) {
            return Err(err(format!(
                "the live run facts contradict this status card: {why}. Write the live numbers, or write nothing \
                 and let the machine handle it."
            )));
        }
        let covers = self.covers(args, matter)?;
        if covers.is_empty() {
            return Err(err("a status card covers at least one open owner item (`covers`)."));
        }
        // A status card that speaks for items another status card covers replaces it.
        let replaced: Vec<i64> = {
            let state = self.pass.state();
            let lower = headline.to_lowercase();
            if let Some((id, ..)) = state.open.iter().find(|(_, kind, t, _)| *kind == CardKind::Status && *t == lower) {
                return Err(err(format!("D-{id} says this already.")));
            }
            state
                .open
                .iter()
                .filter(|(_, kind, _, c)| *kind == CardKind::Status && c.iter().any(|id| covers.contains(id)))
                .map(|(id, ..)| *id)
                .collect()
        };
        let card = NewCard {
            run_id: ctx.run_id,
            kind: CardKind::Status,
            matter,
            source: DESK.into(),
            title: headline.clone(),
            line: status_line,
            options: json!([]),
            details: String::new(),
            waiting: String::new(),
            covers: covers.clone(),
            asks: Vec::new(),
        };
        let id = ctx.store.add_card(card).await.map_err(|e| failed(&e))?;
        for old in &replaced {
            ctx.store.close_card(*old, &format!("replaced by D-{id}")).await.map_err(|e| failed(&e))?;
        }
        let mut state = self.pass.state();
        state.open.retain(|(open, ..)| !replaced.contains(open));
        state.open.push((id, CardKind::Status, headline.to_lowercase(), covers));
        Ok(HostResult::ok(format!("D-{id} is on the desk.")))
    }
}

fn failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "a desk tool's store call failed");
    err("the controller could not do this now; try again.")
}

fn matter_schema() -> Value {
    let names: Vec<&str> = Matter::ALL.iter().map(|m| m.as_str()).collect();
    json!({"type": "string", "enum": names, "description": "Whose matter: only these reach the owner."})
}

fn ids_schema(what: &str) -> Value {
    json!({"type": "array", "maxItems": 20, "items": {"type": ["integer", "string"]}, "description": what})
}

#[async_trait]
impl ControllerTool for DeskTool {
    fn spec(&self) -> ToolSpec {
        let s = |max: u32, t: &str| json!({"type": "string", "maxLength": max, "description": t});
        let (name, description, parameters) = match self.act {
            DeskAct::Decision => (
                "decision_card",
                "Put one question on the owner's desk, answered with a click.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["matter", "question", "options"],
                    "properties": {
                        "matter": matter_schema(),
                        "question": s(120, "At most 15 words."),
                        "options": {
                            "type": "array", "minItems": 2, "maxItems": 3,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["label", "consequence", "recommended", "action"],
                                "properties": {
                                    "label": s(32, "One to four words."),
                                    "consequence": s(120, "One line: what follows."),
                                    "recommended": {"type": "boolean"},
                                    "action": {
                                        "type": "string",
                                        "enum": ["message_overseer", "pause_run", "resume_run", "pause_cluster", "restart_agent", "drain_worker", "undrain_worker", "repair_worker", "doctor_worker"],
                                        "description": "message_overseer only sends the owner's words to the overseer; it changes nothing on its own and must not promise a concrete action. Use pause_run, resume_run, pause_cluster, restart_agent, drain_worker (target worker, optional mode finish|evacuate), undrain_worker, repair_worker or doctor_worker for a real action."
                                    },
                                    "message": s(600, "For message_overseer: what the owner tells the overseer."),
                                    "target": s(64, "For pause_cluster, restart_agent or a worker action: the cluster's, agent's or worker's id."),
                                    "mode": {"type": "string", "enum": ["finish", "evacuate"], "description": "For drain_worker: finish lets running calls finish; evacuate also moves agents off first."}
                                }
                            }
                        },
                        "details": s(600, "Folded under the card: what the owner may want to read."),
                        "waiting": s(120, "What waits on the answer; the rest goes on."),
                        "covers": ids_schema("Open owner items (#ids) the card speaks for."),
                        "asks": ids_schema("The overseer's questions (D-ids) this card answers.")
                    }
                }),
            ),
            DeskAct::Status => (
                "status_card",
                "Tell the owner something they should know but need not decide.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["matter", "headline", "covers"],
                    "properties": {
                        "matter": matter_schema(),
                        "headline": s(90, "At most 12 words."),
                        "line": s(120, "At most one short line."),
                        "covers": ids_schema("Open owner items (#ids) the card speaks for.")
                    }
                }),
            ),
            DeskAct::Finish => (
                "finish_desk",
                "End the pass.",
                json!({"type": "object", "additionalProperties": false, "properties": {}}),
            ),
        };
        ToolSpec { name: name.into(), description: description.into(), parameters }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        tracing::info!(agent = %caller.agent, act = ?self.act, "desk tool");
        let done = match self.act {
            DeskAct::Decision => self.decision(ctx, args).await,
            DeskAct::Status => self.status(ctx, args).await,
            DeskAct::Finish => Ok(HostResult::ending("The desk is up to date.")),
        };
        done.unwrap_or_else(|e| e)
    }
}

#[cfg(test)]
mod tests;
