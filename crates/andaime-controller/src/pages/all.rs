//! "All work": every project the signed-in person may see, on one page, with the full mesh. The panel
//! watches it as `{"type":"watch","page":"all"}`; the socket answers with `all`, the whole page, and
//! then sends `all_changes`, only what differs from what this socket was sent before.
//!
//! What is read of a project is kept for every socket ([`Known`]) in two parts. [`Team`], its state and
//! its agents, is read again after an event of the project; [`Tale`], its goals, its questions for the
//! owner and what landed, after an event that can change it, at most every [`LIVE_SLOW_GAP`]. Both are
//! read again after [`LIFE`] for what no event announces. So a push reads only what moved, and nothing
//! while nobody has the page open. The execs, of which there are very many, are never read.
//!
//! Every message is made for the person as they are then: a project that is not theirs is in no
//! count, list or error, and one that is taken from them is `removed`. The worker machines go only to
//! who may see the fleet; the others see the names their own agents carry. The tokens of all projects
//! together ([`Numbers`]) go only to who may see the providers.

mod numbers;

pub use numbers::Numbers;

use self::numbers::{Counted, PULSE};
use super::live::{changed, recv, sleep_if};
use super::{PageError, demo};
use crate::auth::{Permission, Principal, authorize};
use crate::hub::{HubEvent, LiveWorker};
use crate::overview::{Card, questions};
use crate::panel::{ApiError, LIVE_HIDDEN_GAP, LIVE_MIN_GAP, LIVE_SLOW_GAP, PanelState, day_start};
use crate::project::{ProjectInfo, ProjectStatus};
use crate::run::RunEvent;
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::prove::{self, Tally, yours};
use crate::run::seats::{self, Seats, is_spare};
use andaime_store::{AgentState, Store, StoreError, now_ms};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior};

/// The page's name in `watch`, and the type of its first message.
pub const PAGE: &str = "all";
/// Between two messages.
const GAP: Duration = Duration::from_secs(1);
/// What was read is read again after this, event or not.
const LIFE: Duration = Duration::from_secs(15);
/// Among so many of the last landed tasks is one the owner knows something of.
const LANDED: u32 = 8;

// ---- The messages --------------------------------------------------------------------------------

/// The `all` message's data.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AllPage<'a> {
    /// By id.
    pub projects: Vec<Whole<'a>>,
    pub workers: &'a [Machine],
    pub numbers: Option<Numbers>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Whole<'a> {
    pub id: &'a str,
    pub head: Head<'a>,
    pub desk: &'a Desk,
    pub agents: &'a [Seat],
}

/// The `all_changes` message's data.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AllChanges<'a> {
    pub projects: Vec<Change<'a>>,
    /// Projects that are gone, or not this person's any more.
    pub removed: Vec<&'a str>,
    /// All of them, when one changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workers: Option<&'a [Machine]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numbers: Option<Numbers>,
}

const NOTHING: AllChanges<'static> =
    AllChanges { projects: Vec::new(), removed: Vec::new(), workers: None, numbers: None };

/// What changed in one project; a new one has it all.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Change<'a> {
    pub id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<Head<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desk: Option<&'a Desk>,
    /// The agents that are new or changed, and those that left.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<&'a Seat>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<&'a str>,
}

/// How a project stands and what it is at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Head<'a> {
    pub name: &'a str,
    pub status: ProjectStatus,
    /// Why it could not start.
    pub error: Option<&'a str>,
    /// Its agents, and how many are at work: the numbers of its own page.
    pub total: u32,
    pub working: u32,
    pub goals: Option<Goals>,
    /// Tasks that landed since midnight.
    pub done_today: u32,
    /// What landed last.
    pub news: Option<&'a News>,
    /// Why agents are free, in a few words; may be empty.
    pub why: &'a str,
    pub overseer: Option<&'a Overseer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Goals {
    pub works: usize,
    /// Those that are there and only wait for the owner's look.
    pub looks: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct News {
    pub title: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Overseer {
    pub id: String,
    pub state: AgentState,
}

/// An agent of a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Seat {
    pub id: String,
    pub state: AgentState,
    pub worker: Option<String>,
    pub task: Option<String>,
    /// What the task is called; empty without one.
    pub title: String,
}

/// What only the owner can answer in a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Desk {
    pub cards: Vec<Card>,
    pub asks: Vec<Ask>,
}

/// An outcome that waits for the owner's words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ask {
    pub id: String,
    pub says: String,
    pub why: String,
}

/// A worker machine and what runs on it, for whichever project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Machine {
    pub id: String,
    /// `online`, `draining` (takes no new work) or `offline`.
    pub state: &'static str,
    /// Commands running there, and how many it takes at once.
    pub running: u32,
    pub slots: u32,
}

// ---- What is known of a project -------------------------------------------------------------------

/// A project's state and its agents.
#[derive(Debug)]
struct Team {
    info: ProjectInfo,
    seats: Seats,
    overseer: Option<Overseer>,
    /// By id.
    agents: Vec<Seat>,
}

/// How far a project is, what landed and what it asks.
#[derive(Debug, Default)]
struct Tale {
    goals: Option<Goals>,
    done_today: u32,
    news: Option<News>,
    desk: Desk,
}

/// What was read and when the read began: it shows every event from before that.
type Read<T> = Option<(Instant, Arc<T>)>;

#[derive(Default)]
struct Kept {
    team: Read<Team>,
    tale: Read<Tale>,
}

/// What was read last of each project and of the enrolled workers, for every socket on the page.
#[derive(Default)]
pub struct Known {
    projects: Mutex<BTreeMap<String, Arc<AsyncMutex<Kept>>>>,
    enrolled: AsyncMutex<Read<Vec<String>>>,
    counted: Counted,
}

/// The last events of a project that make what is known of it old.
#[derive(Clone, Copy, Debug, Default)]
struct Since {
    team: Option<Instant>,
    tale: Option<Instant>,
    /// The tale does not wait: a question for the owner, or its answer.
    at_once: bool,
}

/// One project as a message shows it.
#[derive(Clone)]
struct Shown {
    team: Arc<Team>,
    tale: Arc<Tale>,
    /// There is more to tell than the tale read last says.
    behind: bool,
}

fn is_old<T>(read: Option<&(Instant, T)>, since: Option<Instant>) -> bool {
    read.is_none_or(|(at, _)| at.elapsed() >= LIFE || since.is_some_and(|since| since >= *at))
}

impl Known {
    fn of(&self, id: &str) -> Arc<AsyncMutex<Kept>> {
        let mut all = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(all.entry(id.to_owned()).or_default())
    }

    /// What is known of a project, read again where it is old. `None`: it is gone.
    async fn project(&self, st: &PanelState, id: &str, since: Since) -> Result<Option<Shown>, StoreError> {
        let kept = self.of(id);
        // Sockets that ask at the same time wait here for one read.
        let mut kept = kept.lock().await;
        if is_old(kept.team.as_ref(), since.team) {
            let at = Instant::now();
            let Some(team) = team(st, id).await? else {
                self.projects.lock().unwrap_or_else(PoisonError::into_inner).remove(id);
                return Ok(None);
            };
            kept.team = Some((at, Arc::new(team)));
        }
        let rested = kept.tale.as_ref().is_none_or(|(at, _)| at.elapsed() >= LIVE_SLOW_GAP);
        if is_old(kept.tale.as_ref(), since.tale) && (rested || since.at_once) {
            let at = Instant::now();
            kept.tale = Some((at, Arc::new(tale(&st.store, id).await?)));
        }
        let (Some((_, team)), Some((_, tale))) = (&kept.team, &kept.tale) else { return Ok(None) };
        let behind = is_old(kept.tale.as_ref(), since.tale);
        Ok(Some(Shown { team: Arc::clone(team), tale: Arc::clone(tale), behind }))
    }

    /// The connected workers, and those that are enrolled and not connected.
    async fn machines(&self, st: &PanelState) -> Result<Vec<Machine>, StoreError> {
        let mut enrolled = self.enrolled.lock().await;
        if is_old(enrolled.as_ref(), None) {
            let at = Instant::now();
            let rows = st.store.list_workers().await?;
            *enrolled = Some((at, Arc::new(rows.into_iter().filter(|w| !w.revoked).map(|w| w.id).collect())));
        }
        let mut machines: Vec<Machine> = st.hub.live_workers().into_iter().map(machine).collect();
        let live: HashSet<String> = machines.iter().map(|m| m.id.clone()).collect();
        let away = enrolled.iter().flat_map(|(_, ids)| ids.iter()).filter(|id| !live.contains(*id));
        machines.extend(away.map(|id| Machine { id: id.clone(), state: "offline", running: 0, slots: 0 }));
        machines.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(machines)
    }
}

fn machine(w: LiveWorker) -> Machine {
    Machine {
        id: w.id,
        state: if w.draining { "draining" } else { "online" },
        running: w.load.running,
        slots: w.capabilities.slots,
    }
}

/// Reads a project's state and its agents.
async fn team(st: &PanelState, id: &str) -> Result<Option<Team>, StoreError> {
    let Some(info) = st.projects.info(id).await? else { return Ok(None) };
    let store = &st.store;
    let ctx = st.projects.run_ctx(id);
    let run = match &ctx {
        Some(ctx) => Some(ctx.run_id),
        None => store.open_run(id).await?.map(|run| run.id),
    };
    let Some(run) = run else {
        return Ok(Some(Team { info, seats: Seats::default(), overseer: None, agents: Vec::new() }));
    };
    let (rows, titles): (Vec<_>, Vec<_>) = store.agents_in_short(run).await?.into_iter().unzip();
    let mut seats = seats::shown(store, run, &rows, now_ms()).await?;
    if ctx.is_none() || !matches!(info.status, ProjectStatus::Running | ProjectStatus::Starting) {
        // What its agents did last stays in the store, and nobody is at it.
        seats = Seats { total: seats.total, ..Seats::default() };
    }
    let boss = ctx.map(|ctx| ctx.names.overseer());
    let overseer =
        rows.iter().find(|a| boss.as_ref() == Some(&a.id)).map(|a| Overseer { id: a.id.clone(), state: a.state });
    let agents = rows
        .into_iter()
        .zip(titles)
        .filter(|(a, _)| a.cluster != CONTROL_CLUSTER && !is_spare(a))
        .map(|(a, title)| Seat { id: a.id, state: a.state, worker: a.worker_id, task: a.task_id, title })
        .collect();
    Ok(Some(Team { info, seats, overseer, agents }))
}

/// Reads how far a project is, what landed and what it asks.
async fn tale(store: &Store, id: &str) -> Result<Tale, StoreError> {
    let all = prove::list_of(store, id).await?;
    let Tally { works, looks, total } = Tally::of(&all);
    let asks = all
        .iter()
        .filter(|(row, last)| prove::asks(row, prove::standing(row, last.as_ref())))
        .map(|(row, _)| Ask { id: row.id.clone(), says: row.data.says.clone(), why: yours::why(row).to_owned() })
        .collect();
    let mut tale = Tale {
        goals: (total > 0).then_some(Goals { works, looks, total }),
        desk: Desk { cards: Vec::new(), asks },
        ..Tale::default()
    };
    if let Some(run) = store.open_run(id).await? {
        tale.desk.cards = questions(&store.open_cards(run.id).await?);
        (tale.done_today, _) = store.gate_counts(run.id, day_start(now_ms())).await?;
        // A test or a plan is no news to the owner: what the product can do is.
        let landed = store.merged_tasks(run.id, 0, LANDED).await?;
        tale.news = landed
            .into_iter()
            .find(|t| t.writes_test().is_none() && !t.writes_list() && !t.plans())
            .map(|t| News { title: t.title, at: t.updated_at });
    }
    Ok(tale)
}

impl Shown {
    fn head(&self) -> Head<'_> {
        let Self { team, tale, .. } = self;
        Head {
            name: &team.info.name,
            status: team.info.status,
            error: team.info.error.as_deref(),
            total: team.seats.total,
            working: team.seats.working,
            goals: tale.goals,
            done_today: tale.done_today,
            news: tale.news.as_ref(),
            why: &team.seats.why,
            overseer: team.overseer.as_ref(),
        }
    }

    fn whole<'a>(&'a self, id: &'a str) -> Whole<'a> {
        Whole { id, head: self.head(), desk: &self.tale.desk, agents: &self.team.agents }
    }

    /// What of it differs from `was`; `None`: nothing.
    fn change<'a>(&'a self, id: &'a str, was: Option<&'a Self>) -> Option<Change<'a>> {
        let Some(was) = was else {
            let agents = self.team.agents.iter().collect();
            return Some(Change { id, head: Some(self.head()), desk: Some(&self.tale.desk), agents, gone: Vec::new() });
        };
        let same_team = Arc::ptr_eq(&self.team, &was.team);
        let same_tale = Arc::ptr_eq(&self.tale, &was.tale);
        if same_team && same_tale {
            return None;
        }
        let (mut agents, mut gone) = (Vec::new(), Vec::new());
        if !same_team {
            let mut before: HashMap<&str, &Seat> = was.team.agents.iter().map(|a| (a.id.as_str(), a)).collect();
            agents = self.team.agents.iter().filter(|a| before.remove(a.id.as_str()) != Some(*a)).collect();
            gone = before.into_keys().collect();
            gone.sort_unstable();
        }
        let head = Some(self.head()).filter(|head| *head != was.head());
        let desk = Some(&self.tale.desk).filter(|desk| **desk != was.tale.desk);
        let none = head.is_none() && desk.is_none() && agents.is_empty() && gone.is_empty();
        (!none).then_some(Change { id, head, desk, agents, gone })
    }
}

// ---- What one socket is sent -----------------------------------------------------------------------

/// The page as a socket was sent it.
#[derive(Default)]
struct Sent {
    projects: BTreeMap<String, Shown>,
    machines: Vec<Machine>,
    numbers: Option<Numbers>,
}

impl Sent {
    fn whole(&self) -> Result<String, serde_json::Error> {
        let projects = self.projects.iter().map(|(id, p)| p.whole(id)).collect();
        let page = AllPage { projects, workers: &self.machines, numbers: self.numbers };
        serde_json::to_string(&json!({ "type": PAGE, "data": page }))
    }

    /// The message that makes the page `was` this one; `None` if it is.
    fn since(&self, was: &Self) -> Result<Option<String>, serde_json::Error> {
        let changes = AllChanges {
            projects: self.projects.iter().filter_map(|(id, p)| p.change(id, was.projects.get(id))).collect(),
            removed: was.projects.keys().filter(|id| !self.projects.contains_key(*id)).map(String::as_str).collect(),
            workers: (self.machines != was.machines).then_some(&self.machines),
            numbers: self.numbers.filter(|_| self.numbers != was.numbers),
        };
        if changes == NOTHING {
            return Ok(None);
        }
        serde_json::to_string(&json!({ "type": "all_changes", "data": changes })).map(Some)
    }
}

/// What one live socket pushes of "All work", while it watches it.
///
/// [`wait`](Self::wait) only waits, so that the socket's loop can drop it at any time; the message is
/// made outside of its `select!`.
pub struct Feed {
    demo: bool,
    on: bool,
    /// Nobody sees the panel.
    hidden: bool,
    dirty: bool,
    /// No message before this, and none before `soonest` even if somebody waits for it.
    next: Instant,
    soonest: Instant,
    /// The page as it was sent; `None`: the whole goes out next.
    sent: Option<Sent>,
    /// The last error sent, until a page went out again.
    failed: Option<String>,
    since: HashMap<String, Since>,
    /// Everything read before this is old: the projects changed, or events were lost.
    old: Instant,
    poll: Interval,
    pulse: Interval,
    events: Option<broadcast::Receiver<(String, RunEvent)>>,
    changes: Option<watch::Receiver<u64>>,
    hub: Option<broadcast::Receiver<HubEvent>>,
}

impl Feed {
    /// For a socket that does not show the page yet; `demo` for the sample run's.
    #[must_use]
    pub fn new(demo: bool) -> Self {
        let every = |time| {
            let mut every = tokio::time::interval(time);
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            every
        };
        let now = Instant::now();
        Self {
            demo,
            on: false,
            hidden: false,
            dirty: false,
            next: now,
            soonest: now,
            sent: None,
            failed: None,
            since: HashMap::new(),
            old: now,
            poll: every(LIFE),
            pulse: every(PULSE),
            events: None,
            changes: None,
            hub: None,
        }
    }

    #[must_use]
    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Starts to follow every project, and sends the whole page at once; or stops.
    pub fn watch(&mut self, st: &PanelState, on: bool) {
        *self = Self { hidden: self.hidden, on, dirty: on, ..Self::new(self.demo) };
        if on && !self.demo {
            self.events = Some(st.projects.subscribe_events());
            self.changes = Some(st.projects.subscribe_changes());
            self.hub = Some(st.hub.subscribe());
        }
    }

    /// Whether nobody sees the panel. One that is seen again is brought up to date at once.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
        self.dirty |= self.on && !hidden;
        self.next = Instant::now() + if hidden { LIVE_HIDDEN_GAP } else { Duration::ZERO };
    }

    /// Who the socket belongs to changed: what they may see goes out at once.
    pub fn person_changed(&mut self) {
        self.dirty |= self.on;
        self.next = Instant::now();
    }

    #[must_use]
    pub fn due(&self) -> bool {
        self.on && self.dirty && Instant::now() >= self.next
    }

    fn gap(&self) -> Duration {
        if self.hidden { LIVE_HIDDEN_GAP } else { GAP }
    }

    /// The next message for `principal`, if there is something new to tell.
    pub async fn message(&mut self, st: &PanelState, principal: &Principal) -> Option<String> {
        let now = if self.demo { None } else { Some(self.look(st, principal).await) };
        self.dirty = false;
        self.next = Instant::now() + self.gap();
        self.soonest = Instant::now() + LIVE_MIN_GAP;
        let text = match now {
            None => demo::all().map(|page| Some(json!({ "type": PAGE, "data": page }).to_string())),
            Some(Err(e)) => Err(e.into()),
            Some(Ok(now)) => {
                self.dirty = now.projects.values().any(|p| p.behind);
                self.since.retain(|id, _| now.projects.get(id).is_some_and(|p| p.behind));
                let text = match &self.sent {
                    None => now.whole().map(Some),
                    Some(was) => now.since(was),
                };
                self.sent = Some(now);
                text.map_err(PageError::from)
            }
        };
        match text {
            Ok(text) => {
                self.failed = None;
                text
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not build the page of all projects");
                // The next good one is whole again: it takes the error off the page.
                self.sent = None;
                self.dirty = true;
                self.next = Instant::now() + self.gap().max(LIVE_SLOW_GAP);
                let (status, why) = ApiError::from(e).parts();
                // It names no project: the one that failed may not be theirs.
                let frame = json!({"type": "page_error", "page": PAGE, "detail": null, "error": why,
                                   "status": status.as_u16()});
                let frame = frame.to_string();
                let new = self.failed.as_ref() != Some(&frame);
                self.failed = Some(frame.clone());
                new.then_some(frame)
            }
        }
    }

    /// Everything `principal` may see now.
    async fn look(&self, st: &PanelState, principal: &Principal) -> Result<Sent, StoreError> {
        let known = st.pages.all();
        let mut now = Sent::default();
        for id in st.projects.ids() {
            if authorize(principal, Permission::ProjectRead, Some(&id)).is_err() {
                continue;
            }
            let since = self.since.get(&id).copied().unwrap_or_default();
            let since = Since {
                team: since.team.max(Some(self.old)),
                tale: since.tale.max(Some(self.old)),
                at_once: since.at_once || self.sent.is_none(),
            };
            if let Some(shown) = known.project(st, &id, since).await? {
                now.projects.insert(id, shown);
            }
        }
        if authorize(principal, Permission::SystemFleetRead, None).is_ok() {
            now.machines = known.machines(st).await?;
        }
        if authorize(principal, Permission::SystemProvidersRead, None).is_ok() {
            now.numbers = Some(known.counted.now(st).await?);
        }
        Ok(now)
    }

    fn all_is_old(&mut self) {
        self.old = Instant::now();
        self.dirty = true;
    }

    fn note(&mut self, project: String, event: &RunEvent) {
        let now = Some(Instant::now());
        let since = self.since.entry(project).or_default();
        match event {
            RunEvent::Agent { .. } => since.team = now,
            RunEvent::Task { .. } | RunEvent::Gate | RunEvent::Plan => {
                (since.team, since.tale) = (now, now);
            }
            RunEvent::Run | RunEvent::Desk => {
                *since = Since { team: now, tale: now, at_once: true };
                if !self.hidden {
                    self.next = self.next.min(self.soonest);
                }
            }
            RunEvent::Escalation { .. } => return,
        }
        self.dirty = true;
    }

    /// Waits until a message is [`due`](Self::due); never ready while the page is not watched. Safe to
    /// drop at any point.
    pub async fn wait(&mut self) {
        if !self.on || (self.demo && !self.dirty) {
            return std::future::pending().await;
        }
        loop {
            tokio::select! {
                () = sleep_if(self.dirty, self.next) => return,
                _ = self.poll.tick() => self.dirty = true,
                // Only who is shown the numbers waits for them.
                _ = self.pulse.tick() => self.dirty |= self.sent.as_ref().is_some_and(|sent| sent.numbers.is_some()),
                event = recv(&mut self.events) => match event {
                    Ok((project, event)) => self.note(project, &event),
                    Err(RecvError::Lagged(_)) => self.all_is_old(),
                    Err(RecvError::Closed) => self.events = None,
                },
                changed = changed(&mut self.changes) => {
                    if changed {
                        self.all_is_old();
                        self.next = self.next.min(self.soonest.max(Instant::now()));
                    } else {
                        self.changes = None;
                    }
                }
                event = recv(&mut self.hub) => match event {
                    // Only who may see the machines is told of them.
                    Ok(HubEvent::Workers) | Err(RecvError::Lagged(_)) => {
                        self.dirty |= self.sent.as_ref().is_none_or(|sent| !sent.machines.is_empty());
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => self.hub = None,
                },
            }
        }
    }
}

#[cfg(test)]
#[path = "all_tests.rs"]
mod tests;
