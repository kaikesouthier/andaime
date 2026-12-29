//! The first wave as others see it: on the Overview while the building waits for it, and all of it for
//! whoever asks.

use super::paper::PLAN;
use super::slice::Piece;
use super::state::{Doc, State, Wave, load};
use andaime_store::{Store, StoreError};
use serde::Serialize;

/// The first wave while the building waits for it, for the Overview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// `documents` while they are written, then `plan`.
    pub state: &'static str,
    /// "planning: 14 of 20 documents".
    pub line: String,
    pub done: usize,
    pub total: usize,
    pub since: i64,
    /// The task that makes the plan of them.
    pub task: Option<String>,
    /// Whether tests and building wait for it.
    pub holds: bool,
    /// Somebody made its tasks by hand: the machine only looks on.
    #[serde(skip)]
    pub by_hand: bool,
}

impl Shown {
    fn of(wave: &Wave) -> Option<Self> {
        if wave.there || wave.lost {
            return None;
        }
        let (done, total) = wave.documents();
        Some(Self {
            state: if wave.is_joined() { "plan" } else { "documents" },
            line: wave.line(),
            done,
            total,
            since: wave.began,
            task: wave.plan.task.clone(),
            holds: wave.holds(),
            by_hand: wave.by_hand,
        })
    }
}

/// How far the first wave of `project` is. `None`: it has none, or its plan is there.
///
/// # Errors
/// The store failed.
pub async fn shown(store: &Store, project: &str) -> Result<Option<Shown>, StoreError> {
    Ok(load(store, project).await?.as_ref().and_then(Shown::of))
}

/// All of a first wave, for whoever asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Whole {
    pub(super) line: String,
    /// Tests and building wait for the plan.
    pub(super) holds: bool,
    /// The plan, once it is on main.
    pub(super) plan: Option<&'static str>,
    /// Somebody made the tasks for the documents and the plan by hand. `documents` has only those that
    /// answer what their plan left open.
    pub(super) by_hand: bool,
    /// The most documents it writes.
    pub(super) most: u32,
    pub(super) worked_minutes: i64,
    pub(super) documents: Vec<Paper>,
    /// What joins the documents where they are too many for one agent. The plan is a map of these.
    pub(super) parts: Vec<Paper>,
    /// Open questions nobody looked into.
    pub(super) left: Vec<String>,
    /// What the plan does not follow yet.
    pub(super) due: Vec<String>,
    /// What the auditor still missed in the plan.
    pub(super) missed: Vec<String>,
    /// What the plan asks the owner, each with what holds.
    pub(super) questions: Vec<String>,
    /// The pieces of the first slice that are built at the same time.
    pub(super) pieces: Vec<Paper>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Paper {
    pub(super) file: String,
    pub(super) title: String,
    pub(super) state: State,
    pub(super) task: Option<String>,
    pub(super) why: String,
}

impl Whole {
    pub(super) fn of(wave: &Wave) -> Self {
        let paper = |d: &Doc| Paper {
            file: d.file.clone(),
            title: d.title.clone(),
            state: d.state,
            task: d.task.clone(),
            why: d.why.clone(),
        };
        let piece = |p: &Piece| Paper {
            file: p.folders.join(", "),
            title: format!("{}: {}", p.name, p.says),
            state: p.state,
            task: p.task.clone(),
            why: p.why.clone(),
        };
        Self {
            line: wave.line(),
            holds: wave.holds(),
            plan: wave.there.then_some(PLAN),
            by_hand: wave.by_hand,
            most: wave.most,
            worked_minutes: wave.worked / 60_000,
            documents: wave.docs.iter().map(paper).collect(),
            parts: wave.parts.iter().map(|p| paper(&p.doc)).collect(),
            left: wave.left.clone(),
            due: wave.due.clone(),
            missed: wave.missed.clone(),
            questions: wave.owner().collect(),
            pieces: wave.pieces.iter().map(piece).collect(),
        }
    }
}

/// All of the first wave of `project`, if it has one.
///
/// # Errors
/// The store failed.
pub async fn whole(store: &Store, project: &str) -> Result<Option<Whole>, StoreError> {
    Ok(load(store, project).await?.as_ref().map(Whole::of))
}
