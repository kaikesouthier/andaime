//! What a plan is good for once it is there: everybody begins at once.
//!
//! The plan says how the product starts ([`paper::read_start`]). That becomes the project's recipe before
//! any test is written, so no test has to wait for the one that would decide it. And it says what the
//! first slice needs of each part ([`paper::read_slices`]): one agent builds each, all at the same time,
//! and the first of them the frame that all others stand on. Goals are worked on when the frame and half
//! of the pieces are on main ([`Ground`]).
//!
//! A plan that does not say this in the form code reads is brought up to it once. A project that is being
//! built already is not cut any more, and one without a plan goes on as every project did before. Where
//! goals were begun before the plan was there and nothing of them came to main, it is cut all the same: the
//! first goal alone would have to make all that the others stand on. Whoever is at it makes the frame, and
//! the other pieces begin beside them.

use super::{State, TRIES, Wave, load, paper, parts, plan_on_main, told};
use crate::brief;
use crate::run::RunCtx;
use crate::run::prove::next::{builders_of, lost};
use crate::run::prove::round::Prover;
use crate::run::prove::tool::left_behind;
use crate::run::prove::write::{give_up, why};
use crate::run::prove::{Recipe, Standing, look, standing};
use andaime_store::{FOR_PLAN, Level, NewTask, OutcomeRow, ProofRunRow, StoreError, TaskData, TaskRow, TaskState};
use serde::{Deserialize, Serialize};

/// Who made a recipe that came from the plan.
const PLAN_SAYS: &str = "the plan";

/// One piece of the first slice, and how it stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Piece {
    pub name: String,
    pub folders: Vec<String>,
    pub says: String,
    pub cluster: String,
    pub task: Option<String>,
    /// The tasks that ended without it, the last of them and what it said.
    pub tries: u32,
    pub before: Option<String>,
    pub why: String,
    pub state: State,
}

impl Piece {
    fn is_over(&self) -> bool {
        !matches!(self.state, State::Open | State::Written)
    }
}

/// What the goals of a project can be built on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::run) enum Ground {
    /// Nobody planned it: the first goal is what all others stand on.
    #[default]
    Unplanned,
    /// The first slice is cut into pieces, or they are built.
    Slice,
    /// It is on main, or the project began with a repository that had work in it.
    There,
}

/// How far the first slice of a project with a plan is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::run) struct Slices {
    /// The plan of the project is there.
    pub planned: bool,
    pub ground: Ground,
    /// The pieces of the first slice, and how many of them are not on main yet.
    pub pieces: usize,
    pub open: usize,
}

/// What the goals of the project can be built on now.
///
/// # Errors
/// The store failed.
pub(in crate::run) async fn ground(ctx: &RunCtx) -> Result<Slices, StoreError> {
    let Some(wave) = load(&ctx.store, &ctx.settings.project).await?.filter(|wave| wave.there) else {
        let stands = brief::of(&ctx.store, &ctx.settings.project).await?.is_some_and(|brief| brief.stands);
        return Ok(Slices { ground: if stands { Ground::There } else { Ground::Unplanned }, ..Slices::default() });
    };
    let (pieces, open) = (wave.pieces.len(), wave.pieces.iter().filter(|p| !p.is_over()).count());
    let ground = if !wave.cut || !wave.stands() {
        Ground::Slice
    } else if look::bare(ctx).await {
        // There was nothing to cut, or nobody brought any of it.
        Ground::Unplanned
    } else {
        Ground::There
    };
    Ok(Slices { planned: true, ground, pieces, open })
}

/// How the plan says that the product starts, where the project's recipe came from it: no test decides
/// about that.
///
/// # Errors
/// The store failed.
pub(in crate::run::prove) async fn says_start(ctx: &RunCtx) -> Result<Option<Recipe>, StoreError> {
    Ok(load(&ctx.store, &ctx.settings.project).await?.and_then(|wave| wave.starts))
}

impl Wave {
    /// Whether the frame and at least half of the first slice are built, or nobody will.
    fn stands(&self) -> bool {
        let over = self.pieces.iter().filter(|p| p.is_over()).count();
        self.pieces.first().is_none_or(Piece::is_over) && over * 2 >= self.pieces.len()
    }

    /// Whether goals went on without a first slice, and nobody asked yet whether they got anywhere.
    fn may_be_cut(&self) -> bool {
        self.there && self.cut && self.pieces.is_empty() && !self.looked_back && self.plan.task.is_none()
    }

    /// Whether the project was taken for one that is being built, so that nobody asked the plan for its first
    /// slice. With nothing on main that was wrong.
    pub(super) fn was_passed_over(&self) -> bool {
        self.there
            && self.cut
            && self.looked_back
            && self.pieces.is_empty()
            && !self.form_asked
            && self.plan.task.is_none()
    }

    /// Whether what follows the plan is seen to.
    pub(super) fn is_cut(&self) -> bool {
        self.cut && !self.may_be_cut() && self.pieces.iter().all(Piece::is_over)
    }
}

impl Prover {
    /// Keeps what the plan says about how the product starts, if nobody said it yet.
    pub(super) async fn take_start(&self, wave: &mut Wave, text: &str) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        if crate::run::prove::recipe(ctx).await?.is_some() {
            return Ok(());
        }
        let Some(Ok(recipe)) = paper::read_start(text) else { return Ok(()) };
        let body = serde_json::to_value(&recipe).map_err(|_| StoreError::Encode("the recipe"))?;
        ctx.store.put_proof(&ctx.settings.project, None, body, PLAN_SAYS).await?;
        wave.starts = Some(recipe);
        Ok(())
    }

    /// Cuts the first slice of a plan that is there into its pieces, once, and sees to each of them.
    pub(super) async fn see_to_slice(&self, wave: &mut Wave, tasks: &[TaskRow]) -> Result<(), StoreError> {
        if !wave.there {
            return Ok(());
        }
        if !wave.cut || wave.may_be_cut() {
            // An earlier run may have built what this one has no tasks of.
            let is_built = |(row, last): &(OutcomeRow, Option<ProofRunRow>)| {
                row.best > 0 || standing(row, last.as_ref()) == Standing::Works
            };
            let all = crate::run::prove::list(&self.ctx).await?;
            let landed = |t: &TaskRow| t.own_piece() && t.state == TaskState::Merged;
            // A piece may end well and bring nothing, and a test may have passed with a stand-in alone.
            let there = !look::bare(&self.ctx).await;
            let built = there && (tasks.iter().any(landed) || all.iter().any(is_built));
            let begun = there && (built || tasks.iter().any(TaskRow::own_piece));
            if begun && crate::run::prove::recipe(&self.ctx).await?.is_some() && (built || !self.says_slice().await) {
                // The goals carry each other already, whatever happens to the plan.
                (wave.cut, wave.looked_back) = (true, true);
            } else if wave.plan.task.is_none() {
                // While the plan is brought up to something, what it says now does not hold for long.
                (wave.cut, wave.looked_back) = (false, true);
                let at_it = self.goals_make_way(tasks).await?;
                self.cut(wave, built).await?;
                // What the last try of a goal left is a start for the frame.
                let before = tasks.iter().rfind(|t| t.own_piece());
                match (wave.pieces.first_mut(), at_it, before) {
                    (Some(frame), Some(task), _) => frame.task = Some(task.id.clone()),
                    (Some(frame), None, Some(before)) => {
                        (frame.before, frame.why) = (Some(before.id.clone()), why(before));
                    }
                    _ => {}
                }
            }
        }
        for n in 0..wave.pieces.len() {
            self.see_to_piece(wave, n, tasks).await?;
        }
        Ok(())
    }

    /// Whether the plan says what its parts give the first slice, and somebody can build that.
    async fn says_slice(&self) -> bool {
        let slices = paper::read_slices(&plan_on_main(&self.ctx).await);
        slices.is_ok_and(|slices| !slices.is_empty()) && !builders_of(&self.ctx).is_empty()
    }

    /// Ends the work on goals that nobody is at. What somebody works on or the merge gate has goes on. Returns
    /// the first of it that waits for no other goal: it makes what all others stand on.
    async fn goals_make_way<'a>(&self, tasks: &'a [TaskRow]) -> Result<Option<&'a TaskRow>, StoreError> {
        let mut at_it = None;
        for task in tasks.iter().filter(|t| t.own_piece() && t.state.is_open()) {
            if matches!(task.state, TaskState::Waiting | TaskState::Ready | TaskState::Paused) {
                give_up(&self.ctx, task, "the plan is there, and its first slice is built before the goals").await?;
            } else if at_it.is_none() && !task.data.in_advance {
                at_it = Some(task);
            }
        }
        Ok(at_it)
    }

    /// `begun`: goals are built already.
    async fn cut(&self, wave: &mut Wave, begun: bool) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let text = plan_on_main(ctx).await;
        self.take_start(wave, &text).await?;
        let clusters = builders_of(ctx);
        let slices = match paper::read_slices(&text) {
            Ok(slices) if !begun && !clusters.is_empty() => slices,
            _ => Vec::new(),
        };
        let lacks =
            !begun && slices.is_empty() && !clusters.is_empty() || crate::run::prove::recipe(ctx).await?.is_none();
        if lacks && !wave.form_asked {
            wave.form_asked = true;
            wave.due.push(told::lacks_form(parts::is_map(&text)));
            return Ok(());
        }
        wave.cut = true;
        let mut free: Vec<(String, u32)> = clusters;
        for slice in slices {
            // The cluster with the most agents left for it.
            let most = free.iter_mut().max_by_key(|(_, agents)| *agents);
            let cluster = most.map(|(id, agents)| {
                *agents = agents.saturating_sub(1);
                id.clone()
            });
            wave.pieces.push(Piece {
                name: slice.part,
                folders: slice.folders,
                says: slice.says,
                cluster: cluster.unwrap_or_default(),
                ..Piece::default()
            });
        }
        if !wave.pieces.is_empty() {
            let names: Vec<String> = wave.pieces.iter().map(|p| format!("- {}: {}", p.name, p.says)).collect();
            let title = format!("{} agents build the first slice at once", wave.pieces.len());
            self.tell(Level::Note, "", title, names.join("\n")).await;
        }
        Ok(())
    }

    /// Looks at the task of one piece, and gives the piece to the next agent when it ended without.
    async fn see_to_piece(&self, wave: &mut Wave, n: usize, tasks: &[TaskRow]) -> Result<(), StoreError> {
        let Some(piece) = wave.pieces.get_mut(n).filter(|piece| !piece.is_over()) else { return Ok(()) };
        let title = format!("First slice {}: {}", n + 1, told::cut(&piece.says, super::TITLE_CHARS));
        let named = |t: &&TaskRow| match &piece.task {
            Some(id) => t.id == *id,
            // The controller did not get to write it down.
            None => t.builds_slice() && t.state.is_open() && t.title == title,
        };
        let Some(task) = tasks.iter().find(named) else {
            (piece.task, piece.state) = (self.hand_out_piece(piece, title).await?, State::Open);
            if piece.task.is_none() {
                // Nobody can build it: the goals that need it have it made.
                (piece.state, piece.why) = (State::Without, "no agent could take it".to_owned());
            }
            return Ok(());
        };
        piece.task = Some(task.id.clone());
        match task.state {
            TaskState::Merged => piece.state = State::There,
            TaskState::Gate => piece.state = State::Written,
            TaskState::Paused if lost(task, andaime_store::now_ms()) => {
                piece.why = why(task);
                give_up(&self.ctx, task, &piece.why).await?;
                (piece.before, piece.task) = (piece.task.take(), None);
                piece.tries += 1;
                piece.state = if piece.tries < TRIES { State::Open } else { State::Without };
            }
            TaskState::Replaced => {
                if let Some(next) = task.data.replaced_by.first() {
                    piece.task = Some(next.clone());
                } else {
                    (piece.state, piece.why) = (State::Out, why(task));
                }
            }
            _ => piece.state = State::Open,
        }
        Ok(())
    }

    async fn hand_out_piece(&self, piece: &Piece, title: String) -> Result<Option<String>, StoreError> {
        let ctx = &self.ctx;
        let here = |id: &str| builders_of(ctx).into_iter().any(|(cluster, _)| cluster == id);
        let cluster = if here(&piece.cluster) {
            piece.cluster.clone()
        } else {
            let Some((other, _)) = builders_of(ctx).into_iter().next() else { return Ok(None) };
            other
        };
        let task = NewTask {
            key: "piece".into(),
            cluster,
            title,
            kind: "build".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData {
                description: format!(
                    "The piece of \"{}\" that the first slice needs, as `{}` says: {}",
                    piece.name,
                    super::PLAN,
                    piece.says
                ),
                files: piece.folders.iter().map(|folder| format!("{folder}**")).collect(),
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_PLAN.into(),
                ..TaskData::default()
            },
        };
        crate::run::prove::added(ctx, task).await
    }
}

/// What the packet of a task that builds a piece of the first slice says.
pub(super) async fn tell(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let Some(wave) = load(&ctx.store, &ctx.settings.project).await? else { return Ok(None) };
    let Some(n) = wave.pieces.iter().position(|p| p.task.as_deref() == Some(task.id.as_str())) else {
        return Ok(None);
    };
    let Some(piece) = wave.pieces.get(n) else { return Ok(None) };
    let left = match &piece.before {
        Some(id) => match ctx.store.task(id).await? {
            Some(before) => left_behind(ctx, &before).await,
            None => String::new(),
        },
        None => String::new(),
    };
    let others: Vec<&Piece> = wave.pieces.iter().filter(|p| p.task != piece.task).collect();
    let mut told = told::for_piece(piece, n == 0, &others, &left);
    let place = crate::run::prove::words::Place::of(ctx).await?;
    told += &place.start();
    Ok(Some(told))
}
