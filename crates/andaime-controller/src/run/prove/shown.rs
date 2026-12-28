//! The outcomes as the panel shows them: in the owner's words, with what is being done about
//! each.

use super::next::tries;
use super::round::memory;
use super::write::pieces;
use super::{Standing, asks, standing, yours};
use andaime_store::{OutcomeRow, OutcomeState, ProofResult, ProofRunRow, Store, StoreError, TaskRow, TaskState};
use futures::try_join;
use serde::Serialize;

/// Every outcome of a project, for the Overview.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Shown {
    pub works: usize,
    pub total: usize,
    /// Those that are there and only wait for the owner's look.
    pub looks: usize,
    /// All that is left waits for the owner: nothing is being done about it.
    pub resting: bool,
    pub running: Option<Running>,
    pub list: Vec<Line>,
}

/// The outcome that is tried now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Running {
    pub id: String,
    pub since: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Line {
    pub id: String,
    pub says: String,
    pub state: Standing,
    /// Why it waits or is stuck.
    pub why: String,
    /// It waits for something the owner can say now. One the owner is to look at has a card of its own.
    pub asks: bool,
    /// It is there and only waits for the owner's look.
    pub look: bool,
    pub steps: Vec<Step>,
    /// How its last try on main ended.
    pub result: Option<ProofResult>,
    pub detail: String,
    pub log: String,
    pub at: Option<i64>,
    pub commit: String,
    /// Whether main is still at that commit.
    pub current: bool,
    pub stand_ins: Vec<String>,
    /// The piece of work that is on its way.
    pub slice: Option<Slice>,
    /// The pieces of work that ended since a new step worked last.
    pub tries: usize,
    /// The task that writes its test, or mends it.
    pub writing: Option<Slice>,
    /// How many wrong products its test was tried on and noticed. 0: nobody tried it on any.
    pub faults: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    pub says: String,
    /// `None`: it was not reached.
    pub ok: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Slice {
    pub id: String,
    pub title: String,
    pub state: TaskState,
    pub agent: Option<String>,
}

fn on_its_way(task: &TaskRow) -> Slice {
    Slice { id: task.id.clone(), title: task.title.clone(), state: task.state, agent: task.owner.clone() }
}

fn line(row: OutcomeRow, last: Option<ProofRunRow>, all: Vec<TaskRow>, faults: usize, main: &str) -> Line {
    let writing = all.iter().find(|t| t.writes_test().is_some() && t.state.is_open()).map(on_its_way);
    let tasks = pieces(all);
    let state = standing(&row, last.as_ref());
    let asks = asks(&row, state);
    let tries = tries(&row, &tasks);
    let slice = tasks.iter().find(|t| t.state.is_open()).map(on_its_way);
    let yes = row.data.look.yes.clone();
    let green = match &yes {
        Some(_) => row.data.steps.len(),
        None => last.as_ref().map_or(0, |l| l.run.green as usize),
    };
    let why =
        if matches!(state, Standing::Stuck | Standing::Waits) { yours::why(&row).to_owned() } else { String::new() };
    let look = row.data.look.is_open();
    // Where a run of a broken proof or of a product that did not start ended says nothing of a step.
    let told = last.as_ref().is_some_and(|l| matches!(l.run.result, ProofResult::Wrong | ProofResult::CouldNotAct));
    let steps = row.data.steps.into_iter().enumerate().map(|(i, s)| Step {
        says: s.says,
        ok: if i < green { Some(true) } else { (i == green && told).then_some(false) },
    });
    let steps = steps.collect();
    let (at, run) = last.map_or((None, None), |l| (Some(l.at), Some(l.run)));
    let commit = yes.or_else(|| run.as_ref().map(|r| r.commit.clone())).unwrap_or_default();
    Line {
        id: row.id,
        asks,
        says: row.data.says,
        state,
        why,
        look,
        steps,
        result: run.as_ref().map(|r| r.result),
        at,
        current: at.is_some() && main == commit,
        commit: crate::run::done::short(&commit).to_owned(),
        stand_ins: row.data.stand_ins,
        slice,
        tries,
        writing,
        faults,
        detail: run.as_ref().map(|r| r.detail.clone()).unwrap_or_default(),
        log: run.map(|r| r.log).unwrap_or_default(),
    }
}

/// The outcomes of `project` now. `None`: it has none.
///
/// # Errors
/// The store failed.
pub async fn shown(store: &Store, project: &str, run_id: i64) -> Result<Option<Shown>, StoreError> {
    let mut rows = store.outcomes(project).await?;
    rows.retain(|o| o.state != OutcomeState::Retired);
    if rows.is_empty() {
        return Ok(None);
    }
    // All of each kind at once: asked for one outcome at a time, a long list took seconds.
    let (mut last, prover, mut tasks, proofs) = try_join!(
        store.last_proof_runs(project),
        memory(store, run_id),
        store.tasks_by_outcome(run_id),
        store.proofs_now(project),
    )?;
    let mut list = Vec::with_capacity(rows.len());
    let mut later = 0;
    for row in rows {
        later += usize::from(row.data.is_approval() && row.data.look.yes.is_none() && !row.data.look.is_open());
        let tasks = tasks.remove(&row.id).unwrap_or_default();
        let run = last.remove(&row.id);
        let faults = proofs.get(&row.id).map_or(0, |p| p.faults as usize);
        list.push(line(row, run, tasks, faults, &prover.main));
    }
    let works = list.iter().filter(|l| l.state == Standing::Works).count();
    let left = |l: &&Line| l.state != Standing::Works;
    let waits = |l: &Line| matches!(l.state, Standing::Stuck | Standing::Waits);
    let looks = list.iter().filter(|l| l.look).count();
    // All else works, and what the owner will be asked about is still made good.
    let polished = later > 0 && works + looks + later == list.len();
    let resting = works < list.len() && !polished && list.iter().filter(left).all(waits);
    let running = prover.round.and_then(|r| r.now).map(|(id, since)| Running { id, since });
    Ok(Some(Shown { works, total: list.len(), looks, resting, running, list }))
}
