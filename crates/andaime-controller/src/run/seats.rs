//! What a run's agents are at: how many work, how many are free, and in one line why.
//!
//! Free agents cost the owner time, so they are told the reason, and where there is something to do
//! they are a fault: more than half of the agents free for [`FAULT_AFTER_MS`] while outcomes are open
//! and there is more to judge or to build. When only the last pieces are being finished there is
//! nothing for the others to do, and no fault. Nor is it one while the building waits for the plan of the
//! first wave or for its first slice, or that an agent has no work who came on top of the team
//! ([`is_spare`]). Goals nobody works on wait for something, and that is named ([`Waits`]). A short burst of
//! work does not end a fault, so it is not named again and again.
//!
//! The run looks every minute and keeps the reason in the store ([`Kept`]), where the pages, the
//! health and the overseer's digest find it.

use super::gate::GateExec;
use super::prove::wave::{self, Ground, Slices};
use super::prove::{self, Standing, critic, needed, standing};
use super::{RunCtx, wait_while_paused};
use crate::git::MAIN;
use crate::overview::{ProviderPressure, pressure_from_schedulers};
use crate::run::done::is_done;
use andaime_store::{
    AgentOrigin, AgentRow, AgentState, OutcomeRow, ProofRunRow, Store, StoreError, TaskRow, TaskState, now_ms,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// How often it looks.
const LOOKS: Duration = Duration::from_secs(60);
/// So long more than half of the agents may be free while there is something to do.
const FAULT_AFTER_MS: i64 = 30 * 60_000;
/// So long that has to be over before the fault is.
const OVER_AFTER_MS: i64 = 10 * 60_000;
/// What was kept says nothing any more after so long without a look.
const GOOD_FOR_MS: i64 = 5 * 60_000;

/// How many of a run's agents work, and why the others do not. The control agents are not counted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Seats {
    pub total: u32,
    pub working: u32,
    pub free: u32,
    /// Why agents are free. Empty when none is, or nobody looked yet.
    pub why: String,
    /// They have been free for too long.
    pub fault: bool,
}

/// Whether `agent` came on top of the team and has nothing to do. The pool added it for a burst of work
/// and lets it go again, or the owner made it, to be there when there is more: neither is a seat to fill.
pub(crate) fn is_spare(agent: &AgentRow) -> bool {
    agent.origin != AgentOrigin::Configured
        && agent.task_id.is_none()
        && matches!(agent.state, AgentState::Idle | AgentState::Stopped)
}

impl Seats {
    fn count(agents: &[AgentRow]) -> Self {
        let mut seats = Self::default();
        for a in agents.iter().filter(|a| a.cluster != super::plan::CONTROL_CLUSTER && !is_spare(a)) {
            seats.total += 1;
            match a.state {
                AgentState::Idle if a.task_id.is_none() => seats.free += 1,
                AgentState::Paused | AgentState::Stopped => {}
                _ => seats.working += 1,
            }
        }
        seats
    }

    /// The same while the project is paused.
    pub(crate) fn paused(self) -> Self {
        Self { why: "the project is paused".to_owned(), fault: false, ..self }
    }

    fn mostly_free(&self) -> bool {
        self.free.saturating_mul(2) > self.total
    }
}

/// What the last look of the run found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    at: i64,
    why: String,
    /// Since when more than half of the agents are free though there is something to do.
    since: Option<i64>,
    /// Since when that is not so any more.
    over: Option<i64>,
}

impl Kept {
    /// Since when the agents are free for too long at `now`.
    fn fault(&self, now: i64) -> Option<i64> {
        self.since.filter(|since| now.saturating_sub(*since) >= FAULT_AFTER_MS)
    }

    /// What is known after one more look: `idle` says whether more than half are free though there is
    /// something to do.
    fn then(self, idle: bool, why: String, now: i64) -> Self {
        let before = if now.saturating_sub(self.at) > GOOD_FOR_MS { Self::default() } else { self };
        let (since, over) = if idle {
            (before.since.or(Some(now)), None)
        } else {
            let over = before.over.unwrap_or(now);
            let goes_on = before.fault(before.at).is_some() && now.saturating_sub(over) < OVER_AFTER_MS;
            (before.since.filter(|_| goes_on), goes_on.then_some(over))
        };
        Self { at: now, why, since, over }
    }
}

fn key(run_id: i64) -> String {
    format!("seats.{run_id}")
}

/// What the run found at its last look, if that was lately.
async fn kept(store: &Store, run_id: i64, now: i64) -> Result<Option<Kept>, StoreError> {
    let kept: Option<Kept> = store.meta(&key(run_id)).await?.and_then(|text| serde_json::from_str(&text).ok());
    Ok(kept.filter(|kept| now.saturating_sub(kept.at) <= GOOD_FOR_MS))
}

/// The line for the page of a run that works.
///
/// # Errors
/// The store failed.
pub(crate) async fn shown(store: &Store, run_id: i64, agents: &[AgentRow], now: i64) -> Result<Seats, StoreError> {
    let mut seats = Seats::count(agents);
    if seats.free > 0
        && let Some(kept) = kept(store, run_id, now).await?
    {
        seats.fault = kept.fault(now).is_some();
        seats.why = kept.why;
    }
    Ok(seats)
}

/// Whether the run's agents are free for too long though there is something to do, and since when.
///
/// # Errors
/// The store failed.
pub(crate) async fn fault(
    store: &Store,
    run_id: i64,
    agents: &[AgentRow],
    now: i64,
) -> Result<Option<(Seats, i64)>, StoreError> {
    let Some(kept) = kept(store, run_id, now).await? else { return Ok(None) };
    Ok(kept.fault(now).map(|since| (Seats { why: kept.why, fault: true, ..Seats::count(agents) }, since)))
}

/// Looks every minute what the agents are at, until the run ends.
pub async fn run_seats(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    loop {
        if is_done(&ctx).await || !wait_while_paused(&ctx, &mut events).await {
            return;
        }
        if let Err(error) = look(&ctx, &exec, exec.workers().is_empty(), now_ms()).await {
            tracing::warn!(%error, "could not see what the agents are at");
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(LOOKS) => {}
        }
    }
}

/// `no_worker`: none is connected that takes work.
async fn look(ctx: &RunCtx, exec: &Arc<dyn GateExec>, no_worker: bool, now: i64) -> Result<(), StoreError> {
    let (store, run_id) = (&ctx.store, ctx.run_id);
    let seats = Seats::count(&store.agents(run_id).await?);
    let all = prove::list(ctx).await?;
    let tasks = store.open_tasks(run_id).await?;
    let mut work = Work::of(&all, &tasks);
    let proofs = store.proofs_now(&ctx.settings.project).await?;
    let tested = all.iter().map(|(row, _)| row.id.as_str()).filter(|id| proofs.contains_key(*id)).collect();
    work.slices = wave::ground(ctx).await?;
    work.waits = Waits::of((&all, &tasks), &tested, prove::recipe(ctx).await?.is_some(), &work.slices);
    let planning = wave::shown(store, &ctx.settings.project).await?;
    work.planning = planning.filter(|p| p.holds).map(|p| p.line);
    work.no_worker = no_worker;
    work.providers_full = is_full(&pressure_from_schedulers(&ctx.models.schedulers()));
    if !all.is_empty() {
        // Without a main nothing can be judged yet.
        if let Some(main) = ctx.repos.rev(&ctx.settings.project, MAIN).await.ok().flatten() {
            (work.judged, work.unjudged) = critic::left(ctx, exec, &main).await?;
        }
    }
    let before = store.meta(&key(run_id)).await?.and_then(|text| serde_json::from_str::<Kept>(&text).ok());
    let idle = seats.mostly_free() && work.is_something_to_do();
    let kept = before.unwrap_or_default().then(idle, work.why(), now);
    let text = serde_json::to_string(&kept).map_err(|_| StoreError::Encode("what the agents are at"))?;
    store.set_meta(&key(run_id), &text).await
}

/// Whether requests wait because every stream of every provider is in use.
fn is_full(pressure: &ProviderPressure) -> bool {
    pressure.waiting > 0 && pressure.streams > 0 && pressure.in_use >= pressure.streams
}

/// What the goals wait for that nobody works on, how many for each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Waits {
    /// The first test, which says how the product starts.
    first_test: usize,
    /// The tests of goals they need.
    tests: usize,
    /// The first slice.
    slice: usize,
    /// The first goal, for no plan says what it gives them.
    first: usize,
    /// Goals they need.
    needs: usize,
    /// Those of all of them that need no goal which does not work yet.
    held: usize,
}

impl Waits {
    /// `tested`: the goals with a test. `starts`: it is said how the product starts.
    fn of(
        (all, tasks): (&[(OutcomeRow, Option<ProofRunRow>)], &[TaskRow]),
        tested: &HashSet<&str>,
        starts: bool,
        slices: &Slices,
    ) -> Self {
        let mut waits = Self::default();
        let on = |id: &str, test: bool| {
            tasks.iter().any(|t| t.data.outcome.as_deref() == Some(id) && t.writes_test().is_some() == test)
        };
        let any = |test: bool| all.iter().any(|(row, _)| on(&row.id, test));
        let none_works = !all.iter().any(|(row, last)| standing(row, last.as_ref()) == Standing::Works);
        for (row, last) in all {
            let open = !matches!(standing(row, last.as_ref()), Standing::Works | Standing::Waits | Standing::Stuck);
            if !open || on(&row.id, true) || on(&row.id, false) {
                continue;
            }
            let next = last.as_ref().map_or(1, |l| l.run.green + 1);
            let could_be = row.data.needs_of(next).all(|need| prove::is_there(need, all));
            let untested = !tested.contains(row.id.as_str());
            let lacks_tests = row.data.all_needs().any(|need| !tested.contains(needed(need).0));
            let one = if untested && !starts && any(true) {
                &mut waits.first_test
            } else if untested && !slices.planned && lacks_tests {
                &mut waits.tests
            } else if slices.ground == Ground::Slice {
                &mut waits.slice
            } else if !could_be {
                &mut waits.needs
            } else if slices.ground == Ground::Unplanned && none_works && any(false) {
                &mut waits.first
            } else {
                continue;
            };
            *one += 1;
            waits.held += usize::from(could_be);
        }
        waits
    }
}

/// What is being done in a run, and what is left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Work {
    providers_full: bool,
    /// Nothing can run: no worker is connected that takes work.
    no_worker: bool,
    /// How far the first wave is, while the building waits for its plan, and the tasks of a wave.
    planning: Option<String>,
    wave: usize,
    /// The list of outcomes is being written.
    list: bool,
    /// Outcomes with a piece of work on the way, and those whose test is being written.
    built: usize,
    tests: usize,
    /// Changes in the merge gate.
    gate: usize,
    /// Other tasks somebody works on.
    others: usize,
    /// Tasks nobody took yet.
    ready: usize,
    /// Parts the critic judges now, and those that wait for it.
    judged: usize,
    unjudged: usize,
    /// Outcomes that do not work yet and do not wait for the owner, and those of them nobody works on
    /// though they could be.
    open: usize,
    untouched: usize,
    /// What those wait for that nobody may begin on yet, and how far the first slice of the plan is.
    waits: Waits,
    slices: Slices,
    /// Outcomes that wait for the owner.
    owner: usize,
}

impl Work {
    fn of(all: &[(OutcomeRow, Option<ProofRunRow>)], tasks: &[TaskRow]) -> Self {
        let mut work = Self::default();
        for (row, last) in all {
            let mut own = tasks.iter().filter(|t| t.data.outcome.as_deref() == Some(row.id.as_str())).peekable();
            let at_work = own.peek().is_some();
            let (tests, pieces): (Vec<&TaskRow>, Vec<&TaskRow>) = own.partition(|t| t.writes_test().is_some());
            // What is only checked any more is counted with the gate.
            work.built += usize::from(pieces.iter().any(|t| t.state != TaskState::Gate));
            work.tests += usize::from(!tests.is_empty());
            match standing(row, last.as_ref()) {
                Standing::Works => {}
                Standing::Waits | Standing::Stuck if is_later(row) => work.open += 1,
                Standing::Waits | Standing::Stuck => work.owner += usize::from(!at_work),
                _ => {
                    work.open += 1;
                    let next = last.as_ref().map_or(1, |l| l.run.green + 1);
                    let could_be = row.data.needs_of(next).all(|need| prove::is_there(need, all));
                    work.untouched += usize::from(!at_work && could_be);
                }
            }
        }
        for task in tasks {
            if task.plans() {
                work.wave += 1;
                continue;
            }
            match task.state {
                TaskState::Gate => work.gate += 1,
                TaskState::Ready => work.ready += 1,
                // They are counted as pieces of the first slice.
                TaskState::Running | TaskState::SentBack if task.builds_slice() => {}
                TaskState::Running | TaskState::SentBack if task.writes_list() => work.list = true,
                TaskState::Running | TaskState::SentBack if task.data.outcome.is_none() => work.others += 1,
                _ => {}
            }
        }
        work
    }

    /// Whether more agents could be at work: something is left that nobody does.
    fn is_something_to_do(&self) -> bool {
        // The first slice is what everything else stands on.
        let untouched = self.untouched > 0 && self.slices.ground != Ground::Slice;
        self.no_worker || (self.planning.is_none() && self.open > 0 && (self.unjudged > 0 || untouched))
    }

    /// Why not all agents work, in plain words.
    fn why(&self) -> String {
        let many = |n: usize, one: &str, more: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {more}")),
        };
        // Nobody is on them because they wait for the plan.
        let waits = if self.planning.is_some() { Waits::default() } else { self.waits.clone() };
        let untouched = if self.planning.is_some() { 0 } else { self.untouched.saturating_sub(waits.held) };
        let nothing_else = !self.no_worker
            && self.ready == 0
            && untouched == 0
            && self.unjudged == 0
            && self.planning.is_none()
            && waits == Waits::default();
        let slices = (self.slices.open > 0).then(|| {
            format!("{} of {} pieces of the first slice are being built", self.slices.open, self.slices.pieces)
        });
        let documents = many(self.wave, "document is being written", "documents are being written");
        let critic = match self.judged {
            0 => None,
            1 => Some("the critic is judging 1 part".to_owned()),
            n => Some(format!("the critic is judging {n} parts")),
        };
        let parts = [
            self.no_worker.then(|| "no worker is connected that takes work".to_owned()),
            self.providers_full.then(|| "the providers are full".to_owned()),
            self.planning.clone().or(documents),
            self.list.then(|| "the list of goals is being written".to_owned()),
            slices,
            many(self.built, "goal is being built", "goals are being built"),
            many(self.tests, "test is being written", "tests are being written"),
            many(self.others, "other task is being worked on", "other tasks are being worked on"),
            many(self.gate, "change is being checked", "changes are being checked"),
            critic,
            many(self.unjudged, "part waits for the critic", "parts wait for the critic"),
            many(self.ready, "task is ready to be taken", "tasks are ready to be taken"),
            many(
                waits.first_test,
                "test waits for the first one, which says how the product starts",
                "tests wait for the first one, which says how the product starts",
            ),
            many(
                waits.tests,
                "goal waits for the tests of goals it needs",
                "goals wait for the tests of goals they need",
            ),
            many(waits.slice, "goal waits for the first slice", "goals wait for the first slice"),
            many(waits.first, "goal waits until the first one works", "goals wait until the first one works"),
            many(waits.needs, "goal waits for another one it needs", "goals wait for others they need"),
            many(untouched, "goal has nobody on it yet", "goals have nobody on them yet"),
            many(self.owner, "goal waits for you", "goals wait for you"),
            nothing_else.then(|| "nothing else is left to do".to_owned()),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
    }
}

/// Whether the owner is asked about `row` only later: there is nothing for them to do yet.
fn is_later(row: &OutcomeRow) -> bool {
    row.data.is_approval() && !row.data.look.is_open()
}

#[cfg(test)]
#[path = "seats_tests.rs"]
mod tests;
