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

mod args;
mod matters;
mod options;
mod packet;
pub mod rules;
mod tool;

use super::done::{RUN_DONE, is_done};
use super::journal::{StoreJournal, encode_packet};
use super::plan::{CONTROL_CLUSTER, ControllerHost, control_priority, ended_label, held, run_control_session};
use super::{Caller, ModelRole, RunCtx, RunEvent, Unavailable, run_paused};
use crate::overview::{RunHealth, STATUS_CARD_TTL_MS, health_now, status_contradicts_health};
use andaime_agent::{Ended, PathRules, Role, Saved, Spec, Ticket, system_prompt};
use andaime_store::{
    AgentState, CardKind, CardRow, Level, Matter, NewAgent, NewEvent, ProjectState, RunRow, Store, StoreError, now_ms,
};
use rules::Triage;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::Instant;

pub use super::names::DESK;
pub(crate) use args::{line, optional_line, optional_text};
pub use matters::fits_matter;
pub(crate) use matters::{MATTERS, matter_arg, not_the_owners};
pub use options::{Action, CardOption, card_options};
use packet::packet;
use tool::{Pass, tools};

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
/// One line: a consequence, a status line, what waits.
const LINE_CHARS: usize = 120;
/// Folded details, and a message the desk drafts for the overseer.
const DETAILS_CHARS: usize = 600;

/// Who wrote a card from the overseer's `ask_owner`.
pub const FROM_OVERSEER: &str = "overseer";

/// Why a card left the desk with its run: paused by the owner, replaced by a newer run, or its
/// project archived, paused or no longer running.
pub const RUN_PAUSED: &str = "the run is paused";
pub const RUN_REPLACED: &str = "a newer run replaced it";
pub const PROJECT_ARCHIVED: &str = "the project is archived";
pub const PROJECT_PAUSED: &str = "the project is paused";
pub const PROJECT_STOPPED: &str = "the project is not running";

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
    let mut paused = false;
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
            if let Err(e) = close_cards_after_done(&ctx.store, ctx.run_id).await {
                tracing::warn!(error = %e, "could not close the desk cards of the done run");
            }
            tracing::info!("the run is done: the desk stops");
            return;
        }
        // A paused run calls no model from the desk: its open cards leave the desk and nothing new
        // is written.
        if run_paused(&ctx).await {
            if !paused {
                match ctx.store.close_cards(ctx.run_id, RUN_PAUSED).await {
                    Ok(_) => paused = true,
                    Err(e) => tracing::warn!(error = %e, "could not close the desk cards of the paused run"),
                }
            }
            next = Instant::now() + every;
            continue;
        }
        paused = false;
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

/// Whether every option of `card` still works after its run is done: the owner's look at an
/// outcome, whose answer may open the next run.
#[must_use]
pub fn survives_run_done(card: &CardRow) -> bool {
    let options = card_options(card);
    !options.is_empty() && options.iter().all(|o| o.action.works_after_done())
}

/// Why `card` of `run` is stale now, or `None` while it is still offered. A done run keeps the
/// owner's look at an outcome; its other cards leave the desk.
#[must_use]
pub fn stale_why(card: &CardRow, run: &RunRow) -> Option<&'static str> {
    if run.ended_at.is_some() {
        Some(RUN_REPLACED)
    } else if run.paused {
        Some(RUN_PAUSED)
    } else if run.done_at.is_some() && !survives_run_done(card) {
        Some(RUN_DONE)
    } else {
        None
    }
}

/// [`stale_why`] with the project's lifecycle state: an archived or paused project offers no card
/// either.
#[must_use]
pub fn stale_card_why(card: &CardRow, run: &RunRow, project: Option<ProjectState>) -> Option<&'static str> {
    if run.ended_at.is_some() {
        return Some(RUN_REPLACED);
    }
    match project {
        Some(ProjectState::Archived) => return Some(PROJECT_ARCHIVED),
        Some(ProjectState::Paused) => return Some(PROJECT_PAUSED),
        _ => {}
    }
    stale_why(card, run)
}

/// Takes off the desk the open cards of runs that are not active, saying why, and keeps them in
/// history. A done run keeps its owner's look at an outcome. Returns how many cards were closed.
///
/// # Errors
/// The store failed.
pub async fn close_stale_cards(store: &Store) -> Result<usize, StoreError> {
    let cards = store.open_cards_of_inactive_runs().await?;
    let mut runs: HashMap<i64, Option<RunRow>> = HashMap::new();
    let mut projects: HashMap<String, Option<ProjectState>> = HashMap::new();
    let mut closed = 0;
    for card in cards {
        if let std::collections::hash_map::Entry::Vacant(slot) = runs.entry(card.run_id) {
            let run = store.run_by_id(card.run_id).await?;
            slot.insert(run);
        }
        let Some(run) = runs.get(&card.run_id).and_then(Option::as_ref) else { continue };
        if let std::collections::hash_map::Entry::Vacant(slot) = projects.entry(run.project.clone()) {
            let state = store.project(&run.project).await?.map(|p| p.state);
            slot.insert(state);
        }
        let project = projects.get(&run.project).copied().flatten();
        let Some(why) = stale_card_why(&card, run, project) else { continue };
        if store.close_card(card.id, why).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Takes the open cards of a done run off the desk, keeping the owner's look at an outcome.
/// Returns how many cards were closed.
///
/// # Errors
/// The store failed.
pub async fn close_cards_after_done(store: &Store, run_id: i64) -> Result<usize, StoreError> {
    let cards = store.open_cards_any(run_id).await?;
    let mut closed = 0;
    for card in cards.into_iter().filter(|c| !survives_run_done(c)) {
        if store.close_card(card.id, RUN_DONE).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Takes every open card of a run off the desk when the owner pauses it, saying why it left.
/// A done run keeps its owner's look at an outcome, as after it ended.
///
/// # Errors
/// The store failed.
pub async fn close_cards_for_pause(store: &Store, run: &RunRow) -> Result<usize, StoreError> {
    if run.is_done() {
        return close_cards_after_done(store, run.id).await;
    }
    store.close_cards(run.id, RUN_PAUSED).await
}

/// The cards of `run` that are offered to the owner now: the open cards of an active run, and of
/// a done run only those that still work after it (the owner's look at an outcome). A paused or
/// replaced run offers none.
///
/// # Errors
/// The read failed or a row is corrupt.
pub async fn cards_on_desk(store: &Store, run: &RunRow) -> Result<Vec<CardRow>, StoreError> {
    if run.ended_at.is_some() || run.paused {
        return Ok(Vec::new());
    }
    if run.done_at.is_some() {
        if let Some(project) = store.project(&run.project).await?
            && project.state != ProjectState::Active
        {
            return Ok(Vec::new());
        }
        return Ok(store.open_cards_any(run.id).await?.into_iter().filter(survives_run_done).collect());
    }
    store.open_cards(run.id).await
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

#[cfg(test)]
mod tests;
