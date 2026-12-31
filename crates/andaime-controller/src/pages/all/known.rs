//! What is known of each project and of the machines, read once for every socket.

use super::numbers::Counted;
use super::{Ask, Desk, Goals, Machine, News, Overseer, Seat};
use crate::hub::LiveWorker;
use crate::overview::questions;
use crate::panel::{LIVE_SLOW_GAP, PanelState, day_start};
use crate::project::{ProjectInfo, ProjectStatus};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::prove::{self, Tally, yours};
use crate::run::seats::{self, Seats, is_spare};
use andaime_store::{Store, StoreError, now_ms};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

/// What was read is read again after this, event or not.
pub(super) const LIFE: Duration = Duration::from_secs(15);
/// Among so many of the last landed tasks is one the owner knows something of.
const LANDED: u32 = 8;

/// A project's state and its agents.
#[derive(Debug)]
pub(super) struct Team {
    pub(super) info: ProjectInfo,
    pub(super) seats: Seats,
    pub(super) overseer: Option<Overseer>,
    /// By id.
    pub(super) agents: Vec<Seat>,
}

/// How far a project is, what landed and what it asks.
#[derive(Debug, Default)]
pub(super) struct Tale {
    pub(super) goals: Option<Goals>,
    pub(super) done_today: u32,
    pub(super) news: Option<News>,
    pub(super) desk: Desk,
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
    pub(super) counted: Counted,
}

/// The last events of a project that make what is known of it old.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Since {
    pub(super) team: Option<Instant>,
    pub(super) tale: Option<Instant>,
    /// The tale does not wait: a question for the owner, or its answer.
    pub(super) at_once: bool,
}

/// One project as a message shows it.
#[derive(Clone)]
pub(super) struct Shown {
    pub(super) team: Arc<Team>,
    pub(super) tale: Arc<Tale>,
    /// There is more to tell than the tale read last says.
    pub(super) behind: bool,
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
    pub(super) async fn project(&self, st: &PanelState, id: &str, since: Since) -> Result<Option<Shown>, StoreError> {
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
    pub(super) async fn machines(&self, st: &PanelState) -> Result<Vec<Machine>, StoreError> {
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
pub(super) async fn team(st: &PanelState, id: &str) -> Result<Option<Team>, StoreError> {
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
pub(super) async fn tale(store: &Store, id: &str) -> Result<Tale, StoreError> {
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
        tale.desk.cards = questions(&crate::run::desk::cards_on_desk(store, &run).await?);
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
